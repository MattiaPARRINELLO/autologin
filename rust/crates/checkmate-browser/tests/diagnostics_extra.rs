//! Diagnostics d'entree et de console pendant la signature.
//!
//! `CHECKMATE_CHROMIUM_TEST=1` active ces tests, comme `sign_emulator.rs`.
//! L'emulateur est lance avec une variante dediee : `faulty-widget` pour une
//! erreur JavaScript pendant le trace, `trusted-pointer-only` pour obtenir un
//! pointeur CDP physique en plus des evenements DOM rejoues.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use checkmate_browser::sign::{self, SignOptions};
use checkmate_core::config::{self, Config, DefaultPaths};
use serde_json::Value;

struct Emulator {
    child: Child,
    base: String,
}

impl Drop for Emulator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn executable() -> Option<PathBuf> {
    if std::env::var("CHECKMATE_CHROMIUM_TEST").as_deref() != Ok("1") {
        return None;
    }
    if let Ok(path) = std::env::var("CHECKMATE_CHROMIUM_PATH") {
        return Some(PathBuf::from(path));
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join("chromium"))
        .find(|path| path.is_file())
}

fn start_emulator(variant: &str) -> Emulator {
    let mut command = Command::new("python3");
    command.args(["../../../emulator/server.py", "--port", "0"]);
    for name in variant.split(' ') {
        command.args(["--variant", name]);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("emulateur");
    let stdout = child.stdout.take().expect("sortie");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("demarrage");
    let base = line.trim().rsplit(' ').next().expect("adresse").to_owned();
    Emulator { child, base }
}

fn config(base: &str, directory: &Path, executable: &Path) -> Config {
    let mut config = config::default_config(&DefaultPaths::placeholder(), checkmate_core::VERSION);
    base.clone_into(&mut config.cesar.base_url);
    "demo".clone_into(&mut config.cesar.username);
    "demo".clone_into(&mut config.cesar.password);
    config.watcher.profile_dir = directory.join("profile");
    config.watcher.headless = true;
    config.watcher.executable_path = Some(executable.display().to_string());
    config.signature.file = directory.join("signature.json");
    config
}

fn write_signature(path: &Path) {
    let points = serde_json::json!([
        {"x": 0, "y": 0, "type": "start"},
        {"x": 80, "y": 40, "type": "move"},
        {"x": 160, "y": 120, "type": "move"},
        {"x": 240, "y": 60, "type": "end"}
    ]);
    std::fs::write(path, serde_json::to_vec(&points).expect("json")).expect("signature");
}

fn open_attendance(base: &str) {
    let agent: ureq::Agent = ureq::Agent::config_builder().build().into();
    agent
        .post(&format!("{base}/api/attendance/open"))
        .send_empty()
        .expect("ouverture");
}

fn options(base: &str, directory: &Path, executable: &Path) -> SignOptions {
    let config = config(base, directory, executable);
    write_signature(&config.signature.file);
    SignOptions {
        config,
        chromium_root: directory.join("chromium"),
        diagnostics_dir: directory.join("diagnostics"),
        session_cookie: None,
        observer: None,
    }
}

fn latest_diagnostic(directory: &Path) -> Value {
    let mut attempts: Vec<PathBuf> = std::fs::read_dir(directory)
        .expect("diagnostics")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    attempts.sort();
    let attempt = attempts.last().expect("tentative");
    let text = std::fs::read_to_string(attempt.join("diagnostic.json")).expect("diagnostic");
    serde_json::from_str(&text).expect("json")
}

#[tokio::test]
async fn capture_les_erreurs_quand_la_signature_echoue() {
    let Some(executable) = executable() else {
        return;
    };
    let emulator = start_emulator("faulty-widget trusted-pointer-only");
    open_attendance(&emulator.base);
    let directory = std::env::temp_dir().join(format!(
        "checkmate-diagnostics-errors-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("dossier");
    let options = options(&emulator.base, &directory, &executable);
    let outcome = sign::sign(&options).await;
    assert!(
        outcome.is_err(),
        "le widget casse doit faire echouer la signature"
    );

    let diagnostic = latest_diagnostic(&options.diagnostics_dir);
    let capture = &diagnostic["consoleEvents"];
    assert!(
        capture["kept"].as_u64().unwrap_or(0) >= 2,
        "capture : {capture:?}"
    );
    let entries = capture["entries"].as_array().expect("entrees");
    let levels: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["level"].as_str())
        .collect();
    assert!(levels.contains(&"error"), "niveaux : {levels:?}");
    assert!(levels.contains(&"exception"), "niveaux : {levels:?}");
    assert!(
        levels.contains(&"requestfailed"),
        "requete echouee absente : {levels:?}"
    );
    let text = serde_json::to_string(&diagnostic).expect("json");
    assert!(!text.contains("AAAAAAAA"), "data URL non retiree");
    assert!(text.contains("data:<retire>"));
    assert!(text.contains("widget casse pendant le trace"));
    assert!(text.len() as u64 <= checkmate_browser::diagnostics::MAX_FILE_BYTES);
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn distingue_le_rejeu_du_pointeur_physique() {
    let Some(executable) = executable() else {
        return;
    };
    let emulator = start_emulator("trusted-pointer-only");
    open_attendance(&emulator.base);
    let directory = std::env::temp_dir().join(format!(
        "checkmate-diagnostics-inputs-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("dossier");
    let options = options(&emulator.base, &directory, &executable);
    let outcome = sign::sign(&options).await.expect("signature");
    assert!(outcome.signed(), "resultat : {outcome:?}");

    let diagnostic = latest_diagnostic(&options.diagnostics_dir);
    let input = &diagnostic["inputEvents"];
    let total = input["total"].as_u64().expect("total");
    assert!(total > 0, "aucun evenement : {input:?}");
    assert!(total <= input["limit"].as_u64().expect("limite"));
    let events = input["events"].as_array().expect("evenements");
    assert!(!events.is_empty(), "aucun evenement detaille");
    for event in events {
        for field in [
            "kind",
            "at",
            "pointerType",
            "pointerId",
            "isPrimary",
            "firesTouchEvents",
            "coalesced",
            "source",
        ] {
            assert!(
                event.get(field).is_some(),
                "champ absent {field} : {event:?}"
            );
        }
        assert!(event["at"].as_f64().is_some(), "horodatage : {event:?}");
    }
    let sources: Vec<&str> = events
        .iter()
        .filter_map(|event| event["source"].as_str())
        .collect();
    assert!(sources.contains(&"replay"), "sources : {sources:?}");
    assert!(sources.contains(&"physical"), "sources : {sources:?}");
    let physical = events
        .iter()
        .find(|event| event["source"] == "physical")
        .expect("physique");
    assert_eq!(physical["trusted"], true);
    let replay = events
        .iter()
        .find(|event| event["source"] == "replay")
        .expect("rejeu");
    assert_eq!(replay["trusted"], false);
    let gaps = input["largestGaps"].as_array().expect("ecarts");
    assert!(gaps.len() <= checkmate_browser::input_events::MAX_GAPS);
    let types = input["byType"].as_array().expect("types");
    assert!(!types.is_empty(), "aucun type resume");
    let text = serde_json::to_string(&diagnostic).expect("json");
    assert!(text.len() as u64 <= checkmate_browser::diagnostics::MAX_FILE_BYTES);
    assert!(!text.contains("demo"));
    assert!(!text.contains("PHPSESSID"));
    let _ = std::fs::remove_dir_all(&directory);
}
