//! Boucle de surveillance Rust.
//!
//! Orchestration de la detection HTTP, du planning et de l'etat. La signature
//! se fait par CDP Rust (navigateur de signature). Les decisions sont prises par
//! `checkmate_core::engine` pour rester testables sans horloge ni reseau.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use checkmate_browser::SignError;
use checkmate_browser::sign::{self as browser_sign, SignOptions};
use checkmate_core::config::Config;
use checkmate_core::engine::{self, AnswerDecision, SignalOptions, SignalPlan};
use checkmate_core::policy;
use checkmate_core::release_notes::PENDING_NOTE_KEY;
use checkmate_core::updates::Release;
use checkmate_core::vacation;
use time::PrimitiveDateTime;
use time::macros::format_description;

use crate::analytics_io;
use crate::broadcast_io;
use crate::cesar_http::CesarHttp;
use crate::config_io;
use crate::instance::{self, Acquisition};
use crate::logging::Logger;
use crate::migration;
use crate::notify::{self, Notice, NoticeUrgency};
use crate::release_notes_io;
use crate::releases_io;
use crate::runtime::{self, Blocked, PrimitiveMoment, SnapshotInput};
use crate::selectors_io;
use crate::state_io::{StateStore, now};
use crate::support_channel;
use crate::{http::Http, paths};

/// Options de la commande `checkmate run`.
#[derive(Debug, Clone)]
pub struct Options {
    pub config_path: PathBuf,
    pub once: bool,
    pub dry_run: bool,
    pub auto_override: Option<bool>,
}

const SIGNATURE_TIMEOUT: Duration = Duration::from_mins(15);
/// Intervalle de lecture des messages diffuses par le tableau de bord.
const BROADCAST_INTERVAL: Duration = Duration::from_secs(60);
/// Intervalle d'interrogation du canal d'assistance.
const SUPPORT_INTERVAL: Duration = Duration::from_secs(support_channel::POLL_INTERVAL_SECONDS);
/// Cadence de vidage de la file d'assistance.
///
/// Borne la latence d'une commande deja recue par le long-poll sans reveiller
/// la boucle pour rien quand le canal est inactif.
const SUPPORT_DRAIN_INTERVAL: Duration = Duration::from_secs(5);
/// Une seule notification d'erreur de surveillance par quart d'heure.
const ERROR_NOTICE_COOLDOWN_SECONDS: f64 = 900.0;
/// Une notification de mot de passe expire ne revient pas avant six heures.
const PASSWORD_NOTICE_COOLDOWN_SECONDS: f64 = 21_600.0;

/// Taches de fond : messages diffuses, assistance et mise a jour automatique.
struct BackgroundTasks {
    client: Http,
    notify_enabled: bool,
    config_path: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    next_broadcast: Instant,
    next_support: Instant,
    next_update: Instant,
    /// Commandes poussees par le long-poll d'assistance.
    support: Option<Receiver<checkmate_core::support::SignedCommand>>,
}

impl BackgroundTasks {
    fn new(
        notify_enabled: bool,
        config_path: std::path::PathBuf,
        stop: Arc<AtomicBool>,
        support: Option<Receiver<checkmate_core::support::SignedCommand>>,
    ) -> Self {
        Self {
            client: Http::default_client(),
            notify_enabled,
            config_path,
            stop,
            next_broadcast: Instant::now(),
            next_support: Instant::now(),
            next_update: Instant::now(),
            support,
        }
    }

    fn maybe_run(&mut self, config: &Config, state: &mut StateStore, logger: &Logger) {
        self.maybe_broadcast(config, state, logger);
        self.maybe_support(config, state, logger);
        self.maybe_update(config, state, logger);
        self.observe_stop(state, logger);
        expire_support_debug(state, logger);
    }

    /// Applique un arret demande pendant une pause ou une attente.
    ///
    /// Sans cette lecture, un `restart` d'assistance reste sans effet jusqu'a
    /// la prochaine fenetre de cours.
    fn observe_stop(&mut self, state: &mut StateStore, logger: &Logger) {
        if state.meta("stop_requested") != Some("1") {
            return;
        }
        logger.info("watcher", "arret demande par l'interface ou l'assistance");
        let _ = state.remove_meta("stop_requested");
        self.stop.store(true, Ordering::Release);
    }

    /// Traite les commandes d'assistance sans retarder les autres taches.
    ///
    /// Le long-poll tourne dans un fil dedie : ici on ne fait que vider la file
    /// et executer les commandes, puis rejouer les resultats en attente.
    fn maybe_support(&mut self, config: &Config, state: &mut StateStore, logger: &Logger) {
        if let Some(receiver) = &self.support {
            let mut commands = Vec::new();
            while let Ok(command) = receiver.try_recv() {
                commands.push(command);
            }
            support_channel::handle_commands(
                &self.client,
                config,
                state,
                &self.config_path,
                logger,
                &commands,
            );
        }
        if Instant::now() < self.next_support {
            return;
        }
        self.next_support = Instant::now() + SUPPORT_INTERVAL;
        if self.support.is_none() {
            // Repli sans fil de fond : sondage classique.
            support_channel::poll(&self.client, config, state, &self.config_path, logger);
        } else {
            support_channel::flush_pending_results(&self.client, config, state, logger);
        }
    }

    fn maybe_broadcast(&mut self, config: &Config, state: &mut StateStore, logger: &Logger) {
        if Instant::now() < self.next_broadcast {
            return;
        }
        self.next_broadcast = Instant::now() + BROADCAST_INTERVAL;
        // Recharger avant d'ecrire : pendant une pause, une autre instance peut
        // avoir pose `stop_requested` que la sauvegarde ecraserait.
        let _ = state.reload();
        let messages =
            broadcast_io::check_broadcast(&self.client, config, state, self.notify_enabled);
        for message in messages {
            logger.info(
                "diffusion",
                &format!("message {} : {}", message.id, message.title),
            );
            notify(config, &message.title, &message.text, NoticeUrgency::Normal);
        }
    }

    /// Installe une version disponible, hors creneau et hors signature.
    fn maybe_update(&mut self, config: &Config, state: &mut StateStore, logger: &Logger) {
        if !auto_update_allowed(config) {
            self.next_update = Instant::now() + UPDATE_INTERVAL;
            return;
        }
        if Instant::now() < self.next_update {
            return;
        }
        if state.meta("signing_started_at").is_some() {
            self.next_update = Instant::now() + Duration::from_mins(30);
            return;
        }
        if config.schedule.active_window(local_now()).is_some() {
            // Ne jamais redemarrer pendant un creneau de cours.
            self.next_update = Instant::now() + Duration::from_hours(1);
            return;
        }
        let Ok(releases) =
            releases_io::releases(&self.client, &paths::default_releases_cache_file())
        else {
            self.next_update = Instant::now() + Duration::from_hours(1);
            return;
        };
        let policy = policy::update_policy_for(
            checkmate_core::VERSION,
            &config.updates.channel,
            &releases,
            crate::target(),
        );
        let Some(target) = policy.install_target() else {
            self.next_update = Instant::now() + UPDATE_INTERVAL;
            return;
        };
        if target.prerelease {
            // Une beta reste une installation manuelle, meme sur le canal beta.
            self.next_update = Instant::now() + UPDATE_INTERVAL;
            return;
        }
        logger.info(
            "mise a jour",
            &format!("installation automatique de {}", target.version_text()),
        );
        // Reessayer plus tard si l'installation echoue ou est reportee.
        self.next_update = Instant::now() + Duration::from_hours(6);
        spawn_update(&self.config_path);
    }

    /// Attend en verifiant les messages et les mises a jour.
    fn sleep_polling(
        &mut self,
        seconds: f64,
        stop: &AtomicBool,
        config: &Config,
        state: &mut StateStore,
        logger: &Logger,
    ) {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        while !stop.load(Ordering::Relaxed) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            self.maybe_run(config, state, logger);
            let next_wake = self
                .next_broadcast
                .min(self.next_support)
                .min(self.next_update)
                .saturating_duration_since(Instant::now());
            let wake = if self.support.is_some() {
                SUPPORT_DRAIN_INTERVAL
            } else {
                Duration::from_secs(30)
            };
            let chunk = remaining.min(next_wake).min(wake);
            if !chunk.is_zero() {
                sleep_seconds(chunk.as_secs_f64(), stop);
            }
        }
    }
}

/// Intervalle de verification des mises a jour.
const UPDATE_INTERVAL: Duration = Duration::from_hours(24);

/// Coupe le debogage temporaire demande par l'assistance a son echeance.
fn expire_support_debug(state: &mut StateStore, logger: &Logger) {
    let Some(until) = state
        .meta("support.debug_until")
        .and_then(|value| value.parse::<f64>().ok())
    else {
        return;
    };
    if now() < until {
        return;
    }
    logger.reset_level();
    let _ = state.remove_meta("support.debug_until");
    logger.info("support", "journal de debogage temporaire termine");
}

/// Les betas sont des versions de test : jamais installees automatiquement.
/// Le canal ne bloque plus la mise a jour : un utilisateur du canal beta
/// recoit les versions stables, seule une cible beta est ecartee.
fn auto_update_allowed(config: &Config) -> bool {
    config.updates.enabled && config.updates.automatic
}

/// Lance l'installation silencieuse dans un processus separe.
fn spawn_update(config_path: &std::path::Path) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(executable);
    command
        .args(["update", "now", "--yes", "--automatic", "--path"])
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
    let _ = command.spawn();
}

/// Point d'entree de la boucle. Rend le code de sortie du processus.
#[allow(clippy::too_many_lines)]
pub fn run(options: &Options, logger: &Logger) -> i32 {
    let config = match config_io::load_with(&options.config_path, !options.dry_run) {
        Ok(config) => config,
        Err(error) => {
            logger.error("watcher", &error.0);
            return 2;
        }
    };
    let config = selectors_io::with_remote_selectors(config);
    // L'instance est acquise avant toute ecriture, y compris pour un cycle
    // unique : deux processus ne doivent jamais enregistrer d'etat en parallele.
    let _instance = match instance::acquire_watcher() {
        Acquisition::Existing => {
            logger.info("watcher", "une instance surveille déjà, tableau de bord");
            let _ = instance::request_focus();
            return 0;
        }
        Acquisition::Unavailable => {
            logger.error("watcher", "verrou d'instance indisponible");
            return 2;
        }
        Acquisition::Primary(guard) => guard,
    };
    match migration::migrate(&options.config_path, &config.watcher.state_file) {
        Ok(report) if report.migrated => {
            logger.info("watcher", "fichiers 0.7.x sauvegardes puis marques migres");
        }
        Ok(_) => {}
        Err(error) => {
            // Sans sauvegarde complete, continuer ecraserait le point de reprise.
            logger.error("watcher", &error);
            return 2;
        }
    }
    let auto = options.auto_override.unwrap_or(config.watcher.auto_sign);
    let mut state = StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
    if state
        .meta("support.debug_until")
        .and_then(|value| value.parse::<f64>().ok())
        .is_some_and(|until| now() < until)
    {
        logger.set_level(crate::logging::Level::Debug);
    }
    if !options.dry_run {
        analytics_io::record_startup(&config, &mut state);
        // Une mise a jour d'assistance n'est confirmee qu'apres le redemarrage.
        support_channel::confirm_pending_update(&mut state, checkmate_core::VERSION);
    }
    // Un demarrage effectif annule l'arret explicite precedent.
    crate::clear_user_stop();
    // Un marqueur de signature laisse par un processus tue ne doit pas
    // bloquer les mises a jour indefiniment.
    let _ = state.remove_meta("signing_started_at");
    let (stop, sigint) = install_stop_flag();
    // Le long-poll d'assistance tourne a part : la boucle de surveillance ne
    // doit jamais attendre une commande pour signer.
    let support = if options.dry_run {
        None
    } else {
        let (sender, receiver) = std::sync::mpsc::channel();
        support_channel::spawn_fetcher(config.clone(), stop.clone(), sender);
        Some(receiver)
    };
    let mut background = BackgroundTasks::new(
        config.notifications.enabled && !options.dry_run,
        options.config_path.clone(),
        stop.clone(),
        support,
    );
    if !options.dry_run {
        let _ = state.update(|latest| {
            if let Some(note) =
                release_notes_io::prepare_celebration(latest, checkmate_core::VERSION)
                && let Ok(text) = serde_json::to_string(&note)
            {
                latest.set_meta(PENDING_NOTE_KEY, text);
            }
        });
    }
    if state.meta("stop_requested") == Some("1") {
        // Marqueur laisse par une instance precedente : le nouveau processus
        // demarre parce qu'on veut qu'il tourne.
        let _ = state.remove_meta("stop_requested");
        logger.info("watcher", "marqueur d'arret perime ignore");
    }
    let _ = state.increment("stats.starts", 1);
    logger.info(
        "watcher",
        &format!("CheckMate {} demarre", checkmate_core::VERSION),
    );

    let snapshot = Arc::new(Mutex::new(serde_json::Value::Null));
    #[allow(clippy::cast_possible_truncation)]
    let started_at = now() as i64;
    let _ = state.set_meta("started_at", started_at.to_string());
    // Publie avant de lancer l'icone : sinon elle interroge `/api/status` pendant
    // la recuperation des releases et recoit `null`.
    if !options.once {
        publish(
            &snapshot,
            &config,
            &state,
            &options.config_path,
            started_at,
            None,
        );
    }
    let mut tray = if options.once {
        None
    } else {
        spawn_tray(logger, &options.config_path)
    };

    if let Some(required) = required_release(&config) {
        logger.error(
            "watcher",
            &format!("mise a jour obligatoire : {}", required.tag),
        );
        if options.once {
            return 3;
        }
        let _ = state.set_meta("required_blocked_tag", required.tag.clone());
        let _ = state.set_meta(
            "required_blocked_reason",
            required
                .required_reason
                .clone()
                .unwrap_or_else(|| "securite".to_owned()),
        );
        let _ = state.set_meta("required_blocked_url", required.url.clone());
        let blocked = Blocked {
            tag: required.tag.clone(),
            reason: required
                .required_reason
                .clone()
                .unwrap_or_else(|| "securite".to_owned()),
            url: required.url.clone(),
            migration: None,
        };
        publish(
            &snapshot,
            &config,
            &state,
            &options.config_path,
            started_at,
            Some(&blocked),
        );
        notify(
            &config,
            "Mise a jour obligatoire",
            &format!(
                "CheckMate {} ou plus est requis : {}\n{}",
                required.version_text(),
                required.required_reason.as_deref().unwrap_or("securite"),
                required.url
            ),
            NoticeUrgency::Critical,
        );
        while !stop.load(Ordering::Relaxed) {
            publish(
                &snapshot,
                &config,
                &state,
                &options.config_path,
                started_at,
                Some(&blocked),
            );
            background.sleep_polling(
                engine::BLOCKED_POLL_SECONDS,
                &stop,
                &config,
                &mut state,
                logger,
            );
        }
        return stop_exit_code(sigint.load(Ordering::Relaxed));
    }

    if let Some(pause) = pause(&config, &state) {
        logger.info(
            "watcher",
            &format!(
                "{}, reprise vers {}",
                pause.reason.label(),
                format_moment(pause.resume)
            ),
        );
        if options.once {
            return 0;
        }
        // Sans cet instantane, `/api/status` repond `null` pendant toute
        // l'attente : l'icone et le tableau de bord n'ont rien a afficher.
        publish(
            &snapshot,
            &config,
            &state,
            &options.config_path,
            started_at,
            None,
        );
        wait_for_new_window(
            &config,
            &pause,
            &stop,
            tray.as_mut(),
            logger,
            &mut state,
            &mut background,
        );
        if stop.load(Ordering::Relaxed) {
            return stop_exit_code(sigint.load(Ordering::Relaxed));
        }
    }

    let mut session: Option<CesarHttp> = None;
    let mut consecutive_errors: u32 = 0;
    let mut cooldowns: BTreeMap<String, f64> = BTreeMap::new();
    let mut heartbeat_at = Instant::now() + Duration::from_secs_f64(engine::HEARTBEAT_SECONDS);

    loop {
        if stop.load(Ordering::Relaxed) {
            logger.info("watcher", "arret demande");
            return stop_exit_code(sigint.load(Ordering::Relaxed));
        }
        // Une commande externe (`mark-signed`, `state`) ecrit un autre
        // StateStore : sans relecture, la boucle garde son instantane et ne
        // voit jamais le creneau marque.
        let _ = state.reload();
        background.maybe_run(&config, &mut state, logger);
        if state.meta("stop_requested") == Some("1") {
            logger.info("watcher", "arrêt demandé par l'interface");
            // Sans effacement, un service relancé automatiquement s'arreterait
            // aussitot, en boucle.
            let _ = state.remove_meta("stop_requested");
            stop.store(true, Ordering::Release);
        }
        if let Some(guard) = tray.as_mut() {
            guard.ensure_alive(logger);
        }
        publish(
            &snapshot,
            &config,
            &state,
            &options.config_path,
            started_at,
            None,
        );
        if let Some(pause) = pause(&config, &state) {
            logger.info(
                "watcher",
                &format!(
                    "{}, pause jusqu'a {}",
                    pause.reason.label(),
                    format_moment(pause.resume)
                ),
            );
            session = None;
            wait_for_new_window(
                &config,
                &pause,
                &stop,
                tray.as_mut(),
                logger,
                &mut state,
                &mut background,
            );
            continue;
        }
        if session.is_none() {
            match CesarHttp::open(&config) {
                Ok(opened) => session = Some(opened),
                Err(error) => {
                    consecutive_errors += 1;
                    fail(&mut state, logger, &config, &error.0);
                    if options.once {
                        return 1;
                    }
                    let expired = error.0.contains(checkmate_core::login::EXPIRED_PASSWORD);
                    if engine::restart_boundary(consecutive_errors) && !expired {
                        logger.warn("watcher", "redémarrage de la session après 3 erreurs");
                    }
                    let attente =
                        if error.0.contains(checkmate_core::login::REFUSED_LOGIN) || expired {
                            engine::CREDENTIALS_BACKOFF_SECONDS
                        } else {
                            engine::error_backoff(consecutive_errors, poll_seconds(&config))
                        };
                    background.sleep_polling(attente, &stop, &config, &mut state, logger);
                    continue;
                }
            }
        }
        let outcome = session.as_mut().map(|active| active.check(local_date()));
        let mut password_expired = false;
        match outcome {
            Some(Ok(signal)) => {
                consecutive_errors = 0;
                record_success(&mut state, logger, &config);
                let Some(signal) = signal else {
                    if Instant::now() >= heartbeat_at {
                        logger.info("watcher", "surveillance active, aucun emargement");
                        heartbeat_at =
                            Instant::now() + Duration::from_secs_f64(engine::HEARTBEAT_SECONDS);
                    }
                    continue;
                };
                let logic = SignalOptions {
                    dry_run: options.dry_run,
                    auto,
                    notifications_enabled: config.notifications.enabled,
                };
                let plan = engine::plan_signal(
                    state.seen(&signal.key),
                    cooldowns.get(&signal.key).copied(),
                    now(),
                    logic,
                );
                match plan {
                    SignalPlan::AlreadySeen => {
                        logger.debug("watcher", &format!("deja traite : {}", signal.key));
                    }
                    SignalPlan::Cooldown => {
                        logger.debug("watcher", "nouvelle demande en attente");
                    }
                    SignalPlan::DryRun => {
                        logger.info(
                            "watcher",
                            &format!("[dry-run] emargement : {}", signal.label),
                        );
                    }
                    SignalPlan::NoAnswer => {
                        cooldowns.insert(
                            signal.key.clone(),
                            engine::cooldown_until(now(), config.watcher.prompt_retry),
                        );
                        notify(
                            &config,
                            "Émargement en attente",
                            "Pas de réponse. Une nouvelle demande sera faite plus tard.",
                            NoticeUrgency::Normal,
                        );
                    }
                    SignalPlan::AutoSign | SignalPlan::Prompt => {
                        let _ = state.increment("stats.detections", 1);
                        let _ = state.set_meta("last_detection_at", now_iso());
                        // Le créneau est figé avant l'attente : une réponse tardive
                        // ne doit pas marquer le créneau suivant comme signé.
                        let window_key = config.schedule.window_key(local_now());
                        let decision = resolve_decision(&config, &signal.label, plan);
                        if let Some(reason) = pause_after_decision(&config, &mut state, decision) {
                            logger.info("watcher", &format!("signature annulee : {reason}"));
                            continue;
                        }
                        let cookie = session.as_ref().and_then(CesarHttp::session_cookie);
                        handle_decision(
                            &config,
                            &options.config_path,
                            &mut state,
                            &mut cooldowns,
                            &signal.key,
                            window_key.as_deref(),
                            plan,
                            decision,
                            cookie,
                            logger,
                        );
                    }
                }
            }
            Some(Err(error)) => {
                consecutive_errors += 1;
                password_expired = error.0.contains(checkmate_core::login::EXPIRED_PASSWORD);
                fail(&mut state, logger, &config, &error.0);
                // Une page inattendue garde la session : son horodatage de
                // reconnexion forcee doit survivre aux essais suivants, sinon
                // chaque nouvel essai relance un login complet. Un mot de passe
                // expire ne se repare pas en se reconnectant : la session reste
                // ouverte et aucune reconnexion n'est tentee.
                if !error.0.contains(checkmate_core::detection::CALENDAR_ABSENT)
                    && !password_expired
                {
                    session = None;
                }
                if engine::restart_boundary(consecutive_errors) && !password_expired {
                    logger.warn("watcher", "redémarrage de la session après 3 erreurs");
                }
            }
            None => {}
        }
        if options.once {
            return 0;
        }
        let attente = if consecutive_errors == 0 {
            poll_seconds(&config)
        } else if password_expired {
            engine::CREDENTIALS_BACKOFF_SECONDS
        } else {
            engine::error_backoff(consecutive_errors, poll_seconds(&config))
        };
        background.sleep_polling(attente, &stop, &config, &mut state, logger);
    }
}

fn resolve_decision(config: &Config, label: &str, plan: SignalPlan) -> AnswerDecision {
    if plan == SignalPlan::AutoSign {
        let delay = config.watcher.auto_sign_delay.max(0);
        if delay > 0 {
            std::thread::sleep(Duration::from_secs(delay.unsigned_abs()));
        }
        return AnswerDecision::Sign;
    }
    let timeout = config.watcher.confirm_timeout.max(1);
    match notify::ask(&config.notifications.app_name, label, timeout) {
        notify::PromptOutcome::Answered(notify::PromptAnswer::Present) => AnswerDecision::Sign,
        notify::PromptOutcome::Answered(notify::PromptAnswer::Absent) => AnswerDecision::Absent,
        notify::PromptOutcome::Answered(notify::PromptAnswer::ManualSigned) => {
            AnswerDecision::ManualSigned
        }
        notify::PromptOutcome::NoAnswer => {
            notify(
                config,
                "Émargement raté",
                "Aucune réponse avant la fin du délai. Rien n'a été signé.",
                NoticeUrgency::Critical,
            );
            notify::play_sound();
            AnswerDecision::NoAnswer
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_decision(
    config: &Config,
    config_path: &std::path::Path,
    state: &mut StateStore,
    cooldowns: &mut BTreeMap<String, f64>,
    key: &str,
    window_key: Option<&str>,
    plan: SignalPlan,
    decision: AnswerDecision,
    cookie: Option<String>,
    logger: &Logger,
) {
    match decision {
        AnswerDecision::Sign => {
            if plan == SignalPlan::AutoSign {
                logger.info("watcher", "signature automatique");
            }
            sign(
                config,
                config_path,
                state,
                cooldowns,
                key,
                window_key,
                cookie,
                logger,
            );
        }
        AnswerDecision::Absent => {
            if let Some(window) = window_key {
                let _ = state.mark_window(window, "absent");
            }
            let _ = state.mark(key);
            let _ = state.set_meta("last_absent_at", now_iso());
            logger.info("watcher", "créneau marqué absent, reprise au suivant");
            notify(
                config,
                "Emargement ignore",
                "Tu as indique être absent. Aucune signature envoyee.",
                NoticeUrgency::Normal,
            );
        }
        AnswerDecision::ManualSigned => {
            let stamp = now_iso();
            if let Err(error) = state.mark_manual_signed(window_key, &stamp) {
                logger.warn(
                    "watcher",
                    &format!("signature manuelle non enregistrée : {error}"),
                );
            }
            match state.mark(key) {
                Ok(()) => {
                    logger.info("watcher", "créneau marqué signé à la main");
                    notify(
                        config,
                        "Signature manuelle",
                        "Le créneau est marqué signé à la main. Aucune signature automatique n'a été envoyée.",
                        NoticeUrgency::Normal,
                    );
                }
                Err(error) => {
                    logger.error(
                        "watcher",
                        &format!("signature manuelle non enregistrée : {error}"),
                    );
                    notify(
                        config,
                        "Signature manuelle non enregistrée",
                        "L'état n'a pas pu être enregistré. Vérifie le créneau avant la prochaine ouverture.",
                        NoticeUrgency::Critical,
                    );
                }
            }
        }
        AnswerDecision::NoAnswer => {
            cooldowns.insert(
                key.to_owned(),
                engine::cooldown_until(now(), config.watcher.prompt_retry),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn sign(
    config: &Config,
    config_path: &std::path::Path,
    state: &mut StateStore,
    cooldowns: &mut BTreeMap<String, f64>,
    key: &str,
    window_key: Option<&str>,
    cookie: Option<String>,
    logger: &Logger,
) {
    // La fenetre d'animation est un processus separe : elle apparait meme
    // quand le tableau de bord est ferme, et se referme d'elle-meme.
    spawn_signature_window(config_path);
    // L'interface lit cet etat pendant que le navigateur signe, pour afficher
    // la fenetre d'attente ; il est efface quel que soit le resultat.
    let _ = state.set_meta("signing_started_at", now_iso());
    let outcome = sign_with_browser(config, cookie, logger);
    let _ = state.remove_meta("signing_started_at");
    match outcome {
        Ok(outcome) if outcome.signed() => {
            let _ = state.mark(key);
            let _ = state.increment("stats.signed", 1);
            analytics_io::record_signature(config, state);
            let _ = state.set_meta("last_signed_at", now_iso());
            if let Some(window) = window_key {
                let _ = state.mark_window(window, "signed");
            }
            logger.info("watcher", "presence signee");
            let body = outcome.confirmation.as_deref().map_or_else(
                || "Émargement enregistré sur CESAR.".to_owned(),
                |text| format!("Emargement signe : {text}"),
            );
            notify(config, "Presence pointee", &body, NoticeUrgency::Normal);
        }
        Ok(outcome) if outcome.no_signal() => {
            logger.warn("watcher", "émargement absent à l'ouverture du navigateur");
            cooldowns.insert(
                key.to_owned(),
                engine::cooldown_until(now(), config.watcher.prompt_retry),
            );
        }
        Ok(outcome) => {
            let message = outcome
                .message
                .unwrap_or_else(|| "signature impossible".to_owned());
            let _ = state.increment("stats.errors", 1);
            record_error(state, &message);
            logger.error("watcher", &format!("échec de la signature : {message}"));
            cooldowns.insert(
                key.to_owned(),
                engine::cooldown_until(now(), config.watcher.prompt_retry),
            );
            notify(
                config,
                "Échec du pointage",
                &message,
                NoticeUrgency::Critical,
            );
        }
        Err(error) => {
            let _ = state.increment("stats.errors", 1);
            record_error(state, &error.message);
            logger.error("watcher", &format!("échec de la signature : {error}"));
            // Seul un echec ou le site a prouve qu'il n'avait rien enregistre
            // merite un essai rapide. Les erreurs de session ou de transport
            // gardent le delai normal pour ne pas relancer a chaque cycle.
            let delay = if error.retry_soon {
                engine::SIGNATURE_RETRY_SECONDS
            } else {
                config.watcher.prompt_retry
            };
            cooldowns.insert(key.to_owned(), engine::cooldown_until(now(), delay));
        }
    }
}

/// Etat du moteur de signature pour `checkmate self-test`.
pub fn signature_engine_status(config: &Config) -> Result<String, String> {
    if let Some(configured) = &config.watcher.executable_path {
        let path = std::path::Path::new(configured);
        if path.is_file() {
            return Ok(format!("Chromium impose : {}", path.display()));
        }
        return Err(format!("executable_path introuvable : {}", path.display()));
    }
    match checkmate_browser::download::installed(&paths::default_chromium_dir()) {
        Ok(Some(path)) => Ok(format!("Chromium pret : {}", path.display())),
        Ok(None) => {
            let release = checkmate_browser::download::pinned().map_err(|error| error.0)?;
            Ok(format!(
                "Chromium {} téléchargé au premier lancement",
                release.version
            ))
        }
        Err(error) => Err(error.0),
    }
}

fn sign_with_browser(
    config: &Config,
    cookie: Option<String>,
    logger: &Logger,
) -> Result<browser_sign::Outcome, SignError> {
    let journal = logger.clone();
    let observer = browser_sign::StepObserver::new(move |message| {
        journal.info("signature", message);
    });
    let options = SignOptions {
        config: config.clone(),
        chromium_root: paths::default_chromium_dir(),
        diagnostics_dir: paths::default_diagnostics_dir(),
        session_cookie: cookie,
        observer: Some(observer),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| SignError::new(format!("moteur asynchrone indisponible : {error}")))?;
    runtime.block_on(async {
        tokio::time::timeout(SIGNATURE_TIMEOUT, browser_sign::sign(&options))
            .await
            .map_err(|_| SignError::new("signature expiree apres 15 minutes"))?
    })
}

#[allow(clippy::cast_precision_loss)]
fn poll_seconds(config: &Config) -> f64 {
    config.watcher.poll_interval.max(1) as f64
}

fn publish(
    snapshot: &Mutex<serde_json::Value>,
    config: &Config,
    state: &StateStore,
    config_path: &std::path::Path,
    started_at: i64,
    blocked: Option<&Blocked>,
) {
    let value = runtime::snapshot(&SnapshotInput {
        config,
        state,
        config_path,
        started_at,
        now: PrimitiveMoment::now(),
        blocked,
    });
    if let Ok(mut slot) = snapshot.lock() {
        *slot = value;
    }
}

fn required_release(config: &Config) -> Option<Release> {
    if !config.updates.enabled {
        return None;
    }
    let client = Http::default_client();
    let releases = releases_io::releases(&client, &paths::default_releases_cache_file()).ok()?;
    policy::update_policy_for(
        checkmate_core::VERSION,
        &config.updates.channel,
        &releases,
        crate::target(),
    )
    .required
}

/// Verifie juste avant de signer qu'une pause acceptee pendant l'attente bloque.
fn pause_after_decision(
    config: &Config,
    state: &mut StateStore,
    decision: AnswerDecision,
) -> Option<&'static str> {
    if decision != AnswerDecision::Sign {
        return None;
    }
    let _ = state.reload();
    pause(config, state).map(|active| active.reason.label())
}

fn pause(config: &Config, state: &StateStore) -> Option<engine::Pause> {
    let now = local_now();
    if let Some(until) = vacation::active_until(state.meta(vacation::META_KEY), now) {
        return Some(engine::Pause {
            reason: engine::PauseReason::Vacation,
            resume: until,
            window_key: None,
        });
    }
    engine::pause_reason(
        &config.schedule,
        now,
        |key| state.window_done(key),
        |key| state.window_reason(key).map(str::to_owned),
    )
}

fn wait_for_new_window(
    config: &Config,
    expected: &engine::Pause,
    stop: &AtomicBool,
    tray: Option<&mut TrayGuard>,
    logger: &Logger,
    state: &mut StateStore,
    background: &mut BackgroundTasks,
) {
    let mut tray = tray;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let _ = state.reload();
        background.maybe_run(config, state, logger);
        let now = local_now();
        if pause(config, state).as_ref() != Some(expected) {
            return;
        }
        let remaining = match expected.reason {
            engine::PauseReason::Vacation => (expected.resume - now).as_seconds_f64(),
            _ => engine::seconds_until_next(&config.schedule, now),
        };
        sleep_seconds(engine::wait_chunk(remaining), stop);
        if let Some(guard) = tray.as_deref_mut() {
            guard.ensure_alive(logger);
        }
    }
}

fn fail(state: &mut StateStore, logger: &Logger, config: &Config, message: &str) {
    let _ = state.increment("stats.errors", 1);
    record_error(state, message);
    analytics_io::record_health(config, state);
    logger.error("watcher", message);
    let instant = now();
    let expired = message.contains(checkmate_core::login::EXPIRED_PASSWORD);
    let due = if expired {
        password_notice_due(state, instant)
    } else {
        error_notice_due(state, instant)
    };
    if !due {
        return;
    }
    let (title, urgency) = if expired {
        ("Mot de passe CESAR expiré", NoticeUrgency::Critical)
    } else {
        ("Surveillance CESAR", NoticeUrgency::Normal)
    };
    let outcome = notify(config, title, message, urgency);
    if !notice_delivered(&outcome) {
        return;
    }
    let key = if expired {
        "last_password_notice_at"
    } else {
        "last_error_notice_at"
    };
    let _ = state.set_meta(key, instant.to_string());
    let _ = state.set_meta("error_notice_active", "1");
}

/// Vrai seulement quand la notification a réellement été affichée.
fn notice_delivered(outcome: &notify::NotifyOutcome) -> bool {
    matches!(
        outcome,
        notify::NotifyOutcome::Shown | notify::NotifyOutcome::FallbackShown
    )
}

/// Vrai quand une notification d'erreur est due.
///
/// Un CESAR qui ne repond plus declenchait une notification par cycle de
/// sondage, soit une toutes les dix secondes.
fn error_notice_due(state: &StateStore, instant: f64) -> bool {
    state
        .meta("last_error_notice_at")
        .and_then(|value| value.parse::<f64>().ok())
        .is_none_or(|sent| instant - sent >= ERROR_NOTICE_COOLDOWN_SECONDS)
}

/// Vrai quand la notification de mot de passe expire est due.
///
/// Un mot de passe expire ne se repare pas tout seul : inutile de rappeler
/// toutes les quinze minutes une consigne que l'utilisateur doit appliquer.
fn password_notice_due(state: &StateStore, instant: f64) -> bool {
    state
        .meta("last_password_notice_at")
        .and_then(|value| value.parse::<f64>().ok())
        .is_none_or(|sent| instant - sent >= PASSWORD_NOTICE_COOLDOWN_SECONDS)
}

fn record_error(state: &mut StateStore, message: &str) {
    let kind = if message.contains(checkmate_core::login::EXPIRED_PASSWORD) {
        "password"
    } else if message.contains(checkmate_core::login::REFUSED_LOGIN) {
        "credentials"
    } else {
        "watcher"
    };
    let _ = state.set_meta("last_error_at", now_iso());
    let _ = state.set_meta("last_error_kind", kind);
    let _ = state.set_meta("last_error_message", message);
}

fn record_success(state: &mut StateStore, logger: &Logger, config: &Config) {
    let Some(error_at) = state.meta("last_error_at").map(str::to_owned) else {
        return;
    };
    let ok_at = state.meta("last_ok_at").map(str::to_owned);
    if ok_at.is_some_and(|value| value >= error_at) {
        return;
    }
    let _ = state.set_meta("last_ok_at", now_iso());
    logger.info("watcher", "erreur precedente resolue");
    if state.meta("error_notice_active") == Some("1") {
        let _ = state.remove_meta("error_notice_active");
        notify(
            config,
            "Surveillance CESAR",
            "Connexion CESAR rétablie.",
            NoticeUrgency::Normal,
        );
    }
    analytics_io::record_health(config, state);
}

fn notify(
    config: &Config,
    title: &str,
    body: &str,
    urgency: NoticeUrgency,
) -> notify::NotifyOutcome {
    if !config.notifications.enabled {
        return notify::NotifyOutcome::Unavailable("notifications desactivees".to_owned());
    }
    let notice = Notice::new(title, body).with_urgency(urgency);
    notify::send(&notice)
}

fn sleep_seconds(seconds: f64, stop: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Un reveil par seconde suffit pour l'arret, et divise par cinq les
        // reveils inutiles d'un cycle de dix secondes.
        std::thread::sleep(remaining.min(Duration::from_secs(1)));
    }
}

struct TrayGuard {
    child: Option<std::process::Child>,
    config_path: PathBuf,
}

impl TrayGuard {
    /// Relance l'icone si elle s'est arretee.
    ///
    /// `try_wait` moissonne le processus termine, ce qui evite le zombie et
    /// permet de detecter une icone morte sans bloquer la boucle.
    fn ensure_alive(&mut self, logger: &Logger) {
        if self.running() {
            return;
        }
        self.child = spawn_child(&self.config_path);
        if self.child.is_some() {
            logger.info("watcher", "icone de notification relancee");
        } else {
            logger.warn("watcher", "icone de notification indisponible");
        }
    }

    fn running(&mut self) -> bool {
        matches!(
            self.child.as_mut().map(std::process::Child::try_wait),
            Some(Ok(None))
        )
    }
}

impl Drop for TrayGuard {
    fn drop(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn spawn_tray(logger: &Logger, config_path: &std::path::Path) -> Option<TrayGuard> {
    let guard = spawn_child(config_path).map(|child| TrayGuard {
        child: Some(child),
        config_path: config_path.to_path_buf(),
    });
    if guard.is_none() {
        logger.warn("watcher", "icone de notification indisponible");
    }
    guard
}

/// Lance la fenetre d'animation de signature, sans attendre son code de sortie.
fn spawn_signature_window(config_path: &std::path::Path) {
    if crate::headless_by_environment() {
        return;
    }
    let Some(binary) = ui_binary() else {
        return;
    };
    let mut command = std::process::Command::new(binary);
    configure_child(&mut command);
    // Le service peut avoir perdu DISPLAY ; systemd le fournit encore.
    for (key, value) in crate::graphical_environment() {
        command.env(key, value);
    }
    command.arg("--signature").arg("--config").arg(config_path);
    // La fenetre se ferme seule : un thread la moissonne pour ne pas laisser
    // de zombie jusqu'a l'arret du moteur.
    if let Ok(mut child) = command.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Reglages communs aux processus d'interface lances par le moteur.
fn configure_child(command: &mut std::process::Command) {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        // Les avertissements de l'interface doivent finir dans le journal du
        // service, sinon une fenetre morte reste invisible a l'utilisateur.
        .stderr(std::process::Stdio::inherit());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW : pas de console visible, mais les handles
        // standard restent heritables pour journaliser les erreurs.
        command.creation_flags(0x0800_0000);
    }
}

fn spawn_child(config_path: &std::path::Path) -> Option<std::process::Child> {
    let binary = ui_binary()?;
    let mut command = std::process::Command::new(binary);
    configure_child(&mut command);
    command.arg("--tray").arg("--config").arg(config_path);
    command.spawn().ok()
}

fn ui_binary() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("CHECKMATE_UI_BINARY") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Some(path);
        }
    }
    let name = if cfg!(windows) {
        "checkmate-ui.exe"
    } else {
        "checkmate-ui"
    };
    let mut candidates = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        candidates.push(directory.join(name));
        candidates.push(directory.join("_internal").join(name));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|entry| entry.join(name)));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Code de sortie apres un arret demande par signal.
///
/// Parite avec Python : SIGINT (Ctrl+C) rend 130, SIGTERM (arret propre,
/// notamment systemd) rend 0.
pub fn stop_exit_code(sigint_received: bool) -> i32 {
    if sigint_received { 130 } else { 0 }
}

/// Installe les gestionnaires de signaux d'arret.
///
/// Renvoie le drapeau d'arret combine et un drapeau indiquant qu'un SIGINT
/// (Ctrl+C) a ete recu, pour distinguer le code de sortie 130 (parite
/// Python) d'un arret propre sur SIGTERM (code 0).
fn install_stop_flag() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let stop = Arc::new(AtomicBool::new(false));
    let sigint = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&sigint));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stop));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop));
    (stop, sigint)
}

fn local_now() -> PrimitiveDateTime {
    let moment =
        time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    PrimitiveDateTime::new(moment.date(), moment.time())
}

fn local_date() -> time::Date {
    local_now().date()
}

fn now_iso() -> String {
    let pattern = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
    local_now().format(&pattern).unwrap_or_default()
}

fn format_moment(moment: PrimitiveDateTime) -> String {
    let pattern = format_description!("[day]/[month] [hour]:[minute]");
    moment.format(&pattern).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        ERROR_NOTICE_COOLDOWN_SECONDS, auto_update_allowed, error_notice_due, notice_delivered,
        pause,
    };
    use crate::notify::NotifyOutcome;
    use crate::state_io::StateStore;
    use checkmate_core::config::{DefaultPaths, default_config};
    use checkmate_core::engine::AnswerDecision;
    use checkmate_core::engine::PauseReason;
    use checkmate_core::vacation;

    #[test]
    fn ne_compte_que_les_notifications_affichees() {
        assert!(notice_delivered(&NotifyOutcome::Shown));
        assert!(notice_delivered(&NotifyOutcome::FallbackShown));
        assert!(!notice_delivered(&NotifyOutcome::Unavailable(
            "service absent".to_owned()
        )));
    }

    #[test]
    fn limite_les_notifications_d_erreur() {
        let directory = std::env::temp_dir().join(format!(
            "checkmate-notice-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&directory).expect("dossier");
        let mut state = StateStore::open(directory.join("state.json"), 3600);
        assert!(error_notice_due(&state, 1_000.0));
        state
            .set_meta("last_error_notice_at", "1000")
            .expect("meta");
        assert!(!error_notice_due(
            &state,
            1_000.0 + ERROR_NOTICE_COOLDOWN_SECONDS - 1.0
        ));
        assert!(error_notice_due(
            &state,
            1_000.0 + ERROR_NOTICE_COOLDOWN_SECONDS
        ));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn les_vacances_actives_priment_sur_le_planning() {
        let directory = std::env::temp_dir().join(format!(
            "checkmate-vacation-pause-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("dossier");
        let mut state = StateStore::open(directory.join("state.json"), 3600);
        let config = default_config(&DefaultPaths::placeholder(), "1.2.4");
        let now = super::local_now();
        let until = vacation::until_after_days(now, 7);
        state
            .set_meta(vacation::META_KEY, vacation::format_until(until))
            .expect("vacances");
        let active = pause(&config, &state).expect("pause vacations");
        assert_eq!(active.reason, PauseReason::Vacation);
        assert_eq!(active.resume, until);
        assert_eq!(active.window_key, None);

        state
            .set_meta(vacation::META_KEY, "2020-01-01T00:00:00")
            .expect("vacances passees");
        assert!(pause(&config, &state).is_none_or(|value| value.reason != PauseReason::Vacation));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn une_vacances_acceptee_pendant_l_attente_bloque_la_signature() {
        let directory = std::env::temp_dir().join(format!(
            "checkmate-pause-decision-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("dossier");
        let path = directory.join("state.json");
        let config = default_config(&DefaultPaths::placeholder(), "1.3.0");
        let mut watcher = StateStore::open(&path, 3600);
        let mut action = StateStore::open(&path, 3600);
        let until = vacation::until_after_days(super::local_now(), 7);
        action
            .set_meta(vacation::META_KEY, vacation::format_until(until))
            .expect("vacances");
        assert_eq!(
            super::pause_after_decision(&config, &mut watcher, AnswerDecision::Sign),
            Some("en vacances")
        );
        assert_eq!(
            super::pause_after_decision(&config, &mut watcher, AnswerDecision::Absent),
            None
        );
        assert_eq!(
            super::pause_after_decision(&config, &mut watcher, AnswerDecision::ManualSigned),
            None
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn le_canal_ne_bloque_plus_la_mise_a_jour_automatique() {
        let mut config = default_config(&DefaultPaths::placeholder(), "1.0.1");
        config.updates.channel = "beta".to_owned();
        config.updates.automatic = true;
        assert!(auto_update_allowed(&config));
        config.updates.channel = "stable".to_owned();
        assert!(auto_update_allowed(&config));
        config.updates.automatic = false;
        assert!(!auto_update_allowed(&config));
        config.updates.automatic = true;
        config.updates.enabled = false;
        assert!(!auto_update_allowed(&config));
    }
}
