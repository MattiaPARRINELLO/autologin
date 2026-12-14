//! Envoi des statistiques anonymes.
//!
//! L'identifiant d'installation est un hexadecimal aleatoire de 32 caracteres,
//! ecrit en 0600. Le payload garde le format de `analytics.py` : aucun cookie,
//! aucune donnee CESAR, hors le nom de l'ordinateur et le compte configure
//! quand l'assistance a distance est active.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use checkmate_core::analytics::{self, INGEST_HEADER, Payload, REQUEST_TAG, TIMEOUT_SECONDS};
use checkmate_core::config::Config;
use checkmate_core::state::State;
use rand::Rng;

use crate::http::Http;
use crate::state_io::StateStore;

/// Chemin par defaut de l'identifiant d'installation.
#[must_use]
pub fn install_id_path() -> PathBuf {
    crate::paths::default_install_id_file()
}

/// Identifiant stable, cree au premier lancement.
#[must_use]
pub fn install_id(path: &Path) -> String {
    if let Ok(existing) = fs::read_to_string(path) {
        let value = existing.trim().to_owned();
        if analytics::valid_install_id(&value) {
            return value;
        }
    }
    let value = random_id();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::write(path, format!("{value}\n")).is_ok() {
        restrict(path);
    }
    value
}

fn random_id() -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0_u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let mut output = String::with_capacity(32);
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o600);
            let _ = fs::set_permissions(path, permissions);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "User-Agent".to_owned(),
            format!("checkmate-watcher/{}", checkmate_core::VERSION),
        ),
        (INGEST_HEADER.to_owned(), REQUEST_TAG.to_owned()),
    ])
}

/// Envoie un payload et dit si le serveur l'a accepte.
pub fn post(endpoint: &str, payload: &Payload) -> bool {
    let client = Http::new(std::time::Duration::from_secs(TIMEOUT_SECONDS));
    let body = serde_json::to_string(payload).unwrap_or_default();
    match client.post_json(endpoint, &body, &headers()) {
        Ok(status) if (200..300).contains(&status) => true,
        Ok(status) => {
            crate::log::info(&format!("statistique refusee : statut {status}"));
            false
        }
        Err(error) => {
            crate::log::info(&format!("statistique non envoyee : {error}"));
            false
        }
    }
}

/// Envoie un evenement de facon synchrone.
///
/// Le moteur peut s'arreter juste apres (fin de signature, `--once`) : un
/// envoi en tache de fond serait tue avant de partir.
fn send(config: &Config, event: &str, state: &StateStore) -> bool {
    if !analytics::enabled(
        config.analytics.enabled,
        std::env::var(analytics::DISABLE_ENV).ok().as_deref(),
    ) {
        return false;
    }
    let mut payload = analytics::payload(
        &install_id(&install_id_path()),
        event,
        checkmate_core::VERSION,
        std::env::consts::OS,
    );
    if config.support.enabled {
        payload.host = analytics::clean_identity(&hostname());
        payload.cesar = analytics::clean_identity(&config.cesar.username);
    }
    payload.health = Some(current_health(state).to_owned());
    post(&config.analytics.endpoint, &payload)
}

/// Etat de sante courant, deduit de l'etat local.
fn current_health(state: &StateStore) -> &'static str {
    analytics::health(
        state.meta("last_error_kind"),
        state.meta("last_error_at"),
        state.meta("last_ok_at"),
    )
}

/// Nom de l'ordinateur, tel que l'OS l'expose.
fn hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return value;
        }
    }
    if let Ok(value) = fs::read_to_string("/proc/sys/kernel/hostname") {
        return value;
    }
    String::new()
}

/// Signale une installation, ou un changement de version, au demarrage.
pub fn record_startup(config: &Config, state: &mut StateStore) {
    if !analytics::enabled(
        config.analytics.enabled,
        std::env::var(analytics::DISABLE_ENV).ok().as_deref(),
    ) {
        return;
    }
    let first = state.meta(analytics::INSTALL_SENT_KEY) != Some("1");
    let version_changed = state.meta(analytics::VERSION_SEEN_KEY) != Some(checkmate_core::VERSION);
    if !first && (!config.support.enabled || !version_changed) {
        return;
    }
    let event = if first { "install" } else { "checkin" };
    // Ne marquer qu'apres un envoi accepte : une machine hors ligne au
    // demarrage reessaiera au prochain lancement au lieu de rester invisible.
    if !send(config, event, state) {
        return;
    }
    if first {
        let _ = state.set_meta(analytics::INSTALL_SENT_KEY, "1");
    }
    let _ = state.set_meta(analytics::VERSION_SEEN_KEY, checkmate_core::VERSION);
    let _ = state.set_meta(analytics::HEALTH_KEY, current_health(state));
    let _ = state.save();
}

/// Enregistre une signature reussie, sans donnee personnelle.
pub fn record_signature(config: &Config, state: &mut StateStore) {
    if !analytics::enabled(
        config.analytics.enabled,
        std::env::var(analytics::DISABLE_ENV).ok().as_deref(),
    ) {
        return;
    }
    let _ = state.increment("analytics.signatures", 1);
    send(config, "signature", state);
}

/// Signale un changement de sante de la surveillance.
///
/// Un mot de passe expire ou des identifiants refuses ne se resolvent pas
/// seuls : sans cet evenement le collecteur ne voit jamais l'incident.
pub fn record_health(config: &Config, state: &mut StateStore) {
    if !analytics::enabled(
        config.analytics.enabled,
        std::env::var(analytics::DISABLE_ENV).ok().as_deref(),
    ) {
        return;
    }
    let health = current_health(state);
    if state.meta(analytics::HEALTH_KEY) == Some(health) {
        return;
    }
    if !send(config, "health", state) {
        return;
    }
    let _ = state.set_meta(analytics::HEALTH_KEY, health);
    let _ = state.save();
}

/// Construit un payload pur, expose pour les tests.
#[must_use]
pub fn payload_for(state: &State, event: &str) -> Payload {
    let _ = state;
    analytics::payload(
        &install_id(&install_id_path()),
        event,
        checkmate_core::VERSION,
        std::env::consts::OS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiant_stable_et_borne() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-install-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("dossier");
        let path = directory.join("install-id");
        let first = install_id(&path);
        let second = install_id(&path);
        assert_eq!(first, second);
        assert_eq!(first.len(), 32);
        assert!(analytics::valid_install_id(&first));
        let _ = fs::remove_dir_all(&directory);
    }
}
