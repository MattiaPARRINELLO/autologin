//! Commandes de service de la tranche T3.
//!
//! La boucle de surveillance et la signature sont desormais natives Rust. Ces
//! commandes exposent les services dont Rust est desormais proprietaire :
//! config, etat, logs, trousseau, mises a jour, notes, analytics, diffusion,
//! selecteurs et support.

use std::path::PathBuf;

use base64::Engine;
use checkmate_core::config::{self, Config};
use checkmate_core::policy::{self, UpdatePolicy};
use checkmate_core::support as support_core;
use checkmate_core::updates;
use checkmate_platform::http::Http;
use checkmate_platform::logging::Logger;
use checkmate_platform::state_io::StateStore;
use checkmate_platform::watcher_engine;
use checkmate_platform::{
    analytics_io, broadcast_io, config_io, credentials, paths, release_notes_io, releases_io,
    selectors_io, support_channel, support_io, support_ui, update_io,
};

/// Code de sortie quand une mise a jour obligatoire bloque `run --once`.
pub const BLOCKED_EXIT_CODE: i32 = 3;

fn argument(args: &[String], name: &str) -> Option<String> {
    let index = args.iter().position(|item| item == name)?;
    args.get(index + 1).cloned()
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|item| item == name)
}

fn config_path(args: &[String]) -> PathBuf {
    argument(args, "--path").map_or_else(paths::default_config_path, PathBuf::from)
}

fn state_path(args: &[String]) -> PathBuf {
    argument(args, "--state").map_or_else(paths::default_state_file, PathBuf::from)
}

fn load_config(args: &[String], require_password: bool) -> Result<Config, String> {
    config_io::load_with(&config_path(args), require_password).map_err(|error| error.0)
}

fn print_config(config: &Config) {
    print!("{}", config::config_to_toml_string(config, None, None));
}

fn print_policy(channel: &str, policy: &UpdatePolicy) {
    match policy.latest.as_ref() {
        Some(latest) if policy.available() => {
            println!("mise a jour disponible : {} (canal {channel})", latest.tag);
            println!("url : {}", latest.url);
            if let Some(teaser) = &latest.teaser {
                println!("resume : {teaser}");
            }
        }
        _ => println!("CheckMate est à jour (canal {channel})"),
    }
    if let Some(required) = &policy.required {
        println!(
            "mise a jour obligatoire : {} ({})",
            required.tag,
            required.required_reason.as_deref().unwrap_or("securite")
        );
    }
    if let Some(migration) = &policy.migration {
        println!(
            "migration à installer avant la cible : {} ({})",
            migration.tag,
            migration.migration_reason.as_deref().unwrap_or("format")
        );
    }
}

fn policy_for(config: &Config, client: &Http) -> Result<UpdatePolicy, String> {
    let releases = releases_io::releases(client, &paths::default_releases_cache_file())
        .map_err(|error| error.0)?;
    Ok(policy::update_policy_for(
        checkmate_core::VERSION,
        &config.updates.channel,
        &releases,
        checkmate_platform::target(),
    ))
}

/// Point d'entree des commandes. Rend le code de sortie du processus.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("config") => config_command(&args[1..]),
        Some("state") => state_command(&args[1..]),
        Some("update") => update_command(&args[1..]),
        Some("run") => run_command(&args[1..]),
        Some("release-channel") => release_channel_command(&args[1..]),
        Some("notes") => notes_command(&args[1..]),
        Some("analytics") => analytics_command(&args[1..]),
        Some("broadcast") => broadcast_command(&args[1..]),
        Some("selectors") => selectors_command(&args[1..]),
        Some("support-bundle") => support_command(&args[1..]),
        Some("support") => support_assist_command(&args[1..]),
        Some("support-ui") => support_ui_command(&args[1..]),
        Some("credentials") => credentials_command(&args[1..]),
        Some("help" | "--help" | "-h") | None => {
            usage();
            0
        }
        Some(other) => {
            eprintln!("commande inconnue : {other}");
            usage();
            2
        }
    }
}

fn usage() {
    println!("checkmate <commande>");
    println!("  config show|channel|path");
    println!("  state show|mark|meta|window");
    println!("  update check|now");
    println!("  run [--once] [--dry-run] [--auto]");
    println!("  release-channel <tag>");
    println!("  notes [--celebrate|--dismiss <version>]");
    println!("  analytics <evenement>");
    println!("  broadcast [--notify]");
    println!("  selectors [fetch]");
    println!("  support-bundle [--output <fichier>]");
    println!("  support keygen|send|decrypt");
    println!("  credentials status|set|delete");
}

fn config_command(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("show") => match load_config(&args[1..], false) {
            Ok(config) => {
                print_config(&config);
                0
            }
            Err(error) => fail(&error),
        },
        Some("path") => {
            println!("{}", config_path(&args[1..]).display());
            0
        }
        Some("channel") => {
            let Some(channel) = args.get(1) else {
                eprintln!("usage : checkmate config channel <stable|beta>");
                return 2;
            };
            match config_io::save_channel(&config_path(&args[2..]), channel) {
                Ok(config) => {
                    println!("canal : {}", config.updates.channel);
                    0
                }
                Err(error) => fail(&error.0),
            }
        }
        _ => {
            eprintln!("usage : checkmate config show|channel|path");
            2
        }
    }
}

fn state_command(args: &[String]) -> i32 {
    let mut store = StateStore::open(state_path(&args[1..]), 3600);
    match args.first().map(String::as_str) {
        Some("show") => {
            println!("{}", store.state().to_json());
            0
        }
        Some("mark") => {
            let Some(key) = args.get(1) else {
                return 2;
            };
            match store.mark(key) {
                Ok(()) => 0,
                Err(error) => fail(&error.to_string()),
            }
        }
        Some("meta") => match args.get(1).map(String::as_str) {
            Some("get") => {
                let Some(key) = args.get(2) else {
                    return 2;
                };
                if let Some(value) = store.meta(key) {
                    println!("{value}");
                }
                0
            }
            Some("set") => {
                let (Some(key), Some(value)) = (args.get(2), args.get(3)) else {
                    return 2;
                };
                match store.set_meta(key, value) {
                    Ok(()) => 0,
                    Err(error) => fail(&error.to_string()),
                }
            }
            _ => 2,
        },
        Some("window") => match args.get(1).map(String::as_str) {
            Some("mark") => {
                let (Some(key), Some(reason)) = (args.get(2), args.get(3)) else {
                    return 2;
                };
                match store.mark_window(key, reason) {
                    Ok(()) => 0,
                    Err(error) => fail(&error),
                }
            }
            Some("reason") => {
                let Some(key) = args.get(2) else {
                    return 2;
                };
                if let Some(reason) = store.window_reason(key) {
                    println!("{reason}");
                }
                0
            }
            _ => 2,
        },
        _ => {
            eprintln!("usage : checkmate state show|mark|meta|window");
            2
        }
    }
}

fn update_command(args: &[String]) -> i32 {
    let Ok(config) = load_config(&args[1..], false) else {
        return 1;
    };
    // Un paquet Windows pese une dizaine de Mo : le delai global de 10 s du
    // client par defaut coupe le telechargement sur une liaison lente.
    let client = Http::new(std::time::Duration::from_secs(300));
    match args.first().map(String::as_str) {
        Some("check") => match policy_for(&config, &client) {
            Ok(policy) => {
                print_policy(&config.updates.channel, &policy);
                0
            }
            Err(error) => {
                println!("verification impossible : {error}");
                0
            }
        },
        Some("install") => {
            let Some(version) = args.get(1).filter(|value| !value.starts_with("--")) else {
                eprintln!("usage : checkmate update install <version> [--yes]");
                return 2;
            };
            if !flag(args, "--yes") {
                println!("installation de {version} annulée : relancer avec --yes");
                return 1;
            }
            match update_io::update_version(&client, &paths::default_releases_cache_file(), version)
            {
                Ok(installed) => {
                    println!("installation de {installed} lancée");
                    0
                }
                Err(error) => fail(&error.0),
            }
        }
        Some("now") => {
            let Ok(policy) = policy_for(&config, &client) else {
                return fail("vérification de mise à jour impossible");
            };
            let Some(target) = policy.install_target() else {
                println!("CheckMate est déjà à jour");
                return 0;
            };
            if let Some(teaser) = &target.teaser {
                println!("{teaser}");
            }
            if !flag(args, "--yes") {
                println!(
                    "installation de {} annulée : relancer avec --yes",
                    target.version_text()
                );
                return 1;
            }
            let result = if flag(args, "--automatic") {
                update_io::update_now_respecting_schedule(
                    &config,
                    &client,
                    &paths::default_releases_cache_file(),
                )
            } else {
                update_io::update_now(&config, &client, &paths::default_releases_cache_file())
            };
            match result {
                Ok(version) => {
                    println!("installation de {version} lancée");
                    0
                }
                Err(error) => fail(&error.0),
            }
        }
        _ => {
            eprintln!("usage : checkmate update check|now|install <version> [--yes] [--automatic]");
            2
        }
    }
}

fn run_command(args: &[String]) -> i32 {
    let logger = Logger::setup(flag(args, "--verbose"));
    let options = watcher_engine::Options {
        config_path: config_path(args),
        once: flag(args, "--once"),
        dry_run: flag(args, "--dry-run"),
        auto_override: flag(args, "--auto").then_some(true),
    };
    watcher_engine::run(&options, &logger)
}

fn release_channel_command(args: &[String]) -> i32 {
    let Some(tag) = args.first() else {
        eprintln!("usage : checkmate release-channel watcher-vX.Y.Z");
        return 2;
    };
    match updates::channel_for_tag(tag) {
        Ok(channel) => {
            println!("channel={}", channel.name);
            println!("branch={}", channel.expected_branch);
            println!("version={}", channel.version);
            println!(
                "prerelease={}",
                if channel.prerelease { "true" } else { "false" }
            );
            println!("family={}", channel.family);
            0
        }
        Err(error) => {
            eprintln!("erreur : {error}");
            1
        }
    }
}

fn notes_command(args: &[String]) -> i32 {
    let mut store = StateStore::open(state_path(args), 3600);
    if let Some(version) = argument(args, "--dismiss") {
        release_notes_io::dismiss(store.state_mut(), &version);
        return match store.save() {
            Ok(()) => 0,
            Err(error) => fail(&error.to_string()),
        };
    }
    let note = release_notes_io::prepare_celebration(store.state_mut(), checkmate_core::VERSION);
    match store.save() {
        Ok(()) => {
            match note {
                Some(value) => println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                ),
                None => println!("aucune nouveaute a afficher"),
            }
            0
        }
        Err(error) => fail(&error.to_string()),
    }
}

fn analytics_command(args: &[String]) -> i32 {
    let Some(event) = args.first() else {
        eprintln!("usage : checkmate analytics <install|signature>");
        return 2;
    };
    let Ok(config) = load_config(&args[1..], false) else {
        return 1;
    };
    let mut store = StateStore::open(state_path(args), 3600);
    if event == "install" {
        analytics_io::record_startup(&config, &mut store);
    } else {
        analytics_io::record_signature(&config, &mut store);
    }
    0
}

fn broadcast_command(args: &[String]) -> i32 {
    let Ok(config) = load_config(&args[1..], false) else {
        return 1;
    };
    let mut store = StateStore::open(state_path(args), 3600);
    let client = Http::default_client();
    let notify = flag(args, "--notify");
    let messages = broadcast_io::check_broadcast(&client, &config, &mut store, notify);
    for message in &messages {
        println!("[{}] {} : {}", message.id, message.title, message.text);
    }
    if notify && !messages.is_empty() {
        println!("{} message(s) a notifier", messages.len());
    }
    0
}

fn selectors_command(args: &[String]) -> i32 {
    let client = Http::new(std::time::Duration::from_secs(2));
    let selectors = selectors_io::load_remote_selectors(
        &client,
        checkmate_core::VERSION,
        &selectors_io::default_cache_path(),
        checkmate_core::remote_selectors::REMOTE_SELECTORS_URL,
        std::time::Duration::from_secs(2),
    );
    if flag(args, "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&selectors).unwrap_or_default()
        );
    } else {
        println!("{} selecteur(s) distant(s)", selectors.len());
        for name in selectors.keys() {
            println!("{name}");
        }
    }
    0
}

fn support_command(args: &[String]) -> i32 {
    let Ok(config) = load_config(&args[1..], false) else {
        return 1;
    };
    let output = argument(args, "--output").map(PathBuf::from);
    match support_io::build_support_bundle(
        &config,
        &config_path(&args[1..]),
        output.as_deref(),
        None,
    ) {
        Ok(path) => {
            println!("{}", path.display());
            0
        }
        Err(error) => fail(&error),
    }
}

fn support_assist_command(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("keygen") => support_keygen(&args[1..]),
        Some("send") => support_send(&args[1..]),
        Some("decrypt") => support_decrypt(&args[1..]),
        Some("ui") => support_ui_command(&args[1..]),
        _ => {
            eprintln!("usage : checkmate support keygen|send|decrypt|ui");
            eprintln!("  keygen [--force]");
            eprintln!(
                "  send --install <id> --action <action> [--params <json>] [--ttl 1h|24h] [--user <u>] [--password-file <f>] [--endpoint <url>]"
            );
            eprintln!("  decrypt <fichier> [--key <fichier>] [--output <fichier>]");
            eprintln!("  ui [--user <u>] [--password-file <f>] [--endpoint <url>]");
            2
        }
    }
}

fn environment(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn support_keygen(args: &[String]) -> i32 {
    let directory = support_channel::keys_dir();
    let sign_path = directory.join("sign.key");
    let log_path = directory.join("log.key");
    if !flag(args, "--force") && (sign_path.exists() || log_path.exists()) {
        eprintln!(
            "cles deja presentes dans {} : utiliser --force pour les remplacer",
            directory.display()
        );
        return 1;
    }
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return fail(&format!("dossier de cles impossible : {error}"));
    }
    restrict_directory(&directory);
    let (sign_seed, sign_public) = support_core::generate_signing_key();
    let (log_seed, log_public) = support_core::generate_log_key();
    if let Err(error) = write_private(&sign_path, format!("{sign_seed}\n").as_bytes()) {
        return fail(&format!("ecriture de sign.key impossible : {error}"));
    }
    if let Err(error) = write_private(&log_path, format!("{log_seed}\n").as_bytes()) {
        return fail(&format!("ecriture de log.key impossible : {error}"));
    }
    println!("cle publique de signature : {sign_public}");
    println!("cle publique de journal : {log_public}");
    println!("cles privees : {}", directory.display());
    0
}

fn support_send(args: &[String]) -> i32 {
    let Some(install) = argument(args, "--install") else {
        eprintln!("--install est obligatoire");
        return 2;
    };
    let Some(action) = argument(args, "--action") else {
        eprintln!(
            "--action est obligatoire (logs, update, restart, diagnostic, probe, selectors, session, autostart, debug, browser)"
        );
        return 2;
    };
    if support_core::CommandAction::parse(&action).is_none() {
        eprintln!("action inconnue : {action}");
        return 2;
    }
    // Une collecte de journaux peut attendre une machine hors ligne ; les
    // actions qui redemarrent ou mettent a jour restent valables une heure.
    let default_ttl = if action == "logs" { "24h" } else { "1h" };
    let ttl = match parse_ttl(argument(args, "--ttl").as_deref().unwrap_or(default_ttl)) {
        Ok(ttl) => ttl,
        Err(error) => return fail(&error),
    };
    let key_path = argument(args, "--key").map_or_else(
        || support_channel::keys_dir().join("sign.key"),
        PathBuf::from,
    );
    let seed = match std::fs::read_to_string(&key_path) {
        Ok(seed) => seed.trim().to_owned(),
        Err(error) => {
            return fail(&format!(
                "lecture de {} impossible : {error}",
                key_path.display()
            ));
        }
    };
    let params = match argument(args, "--params") {
        None => None,
        Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) if value.is_object() => Some(value),
            Ok(_) => {
                eprintln!("--params doit etre un objet JSON");
                return 2;
            }
            Err(error) => {
                eprintln!("--params illisible : {error}");
                return 2;
            }
        },
    };
    let now = time::OffsetDateTime::now_utc();
    let issued_at = now.unix_timestamp();
    let expires_at = (now + ttl).unix_timestamp();
    let mut command = support_core::SignedCommand {
        id: random_hex(16),
        action,
        issued_at,
        expires_at,
        nonce: random_hex(16),
        params,
        signature: String::new(),
    };
    let message = command.canonical_message(&install);
    command.signature = match support_core::sign_message(&seed, &message) {
        Ok(signature) => signature,
        Err(error) => return fail(&error.to_string()),
    };
    let (endpoint, authorization) = match support_connection(args) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let body = match serde_json::to_string(&command.envelope(&install)) {
        Ok(body) => body,
        Err(error) => return fail(&format!("commande illisible : {error}")),
    };
    let headers = std::collections::BTreeMap::from([
        ("Authorization".to_owned(), authorization.clone()),
        (
            "User-Agent".to_owned(),
            format!("checkmate-watcher/{}", checkmate_core::VERSION),
        ),
    ]);
    let url = format!("{}/commands", endpoint.trim_end_matches('/'));
    match Http::default_client().post_json(&url, &body, &headers) {
        Ok(status) if (200..300).contains(&status) => {
            println!("commande {} enfilee ({status})", command.id);
            0
        }
        Ok(status) => fail(&format!("commande refusee : statut {status}")),
        Err(error) => fail(&format!("envoi impossible : {error}")),
    }
}

/// Endpoint et en-tete d'authentification du tableau de bord.
fn support_connection(args: &[String]) -> Result<(String, String), i32> {
    let endpoint = argument(args, "--endpoint")
        .or_else(|| environment("CHECKMATE_SUPPORT_ENDPOINT"))
        .unwrap_or_else(|| {
            load_config(args, false).map_or_else(
                |_| config::DEFAULT_SUPPORT_ENDPOINT.to_owned(),
                |config| config.support.endpoint,
            )
        });
    let Some(user) = argument(args, "--user").or_else(|| environment("CHECKMATE_SUPPORT_USER"))
    else {
        eprintln!("--user ou CHECKMATE_SUPPORT_USER est obligatoire");
        return Err(2);
    };
    let password = if let Some(password) = environment("CHECKMATE_SUPPORT_PASSWORD") {
        password
    } else {
        let Some(path) = argument(args, "--password-file") else {
            eprintln!("CHECKMATE_SUPPORT_PASSWORD ou --password-file est obligatoire");
            return Err(2);
        };
        match std::fs::read_to_string(&path) {
            Ok(password) => password.trim().to_owned(),
            Err(error) => {
                return Err(fail(&format!("lecture de {path} impossible : {error}")));
            }
        }
    };
    if password.is_empty() {
        eprintln!("mot de passe d'assistance vide");
        return Err(2);
    }
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    Ok((endpoint, format!("Basic {credentials}")))
}

fn support_ui_command(args: &[String]) -> i32 {
    let (endpoint, authorization) = match support_connection(args) {
        Ok(value) => value,
        Err(code) => return code,
    };
    match support_ui::run(support_ui::Options {
        endpoint,
        authorization,
    }) {
        Ok(()) => 0,
        Err(error) => fail(&error),
    }
}

fn support_decrypt(args: &[String]) -> i32 {
    let Some(input) = args.first().filter(|value| !value.starts_with("--")) else {
        eprintln!(
            "usage : checkmate support decrypt <fichier> [--key <fichier>] [--output <fichier>]"
        );
        return 2;
    };
    let key_path = argument(args, "--key").map_or_else(
        || support_channel::keys_dir().join("log.key"),
        PathBuf::from,
    );
    let seed = match std::fs::read_to_string(&key_path) {
        Ok(seed) => seed.trim().to_owned(),
        Err(error) => {
            return fail(&format!(
                "lecture de {} impossible : {error}",
                key_path.display()
            ));
        }
    };
    let envelope = match std::fs::read(input) {
        Ok(envelope) => envelope,
        Err(error) => return fail(&format!("lecture de {input} impossible : {error}")),
    };
    let plaintext = match support_core::decrypt_log(&seed, &envelope) {
        Ok(plaintext) => plaintext,
        Err(error) => return fail(&error.to_string()),
    };
    let output = argument(args, "--output").map_or_else(
        || {
            let path = PathBuf::from(input);
            path.with_extension("zip")
        },
        PathBuf::from,
    );
    if let Err(error) = write_private(&output, &plaintext) {
        return fail(&format!(
            "ecriture de {} impossible : {error}",
            output.display()
        ));
    }
    println!("{}", output.display());
    0
}

/// Analyse une duree `30m`, `1h` ou `3600s`, plafonnee a 24 h.
fn parse_ttl(text: &str) -> Result<time::Duration, String> {
    let text = text.trim();
    let (value, unit) = text.split_at(text.len().saturating_sub(1));
    let seconds = value
        .parse::<i64>()
        .map_err(|_| format!("duree invalide : {text}"))?;
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("duree invalide : {text}")),
    };
    let total = seconds
        .checked_mul(multiplier)
        .ok_or_else(|| format!("duree invalide : {text}"))?;
    if total <= 0 || total > support_core::MAX_COMMAND_TTL_SECONDS {
        return Err(format!("duree hors bornes (24 h maximum) : {text}"));
    }
    Ok(time::Duration::seconds(total))
}

fn random_hex(bytes: usize) -> String {
    use rand::Rng;
    use std::fmt::Write;
    let mut buffer = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    let mut output = String::with_capacity(bytes * 2);
    for byte in buffer {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    Ok(())
}

fn restrict_directory(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn credentials_command(args: &[String]) -> i32 {
    let service =
        argument(args, "--service").unwrap_or_else(|| credentials::DEFAULT_SERVICE.to_owned());
    let username = argument(args, "--username").unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("status") => {
            println!("trousseau: {}", credentials::keyring_available());
            0
        }
        Some("set") => {
            let password = std::env::var("CHECKMATE_PASSWORD").unwrap_or_default();
            if username.is_empty() || password.is_empty() {
                eprintln!("CHECKMATE_PASSWORD et --username sont obligatoires");
                return 2;
            }
            if credentials::set_password(&service, &username, &password) {
                0
            } else {
                fail("écriture du mot de passe impossible")
            }
        }
        Some("delete") => {
            if credentials::delete_password(&service, &username) {
                0
            } else {
                fail("suppression du mot de passe impossible")
            }
        }
        _ => {
            eprintln!("usage : checkmate credentials status|set|delete");
            2
        }
    }
}

fn fail(message: &str) -> i32 {
    eprintln!("erreur : {message}");
    1
}

#[cfg(test)]
mod tests {
    use super::{parse_ttl, support_decrypt};
    use checkmate_core::support::{self, MAX_COMMAND_TTL_SECONDS};
    use std::fs;

    #[test]
    fn analyse_les_durees_de_vie() {
        assert_eq!(parse_ttl("1h").expect("1h").whole_seconds(), 3600);
        assert_eq!(parse_ttl("30m").expect("30m").whole_seconds(), 1800);
        assert_eq!(parse_ttl("24h").expect("24h").whole_seconds(), 86_400);
    }

    #[test]
    fn refuse_une_duree_hors_bornes() {
        assert!(parse_ttl("25h").is_err());
        assert!(parse_ttl("0h").is_err());
        assert!(parse_ttl("1x").is_err());
        assert!(parse_ttl("").is_err());
        assert_eq!(MAX_COMMAND_TTL_SECONDS, 86_400);
    }

    #[test]
    fn dechiffre_une_enveloppe_avec_la_cle_locale() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-support-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("dossier");
        let (private, public) = support::generate_log_key();
        let key = directory.join("log.key");
        fs::write(&key, format!("{private}\n")).expect("cle");
        let plaintext = b"archive de support";
        let envelope = support::encrypt_log(&public, plaintext).expect("chiffrement");
        let input = directory.join("journal.ckme");
        fs::write(&input, envelope).expect("enveloppe");
        let output = directory.join("journal.zip");
        let code = support_decrypt(&[
            input.display().to_string(),
            "--key".to_owned(),
            key.display().to_string(),
            "--output".to_owned(),
            output.display().to_string(),
        ]);
        assert_eq!(code, 0);
        assert_eq!(fs::read(output).expect("sortie"), plaintext);
        let _ = fs::remove_dir_all(&directory);
    }
}
