//! Migration des fichiers d'une installation `0.7.x`.
//!
//! Le format `state.json` est deja compatible : cette etape sauvegarde les
//! fichiers avant la premiere ecriture Rust, puis marque l'etat migre. Une
//! restauration remet la sauvegarde la plus recente sans perte de cles.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::state_io::StateStore;

/// Marqueur ecrit dans `meta` apres une migration reussie.
pub const MARKER: &str = "migration.0_7";
const BACKUP_SUFFIX: &str = "bak-";

/// Resultat d'une migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub migrated: bool,
    pub backups: Vec<PathBuf>,
}

/// Sauvegarde puis marque les fichiers, une seule fois.
pub fn migrate(config_path: &Path, state_path: &Path) -> Result<Report, String> {
    if !state_path.is_file() {
        return Ok(Report {
            migrated: false,
            backups: Vec::new(),
        });
    }
    let mut store = StateStore::open(state_path, 3600);
    if store.meta(MARKER).is_some() {
        return Ok(Report {
            migrated: false,
            backups: Vec::new(),
        });
    }
    let stamp = now_stamp();
    let backups = vec![backup(config_path, stamp)?, backup(state_path, stamp)?];
    store
        .set_meta(MARKER, "done")
        .map_err(|error| format!("marquage de migration impossible : {error}"))?;
    Ok(Report {
        migrated: true,
        backups,
    })
}

/// Restaure la paire de sauvegardes d'un meme horodatage, ou rien.
///
/// Une sauvegarde partielle ne suffit pas : les deux fichiers doivent etre
/// presents avant que le premier fichier vivant soit modifie.
pub fn rollback(config_path: &Path, state_path: &Path) -> Result<Vec<PathBuf>, String> {
    if same_file(config_path, state_path) {
        return Err("la configuration et l'etat doivent etre deux fichiers distincts".to_owned());
    }
    let Some(stamp) = common_stamp(config_path, state_path) else {
        return Err("aucune sauvegarde complete a restaurer".to_owned());
    };
    let pairs = [
        (backup_path(config_path, stamp), config_path),
        (backup_path(state_path, stamp), state_path),
    ];
    let mut prepared = Vec::new();
    for (source, target) in &pairs {
        let temporary = side_path(target, "restore", stamp);
        if let Err(error) = fs::copy(source, &temporary) {
            cleanup(&prepared);
            return Err(format!(
                "restauration de {} impossible : {error}",
                target.display()
            ));
        }
        prepared.push(temporary);
    }
    // Copier les originaux, sans les deplacer : une interruption laisse les
    // fichiers vivants en place, dans leur ancienne ou leur nouvelle version.
    let mut originals: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();
    for (_, target) in &pairs {
        if !target.exists() {
            originals.push((None, (*target).to_path_buf()));
            continue;
        }
        let original = side_path(target, "original", stamp);
        if let Err(error) = fs::copy(target, &original) {
            // Rien n'a encore ete remplace : aucun fichier vivant a restaurer.
            cleanup(&prepared);
            cleanup_originals(&originals);
            return Err(format!(
                "sauvegarde de {} impossible : {error}",
                target.display()
            ));
        }
        originals.push((Some(original), (*target).to_path_buf()));
    }
    for ((_, target), temporary) in pairs.iter().zip(&prepared) {
        if let Err(error) = replace_path(temporary, target) {
            let recovery = restore_originals(&originals);
            cleanup(&prepared);
            let mut message = format!("restauration de {} impossible : {error}", target.display());
            if let Err(recovery) = recovery {
                message = format!("{message} ; fichiers vivants non restaures : {recovery}");
            }
            return Err(message);
        }
    }
    for (original, _) in &originals {
        if let Some(original) = original {
            let _ = fs::remove_file(original);
        }
    }
    Ok(pairs
        .iter()
        .map(|(_, target)| (*target).to_path_buf())
        .collect())
}

/// Remplace un fichier vivant, atomiquement sous Unix et sous Windows.
fn replace_path(source: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let source: Vec<u16> = source
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let target_wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let flags = windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
            | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
        // SAFETY: les deux chaines sont terminees par un zero et vivent pendant l'appel.
        let result = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                source.as_ptr(),
                target_wide.as_ptr(),
                flags,
            )
        };
        if result == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, target)
    }
}

fn cleanup_originals(originals: &[(Option<PathBuf>, PathBuf)]) {
    for (original, _) in originals {
        if let Some(original) = original {
            let _ = fs::remove_file(original);
        }
    }
}

fn restore_originals(originals: &[(Option<PathBuf>, PathBuf)]) -> Result<(), String> {
    let mut errors = Vec::new();
    for (original, target) in originals {
        match original {
            Some(original) => {
                if let Err(error) = fs::copy(original, target) {
                    errors.push(format!("{} : {error}", target.display()));
                }
            }
            None => {
                if target.exists()
                    && let Err(error) = fs::remove_file(target)
                {
                    errors.push(format!("{} : {error}", target.display()));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(" ; "))
    }
}

fn side_path(target: &Path, kind: &str, stamp: u64) -> PathBuf {
    PathBuf::from(format!("{}.{kind}.{stamp}.tmp", target.display()))
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn cleanup(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

fn now_stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn backup_path(path: &Path, stamp: u64) -> PathBuf {
    PathBuf::from(format!("{}.{BACKUP_SUFFIX}{stamp}", path.display()))
}

fn backup(path: &Path, stamp: u64) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Ok(path.to_path_buf());
    }
    let target = backup_path(path, stamp);
    fs::copy(path, &target)
        .map_err(|error| format!("sauvegarde de {} impossible : {error}", path.display()))?;
    Ok(target)
}

/// Horodatage du couple de sauvegardes le plus recent et complet.
fn common_stamp(config_path: &Path, state_path: &Path) -> Option<u64> {
    let mut stamps: Vec<u64> = backups(config_path).chain(backups(state_path)).collect();
    stamps.sort_unstable();
    stamps.dedup();
    stamps.into_iter().rev().find(|stamp| {
        backup_path(config_path, *stamp).is_file() && backup_path(state_path, *stamp).is_file()
    })
}

fn backups(path: &Path) -> impl Iterator<Item = u64> {
    let directory = path.parent().map(Path::to_path_buf);
    let prefix = path
        .file_name()
        .map(|name| format!("{}.{BACKUP_SUFFIX}", name.to_string_lossy()));
    let entries = directory
        .and_then(|directory| fs::read_dir(directory).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    entries.filter_map(move |candidate| {
        let name = candidate.file_name()?.to_string_lossy().into_owned();
        let suffix = name.strip_prefix(prefix.as_deref()?)?;
        suffix.parse::<u64>().ok()
    })
}

/// Supprime toutes les sauvegardes `*.bak-*` associees aux deux fichiers.
pub fn purge(config_path: &Path, state_path: &Path) -> Result<Vec<PathBuf>, String> {
    let mut removed = Vec::new();
    for path in [config_path, state_path] {
        let Some(directory) = path.parent() else {
            continue;
        };
        let Some(file_name) = path.file_name() else {
            continue;
        };
        let prefix = format!("{}.{BACKUP_SUFFIX}", file_name.to_string_lossy());
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path();
            let is_backup = candidate
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix));
            if !is_backup {
                continue;
            }
            if fs::remove_file(&candidate).is_ok() {
                removed.push(candidate);
            }
        }
    }
    Ok(removed)
}

/// Code d'erreur uniforme pour la CLI.
pub fn describe(result: &Result<Report, String>) -> String {
    match result {
        Ok(report) if report.migrated => format!(
            "migration effectuee, {} sauvegarde(s)",
            report.backups.len()
        ),
        Ok(_) => "deja migre".to_owned(),
        Err(error) => format!("migration impossible : {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_0_7: &str = "[watcher]\nchannel = \"beta\"\npoll_interval = 60\n";
    const STATE_0_7: &str = "{\"signals\":{\"slot-1\":\"2026-11-20T08:00:00\"},\"meta\":{\"stats.starts\":\"12\"},\"signed\":{\"2026-11-19\":\"ok\"}}";

    fn directory(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("checkmate-migration-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("dossier");
        path
    }

    fn installation_0_7(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = directory(name);
        let config = dir.join("config.toml");
        let state = dir.join("state.json");
        fs::write(&config, CONFIG_0_7).expect("config");
        fs::write(&state, STATE_0_7).expect("etat");
        (dir, config, state)
    }

    fn lecture(path: &Path) -> String {
        fs::read_to_string(path).expect("fichier lisible")
    }

    #[test]
    fn sauvegarde_puis_marque_une_seule_fois() {
        let (dir, config, state) = installation_0_7("once");

        let report = migrate(&config, &state).expect("migration");
        assert!(report.migrated);
        assert_eq!(report.backups.len(), 2);
        for backup in &report.backups {
            assert!(
                backup.is_file(),
                "sauvegarde absente : {}",
                backup.display()
            );
        }
        assert_eq!(lecture(&report.backups[0]), CONFIG_0_7);
        assert_eq!(lecture(&report.backups[1]), STATE_0_7);
        let apres: serde_json::Value = serde_json::from_str(&lecture(&state)).expect("etat migre");
        assert_eq!(apres["meta"][MARKER], "done");
        assert_eq!(apres["meta"]["stats.starts"], "12");
        assert_eq!(apres["signed"]["2026-11-19"], "ok");

        let again = migrate(&config, &state).expect("seconde migration");
        assert!(!again.migrated);
        assert_eq!(again.backups, Vec::<PathBuf>::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restaure_installation_0_7_sans_perte() {
        let (dir, config, state) = installation_0_7("rollback");
        migrate(&config, &state).expect("migration");

        fs::write(&config, "[watcher]\nchannel = \"stable\"\n").expect("ecriture Rust");
        fs::write(
            &state,
            "{\"signals\":{},\"meta\":{\"stats.starts\":\"13\"}}",
        )
        .expect("ecriture Rust");

        let restored = rollback(&config, &state).expect("restauration");
        assert_eq!(restored.len(), 2);
        assert_eq!(lecture(&config), CONFIG_0_7);
        assert_eq!(lecture(&state), STATE_0_7);

        let remigre = migrate(&config, &state).expect("migration apres retour");
        assert!(remigre.migrated, "le marqueur doit avoir disparu");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_prend_la_paire_la_plus_recente() {
        let (dir, config, state) = installation_0_7("recente");
        fs::write(dir.join("config.toml.bak-1000"), "ancienne config").expect("ancienne");
        fs::write(dir.join("state.json.bak-1000"), "{\"ancien\":true}").expect("ancienne");
        fs::write(dir.join("config.toml.bak-2000"), "configuration recente").expect("recente");
        fs::write(dir.join("state.json.bak-2000"), "{\"recent\":true}").expect("recente");

        let restored = rollback(&config, &state).expect("restauration");
        assert_eq!(restored, vec![config.clone(), state.clone()]);
        assert_eq!(lecture(&state), "{\"recent\":true}");
        assert_eq!(lecture(&config), "configuration recente");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_gere_des_noms_de_meme_racine() {
        let dir = directory("meme-racine");
        let config = dir.join("profile.toml");
        let state = dir.join("profile.json");
        fs::write(&config, CONFIG_0_7).expect("config");
        fs::write(&state, STATE_0_7).expect("etat");
        migrate(&config, &state).expect("migration");
        fs::write(&config, "modifiee").expect("config modifiee");
        fs::write(&state, "modifie").expect("etat modifie");

        rollback(&config, &state).expect("restauration");
        assert_eq!(lecture(&config), CONFIG_0_7);
        assert_eq!(lecture(&state), STATE_0_7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_recree_un_fichier_vivant_absent() {
        let (dir, config, state) = installation_0_7("vivant-absent");
        migrate(&config, &state).expect("migration");
        fs::remove_file(&state).expect("etat supprime");

        rollback(&config, &state).expect("restauration");
        assert_eq!(lecture(&config), CONFIG_0_7);
        assert_eq!(lecture(&state), STATE_0_7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_refuse_des_chemins_identiques() {
        let (dir, config, state) = installation_0_7("chemins-identiques");
        migrate(&config, &state).expect("migration");
        let error = rollback(&config, &config).expect_err("chemins identiques");
        assert!(error.contains("distincts"), "message : {error}");
        assert_eq!(lecture(&config), CONFIG_0_7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_refuse_une_paire_incomplete() {
        let (dir, config, state) = installation_0_7("paire-incomplete");
        fs::write(dir.join("state.json.bak-2000"), "{\"recent\":true}").expect("recente");

        let error = rollback(&config, &state).expect_err("paire incomplete");
        assert!(error.contains("aucune sauvegarde"), "message : {error}");
        assert_eq!(lecture(&state), STATE_0_7);
        assert_eq!(lecture(&config), CONFIG_0_7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_sans_sauvegarde_echoue() {
        let (_dir, config, state) = installation_0_7("sans-sauvegarde");
        let error = rollback(&config, &state).expect_err("aucune sauvegarde");
        assert!(error.contains("aucune sauvegarde"), "message : {error}");
        assert_eq!(lecture(&state), STATE_0_7);
    }

    #[test]
    fn sans_etat_rien_ne_change() {
        let dir = directory("vide");
        let report = migrate(&dir.join("config.toml"), &dir.join("state.json")).expect("no-op");
        assert!(!report.migrated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_supprime_les_sauvegardes() {
        let (dir, config, state) = installation_0_7("purge");

        let report = migrate(&config, &state).expect("migration");
        assert!(report.migrated);
        assert_eq!(report.backups.len(), 2);
        assert!(backups(&config).next().is_some());
        assert!(backups(&state).next().is_some());

        let removed = purge(&config, &state).expect("purge");
        assert_eq!(removed.len(), 2);
        assert!(backups(&config).next().is_none());
        assert!(backups(&state).next().is_none());

        // Idempotent : une seconde purge ne supprime rien.
        let again = purge(&config, &state).expect("purge");
        assert_eq!(again.len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
