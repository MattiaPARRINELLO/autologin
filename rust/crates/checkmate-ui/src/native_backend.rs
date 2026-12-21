use std::path::PathBuf;

use checkmate_core::actions::ActionRequest;
use checkmate_core::config::Config;
use checkmate_core::status::{ActionResult, StatusSnapshot};
use checkmate_core::updates::{parse_version, select_latest};
use checkmate_platform::config_io;
use checkmate_platform::http::Http;
use checkmate_platform::paths;
use checkmate_platform::releases_io;
use checkmate_platform::runtime::{self, Blocked, PrimitiveMoment, SnapshotInput};
use checkmate_platform::state_io::StateStore;

use crate::client::{ApiError, Backend};
use time::PrimitiveDateTime;

fn checkmate_cli_binary() -> PathBuf {
    let name = if cfg!(windows) {
        "checkmate.exe"
    } else {
        "checkmate"
    };
    if let Ok(current) = std::env::current_exe()
        && let Some(parent) = current.parent()
    {
        let sibling = parent.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

/// Backend natif : lit l'etat directement depuis les fichiers (config + state),
/// sans serveur HTTP local ni `runtime.json`.
#[derive(Debug, Clone)]
pub struct NativeBackend {
    config_path: PathBuf,
}

impl NativeBackend {
    #[must_use]
    pub fn new(config_path: PathBuf) -> Self {
        Self { config_path }
    }

    #[must_use]
    pub fn discover() -> Self {
        Self::new(paths::default_config_path())
    }

    fn load_config(&self) -> Result<Config, ApiError> {
        match config_io::load_with(&self.config_path, false) {
            Ok(config) => Ok(config),
            Err(_) if !self.config_path.exists() => Ok(checkmate_core::config::default_config(
                &paths::config_defaults(),
                checkmate_core::VERSION,
            )),
            Err(error) => Err(ApiError::Setup(error.0)),
        }
    }

    fn blocked_from_state(state: &StateStore) -> Option<Blocked> {
        let tag = state.meta("required_blocked_tag")?;
        Some(Blocked {
            tag: tag.to_owned(),
            reason: state
                .meta("required_blocked_reason")
                .unwrap_or("securite")
                .to_owned(),
            url: state.meta("required_blocked_url").unwrap_or("").to_owned(),
            migration: state.meta("required_blocked_migration").map(str::to_owned),
        })
    }
}

impl Backend for NativeBackend {
    fn state_file(&self) -> Option<PathBuf> {
        self.load_config()
            .ok()
            .map(|config| config.watcher.state_file)
    }

    fn status(&self) -> Result<StatusSnapshot, ApiError> {
        let config = self.load_config()?;
        let state = StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
        let started_at = state
            .meta("started_at")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let blocked = Self::blocked_from_state(&state);
        let now = PrimitiveMoment::now();
        let value = runtime::snapshot(&SnapshotInput {
            config: &config,
            state: &state,
            config_path: &self.config_path,
            started_at,
            now,
            blocked: blocked.as_ref(),
        });
        let mut status = serde_json::from_value::<StatusSnapshot>(value)
            .map_err(|error| ApiError::Decode(error.to_string()))?;
        status.engine_running = checkmate_platform::instance::watcher_alive();
        Ok(status)
    }

    fn last_sent_signature(&self) -> Option<(PathBuf, String)> {
        let entries = std::fs::read_dir(paths::default_diagnostics_dir()).ok()?;
        let mut folders: Vec<_> = entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("signature-")
            })
            .collect();
        folders.sort_by_key(std::fs::DirEntry::file_name);
        let latest = folders.last()?;
        let canvas = latest.path().join("canvas.png");
        canvas
            .is_file()
            .then(|| (canvas, latest.file_name().to_string_lossy().into_owned()))
    }

    fn signature(&self) -> Result<Vec<checkmate_core::setup::SignaturePoint>, ApiError> {
        let config = self.load_config()?;
        checkmate_core::signature::load(&config.signature.file).map_err(|error| {
            ApiError::Rejected {
                status: 404,
                message: error.to_string(),
            }
        })
    }

    fn support_bundle(&self) -> Result<PathBuf, ApiError> {
        let config = self.load_config()?;
        checkmate_platform::support_io::build_support_bundle(&config, &self.config_path, None, None)
            .map_err(|message| ApiError::Rejected {
                status: 500,
                message,
            })
    }

    #[allow(clippy::too_many_lines)]
    fn action(&self, request: &ActionRequest) -> Result<ActionResult, ApiError> {
        let config = self.load_config()?;
        match request.action {
            "quit" | "stop" => {
                let mut store =
                    StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
                store
                    .set_meta("stop_requested", "1")
                    .map_err(|error| ApiError::Rejected {
                        status: 500,
                        message: format!("etat non enregistre : {error}"),
                    })?;
                // Arret explicite : systemd ne relance pas, meme avec
                // Restart=always. Le marqueur empeche le watchdog de relancer.
                checkmate_platform::mark_user_stop();
                let _ = checkmate_platform::autostart::stop();
                Ok(ActionResult {
                    ok: true,
                    message: Some("Arret demande.".to_owned()),
                    ..Default::default()
                })
            }
            "test-notification" => {
                let notice = checkmate_platform::notify::Notice::new(
                    checkmate_core::NAME,
                    "Notification de test.",
                );
                let outcome = checkmate_platform::notify::send(&notice);
                if matches!(
                    outcome,
                    checkmate_platform::notify::NotifyOutcome::Unavailable(_)
                ) {
                    return Err(ApiError::Rejected {
                        status: 500,
                        message: "notification impossible sur ce système".to_owned(),
                    });
                }
                Ok(ActionResult {
                    ok: true,
                    message: Some("Notification de test envoyee.".to_owned()),
                    ..Default::default()
                })
            }
            "mark-signed" => {
                let now = PrimitiveMoment::now();
                let moment = PrimitiveDateTime::new(now.date, now.time);
                let window = config.schedule.window_key(moment);
                let mut store =
                    StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
                store
                    .mark_manual_signed(window.as_deref(), &now.iso())
                    .map_err(|error| ApiError::Rejected {
                        status: 500,
                        message: format!("etat non enregistre : {error}"),
                    })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some("Créneau marqué signé à la main.".to_owned()),
                    ..Default::default()
                })
            }
            "vacation" => {
                let mut store =
                    StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
                if request.cancel == Some(true) {
                    store
                        .remove_meta(checkmate_core::vacation::META_KEY)
                        .map_err(|error| ApiError::Rejected {
                            status: 500,
                            message: format!("etat non enregistre : {error}"),
                        })?;
                    return Ok(ActionResult {
                        ok: true,
                        message: Some("Vacances annulees, la surveillance reprend.".to_owned()),
                        ..Default::default()
                    });
                }
                let now = PrimitiveMoment::now();
                let moment = PrimitiveDateTime::new(now.date, now.time);
                let until = if let Some(value) = request.until.as_deref() {
                    let parsed = checkmate_core::vacation::parse_until(value).ok_or_else(|| {
                        ApiError::Rejected {
                            status: 400,
                            message: "date de reprise invalide".to_owned(),
                        }
                    })?;
                    if parsed <= moment {
                        return Err(ApiError::Rejected {
                            status: 400,
                            message: "la date de reprise doit etre dans le futur".to_owned(),
                        });
                    }
                    parsed
                } else {
                    let days = request.days.ok_or_else(|| ApiError::Rejected {
                        status: 400,
                        message: "duree de vacances manquante".to_owned(),
                    })?;
                    if days == 0 || days > checkmate_core::vacation::MAX_DAYS {
                        return Err(ApiError::Rejected {
                            status: 400,
                            message: format!(
                                "duree invalide : entre 1 et {} jours",
                                checkmate_core::vacation::MAX_DAYS
                            ),
                        });
                    }
                    checkmate_core::vacation::until_after_days(moment, days)
                };
                let until_text = checkmate_core::vacation::format_until(until);
                store
                    .set_meta(checkmate_core::vacation::META_KEY, until_text.clone())
                    .map_err(|error| ApiError::Rejected {
                        status: 500,
                        message: format!("etat non enregistre : {error}"),
                    })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some(format!(
                        "Vacances enregistrées. Reprise le {}.",
                        checkmate_core::timefmt::date_long(&until_text)
                    )),
                    ..Default::default()
                })
            }
            "configure" => {
                let binary = checkmate_platform::ui_binary().ok_or_else(|| ApiError::Rejected {
                    status: 500,
                    message: "checkmate-ui introuvable".to_owned(),
                })?;
                let mut command = std::process::Command::new(binary);
                command
                    .arg("--setup")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    command.creation_flags(0x0800_0000);
                }
                command.spawn().map_err(|error| ApiError::Rejected {
                    status: 500,
                    message: format!("lancement de l'assistant impossible : {error}"),
                })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some("Assistant de configuration ouvert.".to_owned()),
                    ..Default::default()
                })
            }
            "open-logs" => {
                let path = paths::default_log_file();
                #[cfg(target_os = "linux")]
                let program = "xdg-open";
                #[cfg(target_os = "macos")]
                let program = "open";
                #[cfg(target_os = "windows")]
                let program = "explorer";
                #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
                let program = "true";
                std::process::Command::new(program)
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|error| ApiError::Rejected {
                        status: 500,
                        message: format!("ouverture des logs impossible : {error}"),
                    })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some("Dossier des logs ouvert.".to_owned()),
                    ..Default::default()
                })
            }
            "dismiss-release" => {
                let version = checkmate_core::VERSION.to_owned();
                let mut store =
                    StateStore::open(&config.watcher.state_file, config.watcher.dedupe_ttl);
                store
                    .update(|state| {
                        checkmate_platform::release_notes_io::dismiss(state, &version);
                    })
                    .map_err(|error| ApiError::Rejected {
                        status: 500,
                        message: format!("etat non enregistre : {error}"),
                    })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some("Nouveautes fermees.".to_owned()),
                    ..Default::default()
                })
            }
            "set-channel" => {
                let channel = request
                    .channel
                    .clone()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| ApiError::Rejected {
                        status: 400,
                        message: "canal manquant".to_owned(),
                    })?;
                config_io::save_channel(&self.config_path, &channel).map_err(|error| {
                    ApiError::Rejected {
                        status: 500,
                        message: error.0,
                    }
                })?;
                Ok(ActionResult {
                    ok: true,
                    channel: Some(channel.clone()),
                    message: Some(format!("Canal {channel} enregistre.")),
                    ..Default::default()
                })
            }
            "restart" => {
                checkmate_platform::clear_user_stop();
                #[cfg(target_os = "windows")]
                {
                    // Pas de gestionnaire de service : demander l'arret au
                    // moteur, attendre la liberation de l'instance, relancer.
                    let state_path = config.watcher.state_file.clone();
                    let ttl = config.watcher.dedupe_ttl;
                    let config_path = self.config_path.clone();
                    StateStore::open(&state_path, ttl)
                        .set_meta("stop_requested", "1")
                        .map_err(|error| ApiError::Rejected {
                            status: 500,
                            message: format!("arret non demande : {error}"),
                        })?;
                    std::thread::spawn(move || {
                        let limite = std::time::Instant::now() + std::time::Duration::from_secs(30);
                        while checkmate_platform::instance::watcher_alive()
                            && std::time::Instant::now() < limite
                        {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        let mut store = StateStore::open(&state_path, ttl);
                        let _ = store.remove_meta("stop_requested");
                        let mut command = std::process::Command::new(checkmate_cli_binary());
                        command
                            .arg("run")
                            .arg("--config")
                            .arg(&config_path)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        {
                            use std::os::windows::process::CommandExt;
                            command.creation_flags(0x0800_0000);
                        }
                        let _ = command.spawn();
                    });
                }
                #[cfg(not(target_os = "windows"))]
                {
                    checkmate_platform::autostart::restart().map_err(|error| {
                        ApiError::Rejected {
                            status: 500,
                            message: format!("redémarrage impossible : {error}"),
                        }
                    })?;
                }
                Ok(ActionResult {
                    ok: true,
                    message: Some(format!("{} redémarre.", checkmate_core::NAME)),
                    ..Default::default()
                })
            }
            "install-update" => {
                let mut command = std::process::Command::new(checkmate_cli_binary());
                command
                    .args([
                        "update",
                        "now",
                        "--yes",
                        "--path",
                        &self.config_path.display().to_string(),
                    ])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                checkmate_platform::hide_console(&mut command);
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    command.process_group(0);
                }
                command.spawn().map_err(|error| ApiError::Rejected {
                    status: 500,
                    message: format!("lancement de la mise à jour impossible : {error}"),
                })?;
                Ok(ActionResult {
                    ok: true,
                    message: Some("Installation de la mise à jour lancée.".to_owned()),
                    ..Default::default()
                })
            }
            "check-update" => {
                let channel = &config.updates.channel;
                let client = Http::default_client();
                let releases =
                    releases_io::releases(&client, &paths::default_releases_cache_file()).map_err(
                        |error| ApiError::Rejected {
                            status: 502,
                            message: format!("verification impossible : {error}"),
                        },
                    )?;
                let current = parse_version(checkmate_core::VERSION).unwrap_or_default();
                let Some(latest) = select_latest(&releases, channel) else {
                    return Ok(ActionResult {
                        ok: true,
                        available: Some(false),
                        channel: Some(channel.clone()),
                        message: Some(format!(
                            "{} {} est à jour.",
                            checkmate_core::NAME,
                            checkmate_core::VERSION
                        )),
                        ..Default::default()
                    });
                };
                if latest.version <= current {
                    return Ok(ActionResult {
                        ok: true,
                        available: Some(false),
                        channel: Some(channel.clone()),
                        message: Some(format!(
                            "{} {} est à jour.",
                            checkmate_core::NAME,
                            checkmate_core::VERSION
                        )),
                        ..Default::default()
                    });
                }
                Ok(ActionResult {
                    ok: true,
                    available: Some(true),
                    channel: Some(channel.clone()),
                    version: Some(latest.version_text()),
                    url: Some(latest.url.clone()),
                    teaser: latest.teaser.clone(),
                    message: Some(format!("Mise a jour disponible : {}", latest.tag)),
                })
            }
            _ => Err(ApiError::Rejected {
                status: 400,
                message: "action inconnue".to_owned(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("checkmate-native-backend-{name}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("dossier");
        path
    }

    #[test]
    fn enregistre_et_annule_les_vacances() {
        let root = temp_dir("vacation");
        let state_path = root.join("state.json");
        let config_path = root.join("config.toml");
        fs::write(
            &state_path,
            r#"{"signals":{},"windows":{},"window_reasons":{},"meta":{}}"#,
        )
        .expect("etat");
        let config_text = format!(
            r#"
[cesar]
base_url = "https://cesar.example"
username = "demo"
password = "secret"

[watcher]
state_file = "{}"
dedupe_ttl = 86400
auto_sign = false

[schedule]
enabled = true
days = ["mon"]
windows = ["08:00-09:00"]
"#,
            state_path.display().to_string().replace('\\', "/")
        );
        fs::write(&config_path, config_text).expect("config");
        let backend = NativeBackend::new(config_path);

        let response = backend
            .action(&ActionRequest::vacation_days(14))
            .expect("vacances");
        assert!(response.ok);
        assert!(response.message.unwrap().contains("Reprise le"));
        let store = StateStore::open(&state_path, 86400);
        assert!(store.meta(checkmate_core::vacation::META_KEY).is_some());

        let error = backend
            .action(&ActionRequest {
                days: Some(0),
                ..ActionRequest::vacation_days(0)
            })
            .unwrap_err();
        assert!(matches!(error, ApiError::Rejected { status: 400, .. }));

        let response = backend
            .action(&ActionRequest::vacation_cancel())
            .expect("annulation");
        assert!(response.ok);
        let store = StateStore::open(&state_path, 86400);
        assert!(store.meta(checkmate_core::vacation::META_KEY).is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lit_l_etat_sans_runtime_json() {
        let root = temp_dir("status");
        let state_path = root.join("state.json");
        let config_path = root.join("config.toml");
        fs::write(
            &state_path,
            r#"{"signals":{},"windows":{},"window_reasons":{},"meta":{"started_at":"1700000000"}}"#,
        )
        .expect("etat");
        let config_text = format!(
            r#"
[cesar]
base_url = "https://cesar.example"
username = "demo"
password = "secret"

[watcher]
state_file = "{}"
dedupe_ttl = 86400
auto_sign = false

[schedule]
enabled = true
days = ["mon"]
windows = ["08:00-09:00"]
"#,
            state_path.display().to_string().replace('\\', "/")
        );
        fs::write(&config_path, config_text).expect("config");
        let backend = NativeBackend::new(config_path.clone());
        let status = backend.status().expect("statut natif");
        assert_ne!(status.started_at, "");
        let _ = fs::remove_dir_all(root);
    }
}
