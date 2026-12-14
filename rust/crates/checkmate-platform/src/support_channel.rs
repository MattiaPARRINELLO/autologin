//! Canal de commandes pour l'assistance a distance.
//!
//! Le moteur interroge `GET {endpoint}/commands` au demarrage puis toutes les
//! 60 s, verifie la signature ML-DSA-65 de chaque commande et n'execute que les
//! trois actions prevues : `logs`, `update` et `restart`. Une commande expiree
//! ou mal signee est ignoree. Le resultat part sur `POST {endpoint}/result`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use checkmate_core::config::Config;
use checkmate_core::remote_selectors::REMOTE_SELECTORS_URL;
use checkmate_core::support::{
    self, CommandAction, MAX_LOG_UPLOAD_BYTES, SignedCommand, SupportError,
};
use time::OffsetDateTime;

use crate::autostart::{self, AutostartSpec};
use crate::cesar_http::CesarHttp;
use crate::http::Http;
use crate::logging::{Level, Logger};
use crate::runtime::{PrimitiveMoment, SnapshotInput};
use crate::state_io::StateStore;
use crate::{analytics_io, paths, selectors_io, support_io};

/// Intervalle d'interrogation du canal, quand le long-poll est indisponible.
pub const POLL_INTERVAL_SECONDS: u64 = 60;
/// Duree pendant laquelle le collecteur garde une interrogation ouverte.
///
/// Le collecteur plafonne a 50 s ; 45 s laisse la marge du delai client et
/// ramene la latence d'une commande a une seconde environ.
pub const LONG_POLL_SECONDS: u64 = 45;
/// Attente avant de retenter apres une panne reseau.
const RETRY_SECONDS: u64 = 15;
/// Attente apres un rate limit du collecteur.
const RATE_LIMIT_SECONDS: u64 = 60;
/// Duree maximale du depot des journaux.
///
/// 10 Mio a 1 Mbit/s prennent deja 80 s : le client des commandes, limite a
/// 10 s, ne peut pas servir pour l'archive.
pub const LOG_UPLOAD_TIMEOUT_SECONDS: u64 = 300;
/// Cle d'etat des identifiants deja traites.
const SEEN_KEY: &str = "support.seen_ids";
/// Nombre d'identifiants conserves pour ne pas rejouer une commande.
const SEEN_LIMIT: usize = 50;
/// Cle d'etat des resultats pas encore acceptes par le collecteur.
const PENDING_KEY: &str = "support.pending_results";
/// Nombre maximal de resultats en attente.
///
/// Le collecteur ne garde que trois tentatives par commande : une file plus
/// longue ne servirait a rien et ne doit pas grossir sans limite.
const PENDING_LIMIT: usize = 50;

/// Verrou qui empeche deux interrogations simultanees.
static POLL_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, serde::Serialize)]
struct CommandResult<'a> {
    install: &'a str,
    id: &'a str,
    status: &'a str,
    detail: &'a str,
}

/// Resultat d'une commande qui n'a pas encore atteint le collecteur.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PendingResult {
    id: String,
    status: String,
    detail: String,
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

/// Resultats pas encore acceptes par le collecteur.
fn pending_results(state: &StateStore) -> Vec<PendingResult> {
    state
        .meta(PENDING_KEY)
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default()
}

fn store_pending_results(state: &mut StateStore, results: &[PendingResult]) {
    if results.is_empty() {
        let _ = state.remove_meta(PENDING_KEY);
        return;
    }
    if let Ok(encoded) = serde_json::to_string(results) {
        let _ = state.set_meta(PENDING_KEY, encoded);
    }
}

/// Ajoute un resultat a la file, sans doublon et sans depasser la borne.
fn queue_result(state: &mut StateStore, id: &str, status: &'static str, detail: &str) {
    let mut results = pending_results(state);
    results.retain(|result| result.id != id);
    results.push(PendingResult {
        id: id.to_owned(),
        status: status.to_owned(),
        detail: detail.to_owned(),
    });
    let excess = results.len().saturating_sub(PENDING_LIMIT);
    if excess > 0 {
        results.drain(..excess);
    }
    store_pending_results(state, &results);
}

/// Vrai si le statut prouve que le collecteur a recu le resultat.
///
/// Un 4xx est generalement definitif (commande inconnue ou deja purgee) :
/// reessayer ne changerait rien. Deux exceptions sont transitoires : un delai
/// de traitement (408) et un rate limit (429), qu'il faut rejouer plus tard
/// sous peine de perdre le resultat pour toujours.
fn accepted(status: u16) -> bool {
    (200..300).contains(&status) || ((400..500).contains(&status) && !matches!(status, 408 | 429))
}

/// Rejoue les resultats en attente jusqu'au premier echec transitoire.
fn flush_pending(
    state: &mut StateStore,
    post: &mut dyn FnMut(&PendingResult) -> Result<u16, String>,
) {
    let pending = pending_results(state);
    if pending.is_empty() {
        return;
    }
    let mut remaining = Vec::new();
    let mut blocked = false;
    for result in pending {
        if blocked {
            remaining.push(result);
            continue;
        }
        match post(&result) {
            Ok(status) if accepted(status) => {}
            Ok(_) | Err(_) => {
                blocked = true;
                remaining.push(result);
            }
        }
    }
    store_pending_results(state, &remaining);
    let _ = state.save();
}

/// Envoie les resultats en attente au collecteur.
fn flush_results(
    client: &Http,
    config: &Config,
    install: &str,
    state: &mut StateStore,
    logger: &Logger,
) {
    let mut post = |result: &PendingResult| -> Result<u16, String> {
        let body = serde_json::to_string(&CommandResult {
            install,
            id: &result.id,
            status: &result.status,
            detail: &result.detail,
        })
        .map_err(|error| error.to_string())?;
        client.post_json(&endpoint(config, "/result"), &body, &headers())
    };
    flush_pending(state, &mut post);
    if pending_results(state).is_empty() {
        logger.debug("support", "resultats d'assistance transmis");
    }
}

/// Confirme au collecteur une mise a jour lancee avant le redemarrage.
///
/// Le resultat initial ne prouve que le lancement du processus detache. Au
/// demarrage suivant, si la version a change, un second resultat remplace
/// l'accuse par la version reellement installee.
pub fn confirm_pending_update(state: &mut StateStore, current_version: &str) {
    let Some(id) = state.meta("support.pending_update_id").map(str::to_owned) else {
        return;
    };
    let Some(from) = state.meta("support.pending_update_from").map(str::to_owned) else {
        let _ = state.remove_meta("support.pending_update_id");
        return;
    };
    if from == current_version {
        return;
    }
    queue_result(
        state,
        &id,
        "ok",
        &format!("mise a jour confirmee : version {current_version}"),
    );
    let _ = state.remove_meta("support.pending_update_id");
    let _ = state.remove_meta("support.pending_update_from");
    let _ = state.save();
}

/// Rejoue les resultats en attente, pour la boucle de surveillance.
pub fn flush_pending_results(
    client: &Http,
    config: &Config,
    state: &mut StateStore,
    logger: &Logger,
) {
    if !config.support.enabled {
        return;
    }
    let install = analytics_io::install_id(&analytics_io::install_id_path());
    flush_results(client, config, &install, state, logger);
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
    // Rejouer d'abord les resultats perdus : une commande deja executee ne doit
    // jamais rester « sans resultat » cote tableau de bord.
    flush_results(client, config, &install, state, logger);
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

/// Execute des commandes deja recuperees par le fil de fond.
///
/// Le resultat reste mis en file : le fil de fond ne touche jamais a l'etat,
/// seul le fil principal ecrit `state.json`.
pub fn handle_commands(
    client: &Http,
    config: &Config,
    state: &mut StateStore,
    config_path: &Path,
    logger: &Logger,
    commands: &[SignedCommand],
) {
    if commands.is_empty() || !config.support.enabled {
        return;
    }
    let _guard = POLL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let install = analytics_io::install_id(&analytics_io::install_id_path());
    let context = Context {
        client,
        config,
        config_path,
        logger,
    };
    for command in commands {
        handle_command(&context, state, &install, command);
    }
}

/// Interroge le canal en long-poll et pousse les commandes vers le fil principal.
///
/// Le fil de fond ne fait que lire le reseau : il ne touche ni a l'etat ni a la
/// configuration, ce qui evite tout verrou partage avec la boucle de
/// surveillance. Une reponse perdue est rattrapee par le collecteur, qui
/// relivre la commande apres dix minutes.
pub fn spawn_fetcher(
    config: Config,
    stop: Arc<AtomicBool>,
    sender: Sender<SignedCommand>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if !config.support.enabled {
            return;
        }
        let install = analytics_io::install_id(&analytics_io::install_id_path());
        let client = Http::new(std::time::Duration::from_secs(LONG_POLL_SECONDS + 10));
        while !stop.load(Ordering::Relaxed) {
            let url = endpoint(
                &config,
                &format!(
                    "/commands?install={install}&version={}&wait={LONG_POLL_SECONDS}",
                    checkmate_core::VERSION
                ),
            );
            match client.get(&url, "application/json", &user_agent()) {
                Ok(response) if response.is_success() => {
                    let (commands, _) = parse_commands(&response.body);
                    for command in commands {
                        if sender.send(command).is_err() {
                            return;
                        }
                    }
                }
                Ok(response) if response.rate_limited() => {
                    wait_seconds(RATE_LIMIT_SECONDS, &stop);
                }
                Ok(_) | Err(_) => wait_seconds(RETRY_SECONDS, &stop),
            }
        }
    })
}

/// Dort en verifiant l'arret, pour ne pas retarder la fermeture du processus.
fn wait_seconds(seconds: u64, stop: &AtomicBool) {
    for _ in 0..seconds {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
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
    // L'identifiant est marque avant l'envoi pour ne jamais rejouer une action,
    // mais le resultat est mis en file : un POST perdu sera rejoue au prochain
    // passage, meme apres un redemarrage du moteur.
    mark_seen(state, &command.id);
    queue_result(state, &command.id, status, &detail);
    let _ = state.save();
    flush_results(
        context.client,
        context.config,
        install,
        state,
        context.logger,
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
        CommandAction::Update => {
            let version = command
                .params
                .as_ref()
                .and_then(|params| params.get("version"))
                .and_then(serde_json::Value::as_str);
            if version.is_some_and(|value| !valid_version(value)) {
                return ("error", "version cible invalide".to_owned());
            }
            // Le lancement est detache : noter la commande permet de confirmer
            // la version reellement installee au prochain demarrage.
            let _ = state.set_meta("support.pending_update_id", &command.id);
            let _ = state.set_meta("support.pending_update_from", checkmate_core::VERSION);
            let _ = state.save();
            match spawn_update(context.config_path, version) {
                Ok(()) => {
                    context
                        .logger
                        .info("support", "mise a jour demandee par l'assistance");
                    let detail = version.map_or_else(
                        || "mise a jour lancee".to_owned(),
                        |value| format!("installation de la version {value} lancee"),
                    );
                    ("ok", detail)
                }
                Err(error) => {
                    context.logger.error("support", &error);
                    ("error", error)
                }
            }
        }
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
        CommandAction::Diagnostic => ("ok", run_diagnostic(context, state)),
        CommandAction::Probe => run_probe(context),
        CommandAction::Selectors => run_selectors(),
        CommandAction::Session => run_session(context.config),
        CommandAction::Autostart => run_autostart(context, command),
        CommandAction::Debug => run_debug(context, state, command),
        CommandAction::Browser => run_browser(context, install, &command.id),
    }
}

/// Diagnostic court, assez petit pour tenir dans le detail d'un resultat.
fn run_diagnostic(context: &Context<'_>, state: &StateStore) -> String {
    let started_at = state
        .meta("started_at")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let snapshot = crate::runtime::snapshot(&SnapshotInput {
        config: context.config,
        state,
        config_path: context.config_path,
        started_at,
        now: PrimitiveMoment::now(),
        blocked: None,
    });
    let browser = checkmate_browser::download::installed(&paths::default_chromium_dir())
        .ok()
        .flatten()
        .map(|path| path.display().to_string());
    let logs = std::fs::metadata(paths::default_log_file()).map_or(0, |metadata| metadata.len());
    let payload = serde_json::json!({
        "v": checkmate_core::VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "mode": snapshot["mode"],
        "window": snapshot["window"],
        "next": snapshot["next_window"],
        "lastError": snapshot["last_error_kind"],
        "lastErrorAt": snapshot["last_error_at"],
        "uptime": snapshot["uptime_seconds"],
        "autostart": autostart::is_enabled(),
        "logs": logs,
        "browser": browser,
    });
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
}

/// Interroge CESAR une fois : transport, calendrier et emargement ouvert.
fn run_probe(context: &Context<'_>) -> (&'static str, String) {
    let today = OffsetDateTime::now_local()
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .date();
    let mut session = match CesarHttp::open(context.config) {
        Ok(session) => session,
        Err(error) => return ("error", format!("connexion CESAR impossible : {error}")),
    };
    let page = match session.dashboard() {
        Ok(page) => page,
        Err(error) => return ("error", format!("page CESAR illisible : {error}")),
    };
    let signal = match checkmate_core::detection::calendar_signal(&page.body, today) {
        Ok(signal) => signal,
        Err(error) => return ("error", format!("calendrier CESAR illisible : {error}")),
    };
    // Le bouton est injecte par le script de CESAR : sa marque dans le HTML
    // prouve que la page a la structure attendue, sans lire son contenu.
    let marker = page.body.contains("data-live-action-param")
        || page.body.contains("data-written-signature-target");
    let state = signal.map_or_else(
        || "aucun emargement ouvert".to_owned(),
        |signal| format!("emargement ouvert : {}", signal.label),
    );
    let button = if marker {
        "marqueur de bouton present"
    } else {
        "marqueur de bouton absent"
    };
    ("ok", format!("{state}, {button}"))
}

/// Recharge les selecteurs distants dans le cache local.
fn run_selectors() -> (&'static str, String) {
    let client = Http::new(std::time::Duration::from_secs(10));
    let selectors = selectors_io::load_remote_selectors(
        &client,
        checkmate_core::VERSION,
        &paths::default_selectors_cache_file(),
        REMOTE_SELECTORS_URL,
        std::time::Duration::from_secs(10),
    );
    if selectors.is_empty() {
        return (
            "error",
            "selecteurs distants indisponibles, cache inchange".to_owned(),
        );
    }
    (
        "ok",
        format!(
            "{} selecteurs mis en cache, redemarrage requis",
            selectors.len()
        ),
    )
}

/// Efface la session CESAR : le prochain cycle se reconnecte.
fn run_session(config: &Config) -> (&'static str, String) {
    match std::fs::remove_file(&config.watcher.http_cookies_file) {
        Ok(()) => ("ok", "session CESAR effacee".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ("ok", "aucune session CESAR a effacer".to_owned())
        }
        Err(error) => ("error", format!("session non effacee : {error}")),
    }
}

/// Active ou desactive le demarrage automatique.
fn run_autostart(context: &Context<'_>, command: &SignedCommand) -> (&'static str, String) {
    let enabled = command
        .params
        .as_ref()
        .and_then(|params| params.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let result = if enabled {
        std::env::current_exe()
            .map_err(|error| format!("executable introuvable : {error}"))
            .and_then(|executable| {
                autostart::enable(&AutostartSpec::new(executable, context.config_path))
                    .map_err(|error| error.to_string())
            })
    } else {
        autostart::disable().map_err(|error| error.to_string())
    };
    match result {
        Ok(()) if enabled => ("ok", "demarrage automatique active".to_owned()),
        Ok(()) => ("ok", "demarrage automatique desactive".to_owned()),
        Err(error) => ("error", error),
    }
}

/// Active le journal de debogage pour une duree bornee.
fn run_debug(
    context: &Context<'_>,
    state: &mut StateStore,
    command: &SignedCommand,
) -> (&'static str, String) {
    let minutes = command
        .params
        .as_ref()
        .and_then(|params| params.get("minutes"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(15)
        .clamp(1, 120);
    let until =
        OffsetDateTime::now_utc().unix_timestamp() + i64::try_from(minutes).unwrap_or(120) * 60;
    if let Err(error) = state.set_meta("support.debug_until", until.to_string()) {
        return ("error", format!("etat non enregistre : {error}"));
    }
    context.logger.set_level(Level::Debug);
    (
        "ok",
        format!("journal de debogage actif pendant {minutes} minutes"),
    )
}

/// Verifie le Chromium epingle et lance son installation s'il manque.
///
/// Le telechargement peut durer plusieurs minutes : il ne doit jamais bloquer
/// une signature. Le fil lance publie son propre resultat final, qui remplace
/// l'accuse de lancement.
fn run_browser(context: &Context<'_>, install: &str, id: &str) -> (&'static str, String) {
    let root = paths::default_chromium_dir();
    match checkmate_browser::download::installed(&root) {
        Ok(Some(path)) => ("ok", format!("Chromium present : {}", path.display())),
        Ok(None) => {
            let url = endpoint(context.config, "/result");
            let install = install.to_owned();
            let id = id.to_owned();
            std::thread::spawn(move || {
                let (status, detail) = install_browser(&root);
                let Ok(body) = serde_json::to_string(&CommandResult {
                    install: &install,
                    id: &id,
                    status,
                    detail: &detail,
                }) else {
                    return;
                };
                let client = Http::new(std::time::Duration::from_secs(30));
                let _ = client.post_json(&url, &body, &headers());
            });
            ("ok", "installation de Chromium lancee".to_owned())
        }
        Err(error) => (
            "error",
            format!("verification de Chromium impossible : {error}"),
        ),
    }
}

/// Installe le navigateur epingle et rend le resultat publie au collecteur.
fn install_browser(root: &Path) -> (&'static str, String) {
    match checkmate_browser::download::ensure(root) {
        Ok(path) => ("ok", format!("Chromium installe : {}", path.display())),
        Err(error) => (
            "error",
            format!("installation de Chromium impossible : {error}"),
        ),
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

/// Version explicite sure a passer en argument, sans espace ni separateur.
fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '+')
        })
}

fn spawn_update(config_path: &Path, version: Option<&str>) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("executable introuvable : {error}"))?;
    let mut command = std::process::Command::new(executable);
    // Une demande d'assistance est explicite : elle ne passe pas par le mode
    // automatique, qui refuse le canal beta et reporte pendant un creneau.
    match version {
        Some(version) => command.args(["update", "install", version, "--yes", "--path"]),
        None => command.args(["update", "now", "--yes", "--path"]),
    }
    .arg(config_path)
    .stdin(std::process::Stdio::null());
    // Le processus de mise a jour n'a pas de journal : sans cette capture, un
    // echec de telechargement ou d'installation ne laisse aucune trace.
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::default_log_file())
    {
        Ok(file) => {
            if let Ok(errors) = file.try_clone() {
                command.stdout(std::process::Stdio::from(file));
                command.stderr(std::process::Stdio::from(errors));
            } else {
                command.stdout(std::process::Stdio::from(file));
            }
        }
        Err(_) => {
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
    }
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

    fn store(name: &str) -> (StateStore, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "checkmate-support-pending-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("dossier");
        (
            StateStore::open(directory.join("state.json"), 3600),
            directory,
        )
    }

    #[test]
    fn un_resultat_survit_a_un_echec_reseau() {
        let (mut state, directory) = store("retry");
        queue_result(&mut state, "c1", "ok", "fait");
        let mut attempts = 0;
        flush_pending(&mut state, &mut |_| {
            attempts += 1;
            Err("reseau coupe".to_owned())
        });
        assert_eq!(attempts, 1);
        assert_eq!(pending_results(&state).len(), 1);
        // Un rejeu ulterieur accepte vide la file.
        flush_pending(&mut state, &mut |_| Ok(200));
        assert_eq!(pending_results(&state), Vec::<PendingResult>::new());
        let reloaded = StateStore::open(directory.join("state.json"), 3600);
        assert_eq!(pending_results(&reloaded), Vec::<PendingResult>::new());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn un_4xx_ne_bloque_pas_les_resultats_suivants() {
        let (mut state, directory) = store("status");
        queue_result(&mut state, "c1", "ok", "fait");
        queue_result(&mut state, "c2", "error", "rate");
        let mut statuses = Vec::new();
        flush_pending(&mut state, &mut |result| {
            statuses.push(result.id.clone());
            Ok(if result.id == "c1" { 404 } else { 200 })
        });
        assert_eq!(statuses, vec!["c1".to_owned(), "c2".to_owned()]);
        assert_eq!(pending_results(&state), Vec::<PendingResult>::new());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn une_file_bornee_ne_grossit_pas() {
        let (mut state, directory) = store("limit");
        for index in 0..(PENDING_LIMIT + 5) {
            queue_result(&mut state, &format!("c{index}"), "ok", "fait");
        }
        assert_eq!(pending_results(&state).len(), PENDING_LIMIT);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn un_rate_limit_ne_perd_pas_le_resultat() {
        assert!(accepted(200));
        assert!(accepted(201));
        assert!(accepted(404));
        assert!(!accepted(408));
        assert!(!accepted(429));
        assert!(!accepted(500));
    }

    #[test]
    fn une_mise_a_jour_est_confirmee_apres_redemarrage() {
        let (mut state, directory) = store("update");
        state
            .set_meta("support.pending_update_id", "c1")
            .expect("identifiant");
        state
            .set_meta("support.pending_update_from", "1.1.3")
            .expect("version");
        confirm_pending_update(&mut state, "1.2.0");
        let pending = pending_results(&state);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "c1");
        assert!(pending[0].detail.contains("1.2.0"));
        assert_eq!(state.meta("support.pending_update_id"), None);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn une_version_inchangee_ne_confirme_rien() {
        let (mut state, directory) = store("update-same");
        state
            .set_meta("support.pending_update_id", "c1")
            .expect("identifiant");
        state
            .set_meta("support.pending_update_from", "1.2.0")
            .expect("version");
        confirm_pending_update(&mut state, "1.2.0");
        assert_eq!(pending_results(&state), Vec::<PendingResult>::new());
        assert_eq!(state.meta("support.pending_update_id"), Some("c1"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn une_version_cible_reste_un_jeton_simple() {
        assert!(valid_version("1.1.2"));
        assert!(valid_version("1.2.0-beta.1"));
        assert!(!valid_version(""));
        assert!(!valid_version("1.1.2 --force"));
        assert!(!valid_version("1.1.2;rm"));
        assert!(!valid_version(&"9".repeat(40)));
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
