//! Paquet de support sans secrets, dans le meme format que Python.
//!
//! L'archive ne contient que `diagnostic.txt`, `config-sans-secrets.toml`,
//! `logs.txt` et les fichiers de `diagnostics/`. Aucun mot de passe, cookie ni
//! signature n'est ecrit. Le nom reste `checkmate-support-<horodatage>.zip`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use checkmate_core::config::{Config, config_to_toml_string};
use checkmate_core::support::{
    ARCHIVE_CONFIG, ARCHIVE_DIAGNOSTICS, ARCHIVE_LOGS, ARCHIVE_SUMMARY, LOG_BACKUPS,
    MAX_DIAGNOSTIC_BYTES, bundle_name, log_tail,
};
use time::OffsetDateTime;
use time::macros::format_description;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::signature_preview;

/// Construit l'archive et rend son chemin.
pub fn build_support_bundle(
    config: &Config,
    config_path: &Path,
    output: Option<&Path>,
    diagnostics_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let target = resolve_target(output)?;
    let preview = signature_preview::render(&config.signature.file, config.signature.padding_ratio);
    let summary = diagnostics(config, config_path, preview.is_some());
    let config_text = config_to_toml_string(config, None, None);
    let log_text = read_log();
    let folder =
        diagnostics_dir.map_or_else(crate::paths::default_diagnostics_dir, Path::to_path_buf);
    write_archive(
        &target,
        &summary,
        &config_text,
        &log_text,
        &folder,
        preview.as_deref(),
    )?;
    Ok(target)
}

fn resolve_target(output: Option<&Path>) -> Result<PathBuf, String> {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let stamp = now
        .format(&format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .unwrap_or_default();
    let target = output.map_or_else(
        || crate::paths::desktop_dir().join(bundle_name(&stamp)),
        Path::to_path_buf,
    );
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("dossier de support impossible : {error}"))?;
    }
    Ok(target)
}

fn read_log() -> String {
    read_log_excerpt(&crate::paths::default_log_file())
}

/// Lit le journal courant puis ses archives `.1` a `.5`.
///
/// Les fichiers sont assembles du plus ancien au plus recent. La redaction et
/// les plafonds de `log_tail` s'appliquent a l'ensemble : une entree ancienne
/// presente dans une archive reste visible tant qu'elle tient dans les 3000
/// dernieres lignes et les 512 Kio.
fn read_log_excerpt(log_file: &Path) -> String {
    let mut chunks: Vec<String> = Vec::new();
    for index in (1..=LOG_BACKUPS).rev() {
        let rotated = rotated_path(log_file, index);
        if let Ok(text) = fs::read_to_string(&rotated) {
            chunks.push(text);
        }
    }
    match fs::read_to_string(log_file) {
        Ok(text) => chunks.push(text),
        Err(_) if chunks.is_empty() => {
            return format!("[aucun log dans {}]", log_file.display());
        }
        Err(_) => {}
    }
    log_tail(&chunks.join("\n"))
}

fn rotated_path(log_file: &Path, index: u32) -> PathBuf {
    let name = log_file.file_name().map_or_else(
        || "checkmate-watcher.log".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    log_file.with_file_name(format!("{name}.{index}"))
}

fn diagnostics(config: &Config, config_path: &Path, preview: bool) -> String {
    let password = if config.cesar.password.is_empty() {
        "absent"
    } else {
        "present"
    };
    let signature = if preview {
        "apercu joint (aucun point brut)"
    } else {
        "illisible, exclue du paquet"
    };
    [
        format!("version: {} (build rust)", checkmate_core::VERSION),
        format!("os: {} {}", std::env::consts::OS, std::env::consts::ARCH),
        format!("runtime: rust {}", env!("CARGO_PKG_VERSION")),
        format!("config: {}", config_path.display()),
        format!("mot de passe: {password}"),
        format!("signature: {signature}"),
        format!("trousseau: {}", crate::credentials::keyring_available()),
        format!("demarrage auto: {}", crate::autostart::is_enabled()),
        format!("profil: {}", config.watcher.profile_dir.display()),
        format!("logs: {}", crate::paths::default_log_file().display()),
        format!(
            "diagnostics: {}",
            crate::paths::default_diagnostics_dir().display()
        ),
    ]
    .join("\n")
}

fn write_archive(
    target: &Path,
    summary: &str,
    config_text: &str,
    log_text: &str,
    diagnostics_dir: &Path,
    preview: Option<&[u8]>,
) -> Result<(), String> {
    let file = create_private_archive(target)
        .map_err(|error| format!("creation de l'archive impossible : {error}"))?;
    let mut archive = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let entries = [
        (ARCHIVE_SUMMARY, format!("{summary}\n")),
        (ARCHIVE_CONFIG, config_text.to_owned()),
        (ARCHIVE_LOGS, format!("{log_text}\n")),
    ];
    for (name, content) in entries {
        archive
            .start_file(name, options)
            .map_err(|error| format!("entree d'archive impossible : {error}"))?;
        archive
            .write_all(content.as_bytes())
            .map_err(|error| format!("ecriture d'archive impossible : {error}"))?;
    }
    write_preview(&mut archive, options, preview)?;
    add_diagnostics(&mut archive, options, diagnostics_dir)?;
    archive
        .finish()
        .map_err(|error| format!("finalisation de l'archive impossible : {error}"))?;
    Ok(())
}

/// Cree l'archive en lecture reservee au proprietaire.
///
/// Le paquet peut contenir l'apercu de la signature : sur Unix il reste en
/// 0600 jusqu'a ce que l'utilisateur le partage lui-meme.
fn create_private_archive(target: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Ajoute l'apercu s'il a pu etre rendu ; son absence est normale.
fn write_preview(
    archive: &mut ZipWriter<fs::File>,
    options: SimpleFileOptions,
    preview: Option<&[u8]>,
) -> Result<(), String> {
    let Some(bytes) = preview else {
        return Ok(());
    };
    archive
        .start_file(signature_preview::ARCHIVE_NAME, options)
        .map_err(|error| format!("entree d'apercu impossible : {error}"))?;
    archive
        .write_all(bytes)
        .map_err(|error| format!("ecriture d'apercu impossible : {error}"))?;
    Ok(())
}

fn add_diagnostics(
    archive: &mut ZipWriter<fs::File>,
    options: SimpleFileOptions,
    directory: &Path,
) -> Result<(), String> {
    if !directory.is_dir() {
        return Ok(());
    }
    let mut total = 0_u64;
    let mut paths: Vec<PathBuf> = walk(directory);
    paths.sort();
    for path in paths {
        let Ok(relative) = path.strip_prefix(directory) else {
            continue;
        };
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if total + metadata.len() > MAX_DIAGNOSTIC_BYTES {
            break;
        }
        let name = format!(
            "{ARCHIVE_DIAGNOSTICS}{}",
            relative.to_string_lossy().replace('\\', "/")
        );
        archive
            .start_file(name, options)
            .map_err(|error| format!("entrée de diagnostic impossible : {error}"))?;
        let bytes = fs::read(&path)
            .map_err(|error| format!("lecture de diagnostic impossible : {error}"))?;
        archive
            .write_all(&bytes)
            .map_err(|error| format!("écriture de diagnostic impossible : {error}"))?;
        total += metadata.len();
    }
    Ok(())
}

fn walk(directory: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return paths;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            paths.extend(walk(&path));
        } else {
            paths.push(path);
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkmate_core::config::{DefaultPaths, default_config};
    use std::io::Read;

    #[test]
    fn joint_les_archives_de_rotation_et_redige() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-support-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("dossier");
        let log = directory.join("checkmate-watcher.log");
        let text = |index: u32| format!("12:00:0{index} INFO checkmate: archive {index}\n");
        for index in 1..=LOG_BACKUPS {
            fs::write(
                directory.join(format!("checkmate-watcher.log.{index}")),
                text(index),
            )
            .expect("archive");
        }
        fs::write(
            directory.join("checkmate-watcher.log.5"),
            "09:00:00 INFO checkmate: entree du 27 novembre\nmot de passe: secret-du-compte\n",
        )
        .expect("archive ancienne");
        fs::write(&log, "18:00:00 INFO checkmate: cycle recent\n").expect("journal");
        let excerpt = read_log_excerpt(&log);
        assert!(excerpt.contains("entree du 27 novembre"));
        assert!(excerpt.contains("cycle recent"));
        assert!(excerpt.contains("archive 1"));
        assert!(!excerpt.contains("secret-du-compte"));
        assert!(excerpt.contains("[ligne masquee]"));
        let ancienne = excerpt.find("entree du 27 novembre").expect("ancienne");
        let recente = excerpt.find("cycle recent").expect("recente");
        assert!(
            ancienne < recente,
            "les archives doivent preceder le journal"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn logs_txt_inclut_le_saut_de_ligne_dans_la_limite() {
        let limit = checkmate_core::support::MAX_LOG_BYTES;
        let directory =
            std::env::temp_dir().join(format!("checkmate-support-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("dossier");
        let log = directory.join("checkmate-watcher.log");
        fs::write(&log, "a".repeat(limit)).expect("journal");
        let excerpt = read_log_excerpt(&log);
        assert!(
            excerpt.len() < limit,
            "logs.txt doit rester sous {limit} octets"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn archive_sans_secret_et_liste_blanche() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-support-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("dossier");
        let mut config = default_config(&DefaultPaths::placeholder(), "1.0.0-beta.4");
        config.cesar.password = "secret-du-compte".to_owned();
        config.signature.file = directory.join("signature-absente.json");
        let bundle = directory.join("bundle.zip");
        let path = build_support_bundle(
            &config,
            &directory.join("config.toml"),
            Some(&bundle),
            Some(&directory.join("absent")),
        )
        .expect("archive");
        let file = fs::File::open(path).expect("ouverture");
        let mut archive = zip::ZipArchive::new(file).expect("zip");
        let names: Vec<String> = (0..archive.len())
            .filter_map(|index| {
                archive
                    .by_index(index)
                    .ok()
                    .and_then(|entry| entry.name().ok().map(|name| name.to_string()))
            })
            .collect();
        assert!(names.contains(&"diagnostic.txt".to_owned()));
        assert!(names.contains(&"config-sans-secrets.toml".to_owned()));
        assert!(names.contains(&"logs.txt".to_owned()));
        let mut content = String::new();
        for name in &names {
            let mut entry = archive.by_name(name).expect("entree");
            let mut text = String::new();
            entry.read_to_string(&mut text).expect("lecture");
            content.push_str(&text);
        }
        assert!(!content.contains("secret-du-compte"));
        assert!(content.contains("version:"));
        assert!(names.iter().all(|name| {
            matches!(
                name.as_str(),
                "diagnostic.txt"
                    | "config-sans-secrets.toml"
                    | "logs.txt"
                    | signature_preview::ARCHIVE_NAME
            ) || name.starts_with("diagnostics/")
        }));
        let _ = fs::remove_dir_all(&directory);
    }

    fn reference_archive(directory: &std::path::Path, signature: &[u8]) -> PathBuf {
        fs::create_dir_all(directory).expect("dossier");
        let signature_file = directory.join("signature.json");
        fs::write(&signature_file, signature).expect("signature");
        let mut config = default_config(&DefaultPaths::placeholder(), "1.0.0-beta.4");
        config.signature.file = signature_file;
        let bundle = directory.join("bundle.zip");
        build_support_bundle(
            &config,
            &directory.join("config.toml"),
            Some(&bundle),
            Some(&directory.join("absent")),
        )
        .expect("archive")
    }

    fn archive_names(archive: &mut zip::ZipArchive<fs::File>) -> Vec<String> {
        (0..archive.len())
            .filter_map(|index| {
                archive
                    .by_index(index)
                    .ok()
                    .and_then(|entry| entry.name().ok().map(|name| name.to_string()))
            })
            .collect()
    }

    #[test]
    fn joint_un_apercu_sans_points_bruts() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-preview-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let signature = br#"[
            {"x": 10, "y": 90, "type": "start"},
            {"x": 60, "y": 20, "type": "move"},
            {"x": 110, "y": 95, "type": "move"},
            {"x": 160, "y": 25, "type": "end"}
        ]"#;
        let path = reference_archive(&directory, signature);
        let file = fs::File::open(path).expect("ouverture");
        let mut archive = zip::ZipArchive::new(file).expect("zip");
        let names = archive_names(&mut archive);
        assert!(names.contains(&signature_preview::ARCHIVE_NAME.to_owned()));
        assert!(!names.contains(&"signature.json".to_owned()));
        let mut text = String::new();
        for name in &names {
            if name.starts_with("diagnostics/")
                || std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            {
                continue;
            }
            let mut entry = archive.by_name(name).expect("entree");
            entry.read_to_string(&mut text).expect("lecture");
        }
        assert!(text.contains("signature: apercu joint"));
        assert!(!text.contains("\"x\":"), "aucun point brut dans le texte");
        assert!(!text.contains("\"y\":"), "aucun point brut dans le texte");
        let mut preview = Vec::new();
        archive
            .by_name(signature_preview::ARCHIVE_NAME)
            .expect("apercu")
            .read_to_end(&mut preview)
            .expect("lecture apercu");
        let decoder = png::Decoder::new(preview.as_slice());
        let reader = decoder.read_info().expect("png");
        assert_eq!(reader.info().width, signature_preview::PREVIEW_WIDTH);
        assert_eq!(reader.info().height, signature_preview::PREVIEW_HEIGHT);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    #[cfg(unix)]
    fn archive_reservee_au_proprietaire() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("checkmate-perms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let path = reference_archive(
            &directory,
            br#"[{"x":0,"y":0,"type":"start"},{"x":40,"y":20,"type":"end"}]"#,
        );
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn sans_apercu_si_la_signature_est_illisible() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-preview-ko-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let path = reference_archive(&directory, b"pas du json");
        let file = fs::File::open(path).expect("ouverture");
        let mut archive = zip::ZipArchive::new(file).expect("zip");
        let names = archive_names(&mut archive);
        assert!(!names.contains(&signature_preview::ARCHIVE_NAME.to_owned()));
        let mut summary = String::new();
        archive
            .by_name("diagnostic.txt")
            .expect("diagnostic")
            .read_to_string(&mut summary)
            .expect("lecture");
        assert!(summary.contains("signature: illisible"));
        let _ = fs::remove_dir_all(&directory);
    }
}
