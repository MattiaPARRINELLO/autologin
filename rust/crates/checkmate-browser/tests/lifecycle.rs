//! Journal de fermeture de la page instrumente contre un vrai Chromium.
//!
//! `CHECKMATE_CHROMIUM_TEST=1` active les tests ; `CHECKMATE_CHROMIUM_PATH`
//! impose le binaire, sinon `chromium` du `PATH`.

use std::path::PathBuf;
use std::time::Duration;

use checkmate_browser::diagnostics::Diagnostics;
use checkmate_browser::error::BrowserError;
use checkmate_browser::launch::{BrowserSession, LaunchOptions};
use checkmate_browser::lifecycle::Lifecycle;
use checkmate_browser::session;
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

const PAGE: &str = "<!doctype html><html><body>
<div id=\"pad\"><canvas id=\"signature-pad\" width=\"320\" height=\"150\"></canvas></div>
</body></html>";

async fn open(root: &std::path::Path, executable: PathBuf) -> (BrowserSession, Diagnostics) {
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
    diagnostics.save(&canvas, &session.page).await;
    (session, diagnostics)
}

fn attempt(diagnostics: &Diagnostics) -> Value {
    let text = std::fs::read_to_string(diagnostics.attempt_dir().join("diagnostic.json"))
        .expect("diagnostic");
    serde_json::from_str(&text).expect("json")
}

#[tokio::test]
async fn journalise_une_fermeture_exterieure_pendant_la_verification() {
    let Some(executable) = executable() else {
        return;
    };
    let root = directory("lifecycle-externe");
    let (session, diagnostics) = open(&root, executable).await;
    let lifecycle = Lifecycle::attach(
        &session.browser,
        &session.page,
        diagnostics.attempt_dir().to_path_buf(),
    )
    .await;

    let page = session.page.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = page.close().await;
    });

    let result: Result<(), BrowserError> = lifecycle
        .span("verification apres rafraichissement", async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            session::evaluate(&session.page, "function() { return true; }", Vec::new())
                .await
                .map(|_| ())
        })
        .await;
    assert!(
        result.is_err(),
        "une page fermee doit faire echouer la verification"
    );

    lifecycle.finish().await;
    session.close().await;

    let payload = attempt(&diagnostics);
    let life = &payload["lifecycle"];
    assert_eq!(life["cause"], "exterieure", "lifecycle : {life}");
    assert_eq!(life["pageClosed"], true);
    assert_eq!(life["appCloseRequested"], false);
    assert_eq!(life["closureCall"], "verification apres rafraichissement");
    let closes = life["closes"].as_array().expect("fermetures");
    let page_close = closes
        .iter()
        .find(|event| event["kind"] == "page")
        .unwrap_or_else(|| panic!("fermeture de page absente : {closes:?}"));
    assert_eq!(page_close["cause"], "exterieure");
    assert_eq!(
        page_close["inFlight"],
        "verification apres rafraichissement"
    );
    assert!(page_close["at"].as_i64().unwrap_or(0) > 0);
    assert!(page_close["elapsedMs"].as_u64().is_some());
    assert!(
        diagnostics.attempt_dir().join("lifecycle.json").is_file(),
        "lifecycle.json absent"
    );
    let text = std::fs::read_to_string(diagnostics.attempt_dir().join("diagnostic.json"))
        .expect("diagnostic");
    assert!(!text.contains("PHPSESSID"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn distingue_une_fermeture_demandee_par_l_application() {
    let Some(executable) = executable() else {
        return;
    };
    let root = directory("lifecycle-application");
    let (session, diagnostics) = open(&root, executable).await;
    let lifecycle = Lifecycle::attach(
        &session.browser,
        &session.page,
        diagnostics.attempt_dir().to_path_buf(),
    )
    .await;

    lifecycle
        .span("bascule visible (overlay)", async {
            Ok::<(), BrowserError>(())
        })
        .await
        .expect("bascule visible");
    lifecycle
        .span("verification apres rafraichissement", async {
            Ok::<(), BrowserError>(())
        })
        .await
        .expect("verification");
    lifecycle.app_close();
    session.close().await;
    lifecycle.finish().await;

    let payload = attempt(&diagnostics);
    let life = &payload["lifecycle"];
    assert_eq!(life["cause"], "application", "lifecycle : {life}");
    assert_eq!(life["appCloseRequested"], true);
    let closes = life["closes"].as_array().expect("fermetures");
    assert!(
        closes
            .iter()
            .any(|event| event["kind"] == "navigateur" && event["cause"] == "application"),
        "fermeture applicative absente : {closes:?}"
    );
    let spans = life["spans"].as_array().expect("appels");
    let visible = spans
        .iter()
        .find(|span| span["name"] == "bascule visible (overlay)")
        .unwrap_or_else(|| panic!("bascule visible absente : {spans:?}"));
    assert_eq!(visible["outcome"], "ok");
    assert!(visible["startedAt"].as_i64().unwrap_or(0) > 0);
    assert!(visible["endedAt"].as_i64().unwrap_or(0) >= visible["startedAt"].as_i64().unwrap_or(1));
    let _ = std::fs::remove_dir_all(&root);
}
