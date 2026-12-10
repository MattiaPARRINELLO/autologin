//! Vie du canvas instrumentee contre un vrai Chromium.
//!
//! `CHECKMATE_CHROMIUM_TEST=1` active le test ; `CHECKMATE_CHROMIUM_PATH`
//! impose le binaire, sinon `chromium` du `PATH`.

use std::path::PathBuf;

use checkmate_browser::diagnostics::Diagnostics;
use checkmate_browser::launch::{BrowserSession, LaunchOptions};
use checkmate_browser::{canvas_lifecycle, session};
use serde_json::Value;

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

fn directory(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("checkmate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("dossier");
    path
}

fn attempt_json(parent: &std::path::Path) -> Value {
    let attempt = std::fs::read_dir(parent)
        .expect("diagnostics")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .expect("tentative");
    let text = std::fs::read_to_string(attempt.join("diagnostic.json")).expect("diagnostic");
    serde_json::from_str(&text).expect("json")
}

const PAGE: &str = "<!doctype html><html><body>
<div id=\"pad\"><canvas id=\"signature-pad\" width=\"320\" height=\"150\"></canvas></div>
</body></html>";

#[tokio::test]
async fn releve_un_canvas_remplace_pendant_le_trace() {
    let Some(executable) = executable() else {
        return;
    };
    let root = directory("canvas-lifecycle");
    let session = BrowserSession::open(&LaunchOptions {
        executable,
        profile_dir: root.join("profile"),
        headless: true,
    })
    .await
    .expect("navigateur");
    session.page.set_content(PAGE).await.expect("page");
    let canvas = session
        .page
        .find_element("#signature-pad")
        .await
        .expect("canvas");
    let mut diagnostics = Diagnostics::new(&root.join("diagnostics"));
    diagnostics.begin(&canvas).await;
    canvas_lifecycle::begin(&canvas, "#signature-pad").await;

    session::evaluate(
        &session.page,
        "function() {
          const context = document.getElementById('signature-pad').getContext('2d');
          context.clearRect(0, 0, 320, 150);
          context.fillRect(10, 10, 4, 4);
          return true;
        }",
        Vec::new(),
    )
    .await
    .expect("appels du contexte");
    canvas_lifecycle::sample(&session.page, "milieu").await;
    session::evaluate(
        &session.page,
        "function() {
          const previous = document.getElementById('signature-pad');
          const fresh = document.createElement('canvas');
          fresh.id = 'signature-pad';
          fresh.width = 320;
          fresh.height = 150;
          previous.parentNode.replaceChild(fresh, previous);
          return true;
        }",
        Vec::new(),
    )
    .await
    .expect("remplacement");
    canvas_lifecycle::sample(&session.page, "apres remplacement").await;

    let life = canvas_lifecycle::finish(&session.page).await;
    diagnostics.record("canvasLife", life);
    diagnostics.save(&canvas, &session.page).await;
    session.close().await;

    let payload = attempt_json(&root.join("diagnostics"));
    let life = &payload["canvasLife"];
    assert_eq!(life["replacements"], 1, "canvasLife : {life}");
    assert_eq!(life["replaced"], true);
    assert_eq!(life["removed"], true);
    assert_eq!(life["ended"], true);
    assert!(life["counts"]["clearRect"].as_u64().unwrap_or(0) >= 1);
    assert!(life["counts"]["fillRect"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(life["counts"]["drawImage"].as_u64().unwrap_or(0), 0);
    assert!(life["fullClears"].as_u64().unwrap_or(0) >= 1);
    let samples = life["samples"].as_array().expect("releves");
    assert!(samples.len() >= 3, "releves : {samples:?}");
    assert!(samples.iter().any(|sample| sample["reason"] == "debut"));
    assert!(samples.iter().any(|sample| sample["reason"] == "fin"));
    let mutations = life["mutations"].as_array().expect("mutations");
    assert!(
        mutations
            .iter()
            .any(|mutation| mutation["canvasRemoved"] == true),
        "mutations : {mutations:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn releve_les_dimensions_au_debut_au_milieu_et_a_la_fin() {
    let Some(executable) = executable() else {
        return;
    };
    let root = directory("canvas-sizes");
    let session = BrowserSession::open(&LaunchOptions {
        executable,
        profile_dir: root.join("profile"),
        headless: true,
    })
    .await
    .expect("navigateur");
    session.page.set_content(PAGE).await.expect("page");
    let canvas = session
        .page
        .find_element("#signature-pad")
        .await
        .expect("canvas");
    canvas_lifecycle::begin(&canvas, "#signature-pad").await;
    canvas_lifecycle::sample(&session.page, "milieu").await;
    session::evaluate(
        &session.page,
        "function() {
          const canvas = document.getElementById('signature-pad');
          canvas.width = 160;
          canvas.height = 75;
          return true;
        }",
        Vec::new(),
    )
    .await
    .expect("redimensionnement");
    let life = canvas_lifecycle::finish(&session.page).await;
    session.close().await;

    assert_eq!(life["width"], 320);
    assert_eq!(life["height"], 150);
    assert_eq!(life["currentWidth"], 160);
    assert_eq!(life["currentHeight"], 75);
    let samples = life["samples"].as_array().expect("releves");
    assert!(samples.iter().any(|sample| sample["width"] == 160));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sample_sans_canvas_ne_casse_rien() {
    if executable().is_none() {
        return;
    }
    let Some(executable) = executable() else {
        return;
    };
    let root = directory("canvas-empty");
    let session = BrowserSession::open(&LaunchOptions {
        executable,
        profile_dir: root.join("profile"),
        headless: true,
    })
    .await
    .expect("navigateur");
    session
        .page
        .set_content("<p>sans canvas</p>")
        .await
        .expect("page");
    let life = canvas_lifecycle::finish(&session.page).await;
    assert!(life.is_null());
    let _ = session::evaluate(&session.page, "function() { return true; }", Vec::new()).await;
    canvas_lifecycle::sample(&session.page, "inutile").await;
    session.close().await;
    let _ = std::fs::remove_dir_all(&root);
}
