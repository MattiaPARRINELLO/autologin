//! Echantillons d'encre pendant un rejeu qui efface le canvas.
//!
//! `CHECKMATE_CHROMIUM_TEST=1` active le test ; `CHECKMATE_CHROMIUM_PATH`
//! impose le binaire, sinon `chromium` du `PATH`. L'emulateur sert un canvas
//! qui vide son trace au milieu du rejeu, pour verifier que `diagnostic.json`
//! montre l'encre monter, redescendre puis remonter.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use checkmate_browser::sign::{self, SignOptions};
use checkmate_core::config::{self, Config, DefaultPaths};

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
    let mut child = Command::new("python3")
        .args([
            "../../../emulator/server.py",
            "--port",
            "0",
            "--variant",
            variant,
        ])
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

fn config(base: &str, directory: &std::path::Path, executable: &std::path::Path) -> Config {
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

fn write_signature(path: &std::path::Path) {
    // Soixante points en sinusoide : assez pour tomber sur l'effacement du
    // milieu et pour couvrir toute la largeur du canvas.
    let mut points = Vec::new();
    for index in 0..60 {
        let x = f64::from(index) * 20.0;
        let y = 500.0 + 400.0 * (f64::from(index) * 0.25).sin();
        let kind = match index {
            0 => "start",
            59 => "end",
            _ => "move",
        };
        points.push(serde_json::json!({"x": x, "y": y, "type": kind}));
    }
    std::fs::write(path, serde_json::to_vec(&points).expect("json")).expect("signature");
}

fn open_attendance(base: &str) {
    let agent: ureq::Agent = ureq::Agent::config_builder().build().into();
    agent
        .post(&format!("{base}/api/attendance/open"))
        .send_empty()
        .expect("ouverture");
}

fn read_diagnostic(directory: &std::path::Path) -> serde_json::Value {
    // Les tentatives sont horodatees : la derniere est celle qui a abouti.
    let mut attempts: Vec<PathBuf> = std::fs::read_dir(directory)
        .expect("diagnostics")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    attempts.sort();
    let attempt = attempts.pop().expect("tentative");
    let text = std::fs::read_to_string(attempt.join("diagnostic.json")).expect("json");
    serde_json::from_str(&text).expect("diagnostic")
}

fn count(sample: &serde_json::Value) -> u64 {
    sample["count"].as_u64().expect("pixels")
}

#[tokio::test]
async fn echantillonne_l_encre_qui_redescend() {
    let Some(executable) = executable() else {
        return;
    };
    let emulator = start_emulator("canvas-clears-midway");
    open_attendance(&emulator.base);
    let directory = std::env::temp_dir().join(format!("checkmate-samples-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("dossier");
    let config = config(&emulator.base, &directory, &executable);
    write_signature(&config.signature.file);
    let options = SignOptions {
        config,
        chromium_root: directory.join("chromium"),
        diagnostics_dir: directory.join("diagnostics"),
        session_cookie: None,
        observer: None,
    };
    let outcome = sign::sign(&options).await.expect("signature");
    assert!(outcome.signed(), "resultat : {outcome:?}");

    let diagnostic = read_diagnostic(&options.diagnostics_dir);
    let samples = diagnostic["samples"].as_array().expect("samples");
    assert!(!samples.is_empty(), "aucun echantillon");
    assert!(
        samples.len() <= 20,
        "trop d'echantillons : {}",
        samples.len()
    );

    // Un echantillon au moins tous les dix points.
    let points: Vec<u64> = samples
        .iter()
        .map(|sample| sample["point"].as_u64().expect("point"))
        .collect();
    for pair in points.windows(2) {
        assert!(pair[1] - pair[0] <= 10, "ecart trop grand : {pair:?}");
    }

    // Chaque echantillon porte la progression, les pixels, l'emprise et la
    // longueur du champ cache du site.
    for sample in samples {
        assert!(sample["progress"].is_number(), "progression absente");
        assert!(sample["width"].is_number(), "emprise absente");
        assert!(sample["height"].is_number(), "emprise absente");
        assert!(
            sample["siteLength"].is_number(),
            "longueur du champ absente"
        );
    }

    // L'encre monte, redescend quand le canvas est efface, puis remonte.
    let peak = count(&samples[1]);
    let cleared = samples
        .iter()
        .position(|sample| count(sample) == 0)
        .expect("effacement non observe");
    assert!(peak > 0, "encre absente avant l'effacement");
    assert!(cleared > 1, "l'effacement doit suivre une montee");
    assert!(
        samples[cleared + 1..]
            .iter()
            .any(|sample| count(sample) > 0),
        "l'encre doit remonter apres l'effacement"
    );

    // L'echantillonnage reste sous dix pour cent du temps de trace, mesure
    // hors echantillonnage.
    let stats = &diagnostic["sampling"];
    let draw = stats["drawMs"].as_u64().expect("duree du trace");
    let sampling = stats["samplingMs"]
        .as_u64()
        .expect("duree d'echantillonnage");
    assert!(draw > 0, "duree du trace nulle");
    assert!(
        sampling <= draw,
        "durees incoherentes : {sampling} ms d'echantillonnage pour {draw} ms de trace"
    );
    let work = draw - sampling;
    assert!(
        sampling * 10 <= work,
        "echantillonnage trop long : {sampling} ms pour {work} ms de trace hors echantillonnage"
    );

    let _ = std::fs::remove_dir_all(&directory);
}
