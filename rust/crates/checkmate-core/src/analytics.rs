//! Compteurs d'usage anonymes : construction du payload et opt-out.
//!
//! Port de `watcher/src/checkmate_watcher/analytics.py` pour les regles pures.
//! Aucun cookie, aucune adresse IP. Seul un identifiant d'installation aleatoire
//! compte les utilisateurs uniques. Quand l'assistance a distance est active,
//! le nom de l'ordinateur et le compte CESAR configure sont joints pour
//! retrouver l'appareil.

use serde::Serialize;

use crate::state::State;

/// Endpoint de collecte.
pub const DEFAULT_ENDPOINT: &str = "https://main.mprnl.fr/cm-stats/api/event";
/// Variable d'environnement qui desactive l'envoi.
pub const DISABLE_ENV: &str = "CHECKMATE_ANALYTICS";
/// Valeur publique envoyee dans l'en-tete d'ingestion.
pub const REQUEST_TAG: &str = "checkmate-stats-public-ingest";
/// Nom de l'en-tete d'ingestion.
pub const INGEST_HEADER: &str = "X-CheckMate-Key";
/// Delai d'envoi, en secondes.
pub const TIMEOUT_SECONDS: u64 = 5;
/// Cle d'etat qui garantit un seul envoi d'installation.
pub const INSTALL_SENT_KEY: &str = "analytics.install_sent";
/// Derniere version vue, pour signaler un passage de version au demarrage.
pub const VERSION_SEEN_KEY: &str = "analytics.version";
/// Dernier etat de sante envoye, pour n'annoncer que les changements.
pub const HEALTH_KEY: &str = "analytics.health";
/// Etat de sante envoye au collecteur, sans texte libre.
pub const HEALTH_OK: &str = "ok";
pub const HEALTH_PASSWORD: &str = "password";
pub const HEALTH_CREDENTIALS: &str = "credentials";
pub const HEALTH_ERROR: &str = "error";

/// Evenement envoye au collecteur.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Payload {
    pub install: String,
    pub event: String,
    pub version: String,
    pub os: String,
    /// Nom de l'ordinateur, pour retrouver l'appareil dans l'assistance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Compte CESAR configure, pour la meme raison.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cesar: Option<String>,
    /// Sante de la surveillance, en code court et sans texte libre.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

/// Nettoie une identite d'assistance : 64 caracteres au plus, sans espace.
///
/// Les caracteres autorises suffisent aux noms de machine et de compte ; tout
/// le reste est retire pour ne jamais envoyer de texte libre.
#[must_use]
pub fn clean_identity(value: &str) -> Option<String> {
    let cleaned: String = value
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@' | '\\')
        })
        .take(64)
        .collect();
    let cleaned =
        cleaned.trim_matches(|character: char| matches!(character, '-' | '_' | '.' | '@' | '\\'));
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_owned())
    }
}

/// Nom de plateforme normalise, comme `analytics._platform_name`.
#[must_use]
pub fn platform_name(system: &str) -> &'static str {
    match system.to_lowercase().as_str() {
        "windows" => "windows",
        "darwin" | "macos" => "macos",
        "linux" => "linux",
        _ => "other",
    }
}

/// Desactivation par variable d'environnement ou par configuration.
#[must_use]
pub fn enabled(config_enabled: bool, environment: Option<&str>) -> bool {
    if environment.is_some_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "0" | "false" | "non" | "off"
        )
    }) {
        return false;
    }
    config_enabled
}

/// Un identifiant d'installation est valide entre 8 et 64 caracteres.
#[must_use]
pub fn valid_install_id(value: &str) -> bool {
    (8..=64).contains(&value.len())
}

/// Construit le payload, cle par cle comme Python.
#[must_use]
pub fn payload(install: &str, event: &str, version: &str, system: &str) -> Payload {
    Payload {
        install: install.to_owned(),
        event: event.to_owned(),
        version: version.to_owned(),
        os: platform_name(system).to_owned(),
        host: None,
        cesar: None,
        health: None,
    }
}

/// Etat de sante a publier, deduit de la derniere erreur non resolue.
///
/// Un `last_ok_at` posterieur efface l'erreur : la machine est saine meme si
/// `last_error_kind` garde la trace du dernier incident.
#[must_use]
pub fn health(
    kind: Option<&str>,
    last_error_at: Option<&str>,
    last_ok_at: Option<&str>,
) -> &'static str {
    let unresolved = last_error_at.is_some_and(|error| last_ok_at.is_none_or(|ok| ok < error));
    if !unresolved {
        return HEALTH_OK;
    }
    match kind {
        Some("password") => HEALTH_PASSWORD,
        Some("credentials") => HEALTH_CREDENTIALS,
        _ => HEALTH_ERROR,
    }
}

/// Enregistre l'installation une seule fois et dit si l'envoi doit partir.
pub fn record_startup(state: &mut State) -> bool {
    if state.meta(INSTALL_SENT_KEY) == Some("1") {
        return false;
    }
    state.set_meta(INSTALL_SENT_KEY, "1");
    true
}

/// Signale un passage de version une seule fois, et dit si l'envoi doit partir.
///
/// Sert de point de contact a l'assistance : la machine se signale avec sa
/// version et son identite des le premier demarrage de la nouvelle version,
/// sans attendre une signature.
pub fn record_checkin(state: &mut State, version: &str) -> bool {
    if state.meta(VERSION_SEEN_KEY) == Some(version) {
        return false;
    }
    state.set_meta(VERSION_SEEN_KEY, version);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_sans_identite() {
        let value =
            serde_json::to_value(payload("abc12345", "install", "1.0.0", "linux")).expect("json");
        assert_eq!(value["install"], "abc12345");
        assert_eq!(value["event"], "install");
        assert_eq!(value["version"], "1.0.0");
        assert_eq!(value["os"], "linux");
        assert!(value.get("username").is_none());
    }

    #[test]
    fn nettoie_les_identites_d_assistance() {
        assert_eq!(
            clean_identity("PC-DE-MATTIA"),
            Some("PC-DE-MATTIA".to_owned())
        );
        assert_eq!(
            clean_identity(" jean.dupont@exemple.fr "),
            Some("jean.dupont@exemple.fr".to_owned())
        );
        assert_eq!(clean_identity("a b\tc"), Some("abc".to_owned()));
        assert_eq!(
            clean_identity(&"x".repeat(80)).map(|value| value.len()),
            Some(64)
        );
        assert_eq!(clean_identity("   "), None);
        assert_eq!(clean_identity("--.."), None);
    }

    #[test]
    fn opt_out_respecte() {
        assert!(!enabled(true, Some("0")));
        assert!(!enabled(true, Some("off")));
        assert!(enabled(true, None));
        assert!(!enabled(false, None));
    }

    #[test]
    fn installation_envoyee_une_seule_fois() {
        let mut state = State::default();
        assert!(record_startup(&mut state));
        assert!(!record_startup(&mut state));
    }

    #[test]
    fn un_seul_contact_par_version() {
        let mut state = State::default();
        assert!(record_checkin(&mut state, "1.1.1"));
        assert!(!record_checkin(&mut state, "1.1.1"));
        assert!(record_checkin(&mut state, "1.2.0"));
    }

    #[test]
    fn deduit_la_sante_de_la_derniere_erreur() {
        assert_eq!(health(None, None, None), HEALTH_OK);
        assert_eq!(
            health(Some("password"), Some("2026-12-14T09:00:00"), None),
            HEALTH_PASSWORD
        );
        assert_eq!(
            health(
                Some("credentials"),
                Some("2026-12-14T09:00:00"),
                Some("2026-12-14T08:00:00")
            ),
            HEALTH_CREDENTIALS
        );
        assert_eq!(
            health(
                Some("password"),
                Some("2026-12-14T09:00:00"),
                Some("2026-12-14T09:05:00")
            ),
            HEALTH_OK
        );
        assert_eq!(
            health(Some("watcher"), Some("2026-12-14T09:00:00"), None),
            HEALTH_ERROR
        );
    }

    #[test]
    fn identifiant_borne() {
        assert!(!valid_install_id("court"));
        assert!(valid_install_id("0123456789abcdef0123456789abcdef"));
        assert!(!valid_install_id(&"a".repeat(65)));
    }
}
