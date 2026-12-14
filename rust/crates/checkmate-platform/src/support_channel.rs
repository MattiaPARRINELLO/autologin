//! Canal de commandes pour l'assistance a distance.
//!
//! Le moteur interroge `GET {endpoint}/commands` au demarrage puis toutes les
//! 60 s, verifie la signature ML-DSA-65 de chaque commande et n'execute que les
//! trois actions prevues : `logs`, `update` et `restart`. Une commande expiree
//! ou mal signee est ignoree. Le resultat part sur `POST {endpoint}/result`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use checkmate_core::config::Config;
use checkmate_core::support::{
    self, CommandAction, MAX_LOG_UPLOAD_BYTES, SignedCommand, SupportError,
};
use time::OffsetDateTime;

use crate::http::Http;
use crate::logging::Logger;
use crate::state_io::StateStore;
use crate::{analytics_io, paths, support_io};

/// Intervalle d'interrogation du canal.
pub const POLL_INTERVAL_SECONDS: u64 = 60;
/// Duree maximale du depot des journaux.
///
/// 10 Mio a 1 Mbit/s prennent deja 80 s : le client des commandes, limite a
/// 10 s, ne peut pas servir pour l'archive.
pub const LOG_UPLOAD_TIMEOUT_SECONDS: u64 = 300;
/// Cle d'etat des identifiants deja traites.
const SEEN_KEY: &str = "support.seen_ids";
/// Nombre d'identifiants conserves pour ne pas rejouer une commande.
const SEEN_LIMIT: usize = 50;

/// Verrou qui empeche deux interrogations simultanees.
static POLL_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, serde::Serialize)]
struct CommandResult<'a> {
    install: &'a str,
    id: &'a str,
    status: &'a str,
    detail: &'a str,
}

/// Contexte partage par une interrogation du canal.
struct Context<'a> {
    client: &'a Http,
    config: &'a Config,
    config_path: &'a Path,
    logger: &'a Logger,
}

fn user_agent() -> String {
    format!("checkmate-watcher/{}", checkmate_core::VERSION)
}

fn headers() -> BTreeMap<String, String> {
    BTreeMap::from([("User-Agent".to_owned(), user_agent())])
}

fn endpoint(config: &Config, suffix: &str) -> String {
    format!("{}{suffix}", config.support.endpoint.trim_end_matches('/'))
}

fn seen_ids(state: &StateStore) -> Vec<String> {
    state
        .meta(SEEN_KEY)
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .unwrap_or_default()
}

fn mark_seen(state: &mut StateStore, id: &str) {
    let mut ids = seen_ids(state);
    if ids.iter().any(|seen| seen == id) {
        return;
    }
    ids.push(id.to_owned());
    let excess = ids.len().saturating_sub(SEEN_LIMIT);
    if excess > 0 {
        ids.drain(..excess);
    }
    if let Ok(encoded) = serde_json::to_string(&ids) {
        let _ = state.set_meta(SEEN_KEY, encoded);
    }
}

/// Interroge le canal et execute les commandes verifiees.
///
/// Ne leve jamais d'erreur : une panne reseau, une cle absente ou une commande
/// invalide sont journalisees puis ignorees.
pub fn poll(
    client: &Http,
    config: &Config,
    state: &mut StateStore,
    config_path: &Path,
    logger: &Logger,
) {
    if !config.support.enabled {
        return;
    }
    let Ok(_guard) = POLL_LOCK.try_lock() else {
        return;
    };
    let install = analytics_io::install_id(&analytics_io::install_id_path());
    let url = endpoint(
        config,
        &format!(
            "/commands?install={install}&version={}",
            checkmate_core::VERSION
        ),
    );
    let reply = match client.get(&url, "application/json", &user_agent()) {
        Ok(response) if response.is_success() => response.body,
        Ok(response) => {
            logger.debug(
                "support",
                &format!("canal indisponible : statut {}", response.status),
            );
            return;
        }
        Err(error) => {
            logger.debug("support", &format!("canal injoignable : {error}"));
            return;
        }
    };
    let (commands, skipped) = parse_commands(&reply);
    if skipped > 0 {
        logger.warn(
            "support",
            &format!("{skipped} commande(s) illisible(s) ignoree(s)"),
        );
    }
    let context = Context {
        client,
        config,
        config_path,
        logger,
    };
    for command in commands {
        handle_command(&context, state, &install, &command);
    }
}

/// Analyse les commandes une par une : une entree invalide ne doit pas faire
/// perdre les autres du meme lot.
fn parse_commands(reply: &str) -> (Vec<SignedCommand>, usize) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(reply) else {
        return (Vec::new(), 0);
    };
    let Some(items) = value.get("commands").and_then(serde_json::Value::as_array) else {
        return (Vec::new(), 0);
    };
    let mut commands = Vec::with_capacity(items.len());
    let mut skipped = 0;
    for item in items {
        match serde_json::from_value::<SignedCommand>(item.clone()) {
            Ok(command) => commands.push(command),
            Err(_) => skipped += 1,
        }
    }
    (commands, skipped)
}

fn handle_command(
    context: &Context<'_>,
    state: &mut StateStore,
    install: &str,
    command: &SignedCommand,
) {
    if seen_ids(state).iter().any(|seen| seen == &command.id) {
        return;
    }
    let verified = support::verify_command(
        command,
        install,
        support::DEFAULT_SIGN_PUBKEY_HEX,
        OffsetDateTime::now_utc(),
    );
    let (status, detail) = match verified {
        Ok(action) => execute(context, state, install, command, action),
        Err(error) => {
            context.logger.warn(
                "support",
                &format!("commande {} refusee : {error}", command.id),
            );
            ("error", error.to_string())
        }
    };
    mark_seen(state, &command.id);
    let _ = state.save();
    post_result(
        context.client,
        context.config,
        install,
        &command.id,
        status,
        &detail,
    );
}

fn execute(
    context: &Context<'_>,
    state: &mut StateStore,
    install: &str,
    command: &SignedCommand,
    action: CommandAction,
) -> (&'static str, String) {
    match action {
        CommandAction::Logs => run_logs(context, install, &command.id),
        CommandAction::Update => match spawn_update(context.config_path) {
            Ok(()) => {
                context
                    .logger
                    .info("support", "mise a jour demandee par l'assistance");
                ("ok", "mise a jour lancee".to_owned())
            }
            Err(error) => {
                context.logger.error("support", &error);
                ("error", error)
            }
        },
        CommandAction::Restart => match request_restart(state, context.config_path) {
            Ok(()) => {
                context
                    .logger
                    .info("support", "redemarrage demande par l'assistance");
                ("ok", "redemarrage du moteur demande".to_owned())
            }
            Err(error) => {
                context.logger.error("support", &error);
                ("error", error)
            }
        },
    }
}

/// Demande l'arret du moteur puis lance un veilleur qui le relance.
///
/// Le veilleur attend la disparition de l'instance avant de demarrer : sous
/// Windows, rien d'autre ne relance le processus apres un arret propre.
fn request_restart(state: &mut StateStore, config_path: &Path) -> Result<(), String> {
    state
        .set_meta("stop_requested", "1")
        .map_err(|error| format!("arret impossible : {error}"))?;
    state
        .save()
        .map_err(|error| format!("etat non enregistre : {error}"))?;
    spawn_watchdog(config_path)
}

fn spawn_watchdog(config_path: &Path) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("executable introuvable : {error}"))?;
    let mut command = std::process::Command::new(executable);
    command
        .args(["watchdog", "--config"])
        .arg(config_path)
        .args(["--wait", "60"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::hide_console(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("lancement du veilleur impossible : {error}"))
}

fn run_logs(context: &Context<'_>, install: &str, id: &str) -> (&'static str, String) {
    let directory = match tempfile::tempdir() {
        Ok(directory) => directory,
        Err(error) => return ("error", format!("dossier temporaire impossible : {error}")),
    };
    let target = directory.path().join("support.zip");
    let archive = match support_io::build_support_bundle(
        context.config,
        context.config_path,
        Some(&target),
        None,
    ) {
        Ok(path) => path,
        Err(error) => return ("error", error),
    };
    let bytes = match std::fs::read(&archive) {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                "error",
                format!("lecture de l'archive impossible : {error}"),
            );
        }
    };
    if bytes.len() > MAX_LOG_UPLOAD_BYTES {
        return (
            "error",
            format!("archive trop volumineuse : {} octets", bytes.len()),
        );
    }
    let envelope = match support::encrypt_log(support::DEFAULT_LOG_PUBKEY_HEX, &bytes) {
        Ok(envelope) => envelope,
        Err(SupportError::MissingPublicKey) => {
            return (
                "error",
                "cle publique de journaux absente du binaire".to_owned(),
            );
        }
        Err(error) => return ("error", error.to_string()),
    };
    if envelope.len() > MAX_LOG_UPLOAD_BYTES {
        return (
            "error",
            format!("enveloppe trop volumineuse : {} octets", envelope.len()),
        );
    }
    let url = endpoint(context.config, &format!("/logs?install={install}&id={id}"));
    let upload = Http::new(std::time::Duration::from_secs(LOG_UPLOAD_TIMEOUT_SECONDS));
    match upload.post_bytes(&url, &envelope, "application/octet-stream", &headers()) {
        Ok(status) if (200..300).contains(&status) => {
            context.logger.info(
                "support",
                &format!("journaux deposes ({} octets chiffres)", envelope.len()),
            );
            (
                "ok",
                format!("journaux chiffres deposes ({} octets)", bytes.len()),
            )
        }
        Ok(status) => {
            let detail = format!("depot des journaux refuse : statut {status}");
            context.logger.warn("support", &detail);
            ("error", detail)
        }
        Err(error) => {
            let detail = format!("depot des journaux impossible : {error}");
            context.logger.warn("support", &detail);
            ("error", detail)
        }
    }
}

fn spawn_update(config_path: &Path) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("executable introuvable : {error}"))?;
    let mut command = std::process::Command::new(executable);
    // Une demande d'assistance est explicite : elle ne passe pas par le mode
    // automatique, qui refuse le canal beta et reporte pendant un creneau.
    command
        .args(["update", "now", "--yes", "--path"])
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::hide_console(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("lancement de la mise a jour impossible : {error}"))
}

fn post_result(
    client: &Http,
    config: &Config,
    install: &str,
    id: &str,
    status: &str,
    detail: &str,
) {
    let payload = CommandResult {
        install,
        id,
        status,
        detail,
    };
    let Ok(body) = serde_json::to_string(&payload) else {
        return;
    };
    let _ = client.post_json(&endpoint(config, "/result"), &body, &headers());
}

/// Chemin des cles privees generees par `checkmate support keygen`.
#[must_use]
pub fn keys_dir() -> std::path::PathBuf {
    paths::support_keys_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyse_la_reponse_du_canal() {
        let reply = r#"{"commands":[{"id":"c1","action":"logs","issuedAt":1767258000,"expiresAt":1767265200,"nonce":"n","signature":"s"}]}"#;
        let (parsed, skipped) = parse_commands(reply);
        assert_eq!(skipped, 0);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "c1");
        assert_eq!(parsed[0].action, "logs");
        assert_eq!(parsed[0].issued_at, 1_767_258_000);
    }

    #[test]
    fn une_commande_invalide_ne_perd_pas_les_autres() {
        let reply = r#"{"commands":[
            {"id":"c1","action":"logs","issuedAt":1767258000,"expiresAt":1767265200,"nonce":"n","signature":"s"},
            {"id":"c2","action":"logs","issuedAt":"pas un entier","expiresAt":1767265200,"nonce":"n","signature":"s"},
            {"id":"c3","action":"restart","issuedAt":1767258000,"expiresAt":1767265200,"nonce":"n","signature":"s"}
        ]}"#;
        let (parsed, skipped) = parse_commands(reply);
        assert_eq!(skipped, 1);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "c1");
        assert_eq!(parsed[1].id, "c3");
    }

    #[test]
    fn une_reponse_sans_liste_ne_rend_rien() {
        assert_eq!(parse_commands("pas du json").0.len(), 0);
        assert_eq!(parse_commands(r#"{"autre":[]}"#).0.len(), 0);
    }

    #[test]
    fn le_resultat_respecte_le_contrat() {
        let payload = CommandResult {
            install: "i",
            id: "c1",
            status: "ok",
            detail: "fait",
        };
        let text = serde_json::to_string(&payload).expect("json");
        assert_eq!(
            text,
            r#"{"install":"i","id":"c1","status":"ok","detail":"fait"}"#
        );
    }
}
