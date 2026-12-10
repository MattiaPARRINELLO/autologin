//! Orchestration de la signature CESAR, sans Python.
//!
//! Port de `CesarSession.open`, `login`, `check`/`_sign` et des garde-fous de
//! `sign`: connexion si necessaire, bouton, canvas, overlay, trace, mesure
//! d'encre, confirmation et verification par rafraichissement. Le navigateur
//! est toujours ferme, y compris sur erreur.

use std::path::PathBuf;
use std::time::Duration;

use checkmate_core::config::Config;
use checkmate_core::setup::SignaturePoint;
use checkmate_core::signature;
use chromiumoxide::element::Element;
use chromiumoxide::page::Page;
use serde_json::json;

use crate::canvas_lifecycle;
use crate::confirm;
use crate::console_capture::ConsoleCapture;
use crate::diagnostics::Diagnostics;
use crate::download;
use crate::error::{BrowserError, SignError, is_closed};
use crate::input_events;
use crate::launch::{BrowserSession, LaunchOptions};
use crate::lifecycle::Lifecycle;
use crate::overlay;
use crate::session;
use crate::trace;

/// Delai d'apparition du canvas apres le clic.
/// Delai d'apparition du canvas apres le clic.
///
/// Les modales animees peuvent mettre plus de vingt secondes sur une machine
/// chargee ; trente secondes evitent un faux echec sans masquer une vraie panne.
pub const CANVAS_TIMEOUT: Duration = Duration::from_secs(30);
/// Delai d'apparition du bouton de confirmation.
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(15);
/// Delai de confirmation apres le clic.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
/// Delai accorde au premier clic avant de le rejouer une fois.
pub const CONFIRM_RETRY_DELAY: Duration = Duration::from_secs(3);
/// Delai avant de rafraichir pour verifier la signature.
pub const RELOAD_VERIFY_DELAY: Duration = Duration::from_secs(1);
/// Delai de connexion après navigation.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
/// Delai d'apparition du conteneur de calendrier.
pub const CALENDAR_TIMEOUT: Duration = Duration::from_secs(10);
/// Stabilisation apres le conteneur, avant de conclure a l'absence du bouton.
pub const CALENDAR_SETTLE: Duration = Duration::from_secs(1);

/// Selecteurs qui prouvent que la page CESAR est utilisable.
const READY_SELECTORS: [&str; 2] = [".toastui-calendar-day-view", "div.toastui-calendar-layout"];

/// Reglages fournis par le moteur.
#[derive(Debug, Clone)]
pub struct SignOptions {
    /// Configuration complete, selecteurs distants deja fusionnes.
    pub config: Config,
    /// Dossier racine des telechargements Chromium.
    pub chromium_root: PathBuf,
    /// Dossier des diagnostics de signature.
    pub diagnostics_dir: PathBuf,
    /// Valeur de `PHPSESSID` issue de la detection HTTP, jamais journalisee.
    pub session_cookie: Option<String>,
}

/// Resultat rendu au moteur.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub status: String,
    pub confirmation: Option<String>,
    pub message: Option<String>,
    pub label: Option<String>,
}

impl Outcome {
    /// La presence a ete enregistree.
    #[must_use]
    pub fn signed(&self) -> bool {
        self.status == "signed"
    }

    /// Aucun emargement n'etait visible.
    #[must_use]
    pub fn no_signal(&self) -> bool {
        self.status == "no_signal"
    }

    fn signed_with(confirmation: String) -> Self {
        Self {
            status: "signed".to_owned(),
            confirmation: Some(confirmation),
            message: None,
            label: None,
        }
    }

    fn absent() -> Self {
        Self {
            status: "no_signal".to_owned(),
            confirmation: None,
            message: None,
            label: None,
        }
    }
}

/// Echec interne avec l'information « clic de confirmation deja envoye ».
struct Failure {
    error: SignError,
    after_confirmation: bool,
}

/// Signature complete, avec une seule nouvelle tentative si le navigateur est
/// ferme avant le clic de confirmation.
pub async fn sign(options: &SignOptions) -> Result<Outcome, SignError> {
    let points =
        signature::load(&options.config.signature.file).map_err(|error| SignError::new(error.0))?;
    let executable = executable(options).await?;
    let mut retried = false;
    loop {
        match attempt(options, &executable, &points).await {
            Ok(outcome) => return Ok(outcome),
            Err(failure) if !failure.after_confirmation && !retried => {
                retried = true;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(failure) => return Err(failure.error),
        }
    }
}

async fn executable(options: &SignOptions) -> Result<PathBuf, SignError> {
    if let Some(configured) = &options.config.watcher.executable_path {
        let path = PathBuf::from(configured);
        if path.is_file() {
            return Ok(path);
        }
        return Err(SignError::new(format!(
            "executable_path introuvable : {}",
            path.display()
        )));
    }
    let root = options.chromium_root.clone();
    tokio::task::spawn_blocking(move || download::ensure(&root))
        .await
        .map_err(|error| {
            SignError::new(format!("installation du navigateur interrompue : {error}"))
        })?
        .map_err(|error| SignError::new(error.0))
}

async fn attempt(
    options: &SignOptions,
    executable: &std::path::Path,
    points: &[SignaturePoint],
) -> Result<Outcome, Failure> {
    let mut after_confirmation = false;
    let result = attempt_inner(options, executable, points, &mut after_confirmation).await;
    result.map_err(|error| Failure {
        error: SignError::from_browser(&error),
        after_confirmation,
    })
}

async fn attempt_inner(
    options: &SignOptions,
    executable: &std::path::Path,
    points: &[SignaturePoint],
    after_confirmation: &mut bool,
) -> Result<Outcome, BrowserError> {
    let session = BrowserSession::open(&LaunchOptions {
        executable: executable.to_path_buf(),
        profile_dir: options.config.watcher.profile_dir.clone(),
        headless: options.config.watcher.headless,
    })
    .await?;
    let mut diagnostics = Diagnostics::new(&options.diagnostics_dir);
    let lifecycle = Lifecycle::attach(
        &session.browser,
        &session.page,
        diagnostics.attempt_dir().to_path_buf(),
    )
    .await;
    let result = run_session(
        &session,
        options,
        points,
        after_confirmation,
        &mut diagnostics,
        &lifecycle,
    )
    .await;
    lifecycle.app_close();
    session.close().await;
    lifecycle.finish().await;
    result
}

async fn run_session(
    session: &BrowserSession,
    options: &SignOptions,
    points: &[SignaturePoint],
    after_confirmation: &mut bool,
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
) -> Result<Outcome, BrowserError> {
    let page = &session.page;
    if let Some(cookie) = &options.session_cookie {
        session::set_session_cookie(page, &options.config.cesar.base_url, cookie).await?;
    }
    open_dashboard(session, options).await?;
    if login_required(page, options).await? {
        login(session, options).await?;
        open_dashboard(session, options).await?;
    }
    // Le calendrier est interactif avant d'avoir rendu les donnees du creneau :
    // attendre son conteneur evite de conclure a tort que le bouton est absent.
    let calendar: Vec<String> = READY_SELECTORS
        .iter()
        .map(|selector| (*selector).to_owned())
        .collect();
    let _ = session::wait_visible(page, &calendar, CALENDAR_TIMEOUT).await;
    tokio::time::sleep(CALENDAR_SETTLE).await;
    let buttons = &options.config.selectors.attendance_button;
    let Ok(selector) = session::wait_visible(page, buttons, session::FIND_TIMEOUT).await else {
        return Ok(Outcome::absent());
    };
    let button = page
        .find_element(selector)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    button
        .click()
        .await
        .map_err(|error| BrowserError::new(format!("clic d'emargement refuse : {error}")))?;
    sign_canvas(
        session,
        options,
        points,
        after_confirmation,
        diagnostics,
        lifecycle,
    )
    .await
}

async fn open_dashboard(
    session: &BrowserSession,
    options: &SignOptions,
) -> Result<(), BrowserError> {
    let page = &session.page;
    session::navigate(page, &options.config.cesar.dashboard_url()).await?;
    let mut ready: Vec<String> = READY_SELECTORS
        .iter()
        .map(|selector| (*selector).to_owned())
        .collect();
    ready.extend(options.config.selectors.attendance_button.iter().cloned());
    ready.extend(options.config.selectors.login_username.iter().cloned());
    let _ = session::wait_visible(page, &ready, Duration::from_secs(6)).await;
    Ok(())
}

async fn login_required(page: &Page, options: &SignOptions) -> Result<bool, BrowserError> {
    if session::current_url(page)
        .await
        .contains(&options.config.cesar.login_path)
    {
        return Ok(true);
    }
    let user = session::first_visible(page, &options.config.selectors.login_username).await?;
    let password = session::first_visible(page, &options.config.selectors.login_password).await?;
    Ok(user.is_some() && password.is_some())
}

async fn login(session: &BrowserSession, options: &SignOptions) -> Result<(), BrowserError> {
    let page = &session.page;
    session::navigate(page, &options.config.cesar.login_url()).await?;
    let current = session::current_url(page).await;
    if !same_origin(&current, &options.config.cesar.base_url) {
        let origin = origin_text(&current).unwrap_or_else(|| "origine inconnue".to_owned());
        return Err(BrowserError::new(format!(
            "page de connexion hors origine CESAR refusee ({origin})"
        )));
    }
    let user = session::wait_visible(
        page,
        &options.config.selectors.login_username,
        LOGIN_TIMEOUT,
    )
    .await?;
    let password = session::wait_visible(
        page,
        &options.config.selectors.login_password,
        LOGIN_TIMEOUT,
    )
    .await?;
    fill(
        page,
        &user,
        &options.config.cesar.username,
        &options.config.cesar.base_url,
    )
    .await?;
    fill(
        page,
        &password,
        &options.config.cesar.password,
        &options.config.cesar.base_url,
    )
    .await?;
    let submit =
        session::wait_visible(page, &options.config.selectors.login_submit, LOGIN_TIMEOUT).await?;
    page.find_element(submit)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?
        .click()
        .await
        .map_err(|error| BrowserError::new(format!("bouton de connexion refusé : {error}")))?;
    session::wait_url_not(
        page,
        &options.config.cesar.login_path,
        session::NAVIGATION_TIMEOUT,
    )
    .await
}

async fn fill(
    page: &Page,
    selector: &str,
    value: &str,
    base_url: &str,
) -> Result<(), BrowserError> {
    let element = page
        .find_element(selector)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    element
        .click()
        .await
        .map_err(|error| BrowserError::new(format!("champ de connexion refusé : {error}")))?;
    let origin =
        origin_text(base_url).ok_or_else(|| BrowserError::new("origine CESAR invalide"))?;
    let filled = session::evaluate(
        page,
        FILL_JS,
        vec![json!(selector), json!(value), json!(origin)],
    )
    .await?;
    if filled.as_bool() != Some(true) {
        return Err(BrowserError::new("saisie du champ impossible"));
    }
    Ok(())
}

/// Remplace la valeur du champ sans passer par la table de clavier US.
///
/// La verification d'origine est faite dans la meme evaluation que l'ecriture :
/// une redirection survenue entre-temps ne peut pas recevoir le mot de passe.
const FILL_JS: &str = "function(selector, value, expected) {
  if (location.origin !== expected) return false;
  const element = document.querySelector(selector);
  if (!element) return false;
  element.focus();
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  setter.call(element, value);
  element.dispatchEvent(new Event('input', { bubbles: true }));
  element.dispatchEvent(new Event('change', { bubbles: true }));
  return element.value === value;
}";

/// Origine normalisee, sans chemin, requete ni fragment.
fn origin_text(url: &str) -> Option<String> {
    let (scheme, host, port) = origin_parts(url)?;
    let default =
        (scheme == "https" && port == Some(443)) || (scheme == "http" && port == Some(80));
    match port {
        Some(port) if !default => Some(format!("{scheme}://{host}:{port}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

/// Compare le schema, l'hote et le port de deux URL absolues.
fn same_origin(left: &str, right: &str) -> bool {
    origin_parts(left) == origin_parts(right)
}

fn origin_parts(url: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "https" => Some(443),
        "http" => Some(80),
        _ => return None,
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, value)) if value.chars().all(|c| c.is_ascii_digit()) && !value.is_empty() => {
            (host, value.parse::<u16>().ok().or(default_port))
        }
        _ => (authority, default_port),
    };
    Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), port))
}

async fn sign_canvas(
    session: &BrowserSession,
    options: &SignOptions,
    points: &[SignaturePoint],
    after_confirmation: &mut bool,
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
) -> Result<Outcome, BrowserError> {
    let page = &session.page;
    let selector = lifecycle
        .span(
            "attente du canvas",
            session::wait_visible(
                page,
                &options.config.selectors.signature_canvas,
                CANVAS_TIMEOUT,
            ),
        )
        .await?;
    let canvas = page
        .find_element(selector.clone())
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    let _ = canvas.scroll_into_view().await;
    let frame = lifecycle
        .span(
            "mesure du canvas stable",
            trace::stable_box(&canvas, Duration::from_secs(2)),
        )
        .await?
        .ok_or_else(|| BrowserError::new("canvas de signature sans dimensions"))?;
    if frame.width <= 0.0 || frame.height <= 0.0 {
        return Err(BrowserError::new("canvas de signature sans dimensions"));
    }
    diagnostics.begin(&canvas).await;
    input_events::install(&canvas).await;
    let capture = ConsoleCapture::start(page).await;
    canvas_lifecycle::begin(&canvas, &selector).await;
    // Le trace est garde pour etre rendu apres la sauvegarde : un trace refuse
    // doit quand meme laisser son diagnostic et sa vie de canvas.
    let drawn = lifecycle
        .span(
            "trace",
            draw_signature(
                session,
                &canvas,
                &frame,
                options,
                points,
                diagnostics,
                lifecycle,
                after_confirmation,
            ),
        )
        .await;
    let canvas_life = canvas_lifecycle::finish(page).await;
    diagnostics.record("canvasLife", canvas_life);
    diagnostics.set_section("inputEvents", input_events::collect(&canvas).await);
    diagnostics.set_section("consoleEvents", capture.finish(page).await);
    lifecycle
        .track("sauvegarde des diagnostics", async {
            diagnostics.save(&canvas, page).await;
        })
        .await;
    drawn?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let previous = lifecycle
        .span(
            "lecture de la confirmation precedente",
            confirm::confirmation_text(page, &options.config.selectors.confirmation),
        )
        .await?;
    let save_selector = lifecycle
        .span(
            "attente du bouton de confirmation",
            session::wait_visible(page, &options.config.selectors.signature_save, SAVE_TIMEOUT),
        )
        .await?;
    let save = page
        .find_element(save_selector)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    lifecycle
        .span("bascule invisible (retrait overlay)", overlay::remove(page))
        .await?;
    // Une erreur pendant ce clic ne prouve pas que le site n'a rien recu : ne
    // jamais rejouer toute la signature apres l'avoir tente.
    *after_confirmation = true;
    lifecycle
        .span("clic de confirmation", click_save(&save))
        .await?;
    let confirmation = lifecycle
        .span(
            "attente de la confirmation du site",
            confirm_after_click(page, options, &previous),
        )
        .await?;
    if !confirm::is_success(&confirmation) {
        return Err(BrowserError::new(format!(
            "confirmation inattendue du site : {confirmation}"
        )));
    }
    tokio::time::sleep(RELOAD_VERIFY_DELAY).await;
    lifecycle
        .span(
            "verification apres rafraichissement",
            verify_after_reload(page, options),
        )
        .await?;
    Ok(Outcome::signed_with(confirmation))
}

async fn click_save(save: &Element) -> Result<(), BrowserError> {
    save.click()
        .await
        .map_err(|error| BrowserError::new(format!("clic de confirmation refusé : {error}")))?;
    Ok(())
}

/// Attend la confirmation puis rejoue le clic une fois s'il a ete perdu.
///
/// Une modale animee peut deplacer le bouton entre sa mesure et le clic : le
/// site accuse alors la presence sans que le navigateur ne lise le message.
async fn confirm_after_click(
    page: &Page,
    options: &SignOptions,
    previous: &str,
) -> Result<String, BrowserError> {
    let selectors = &options.config.selectors.confirmation;
    let first = confirm::wait_confirmation(page, selectors, previous, CONFIRM_RETRY_DELAY).await;
    if let Ok(text) = first {
        return Ok(text);
    }
    if click_save_again(page, options).await {
        let again =
            confirm::wait_confirmation(page, selectors, previous, CONFIRM_RETRY_DELAY).await;
        if let Ok(text) = again {
            return Ok(text);
        }
    }
    confirm::wait_confirmation(page, selectors, previous, CONFIRM_TIMEOUT).await
}

/// Reclique le bouton s'il est encore affiche, sinon la modale est deja fermee.
async fn click_save_again(page: &Page, options: &SignOptions) -> bool {
    let save = &options.config.selectors.signature_save;
    let Ok(selector) = session::wait_visible(page, save, CONFIRM_RETRY_DELAY).await else {
        return false;
    };
    let Ok(element) = page.find_element(selector).await else {
        return false;
    };
    click_save(&element).await.is_ok()
}

// Le suivi de vie et l'etat de confirmation s'ajoutent aux entrees du trace.
#[allow(clippy::too_many_arguments)]
async fn draw_signature(
    session: &BrowserSession,
    canvas: &Element,
    frame: &chromiumoxide::layout::BoundingBox,
    options: &SignOptions,
    points: &[SignaturePoint],
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
    after_confirmation: &mut bool,
) -> Result<(), BrowserError> {
    lifecycle
        .span("bascule visible (overlay)", overlay::show(canvas))
        .await?;
    let result = draw_checked(
        session,
        canvas,
        frame,
        options,
        points,
        diagnostics,
        lifecycle,
        after_confirmation,
    )
    .await;
    let _ = lifecycle
        .span(
            "bascule invisible (overlay)",
            overlay::remove(&session.page),
        )
        .await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn draw_checked(
    session: &BrowserSession,
    canvas: &Element,
    frame: &chromiumoxide::layout::BoundingBox,
    options: &SignOptions,
    points: &[SignaturePoint],
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
    after_confirmation: &mut bool,
) -> Result<(), BrowserError> {
    let page = &session.page;
    let threshold = options.config.signature.min_coverage;
    let coordinates = signature::fit(
        points,
        frame.width,
        frame.height,
        options.config.signature.padding_ratio,
    );
    let mut reference = trace::extent(&coordinates, frame.width, frame.height);
    lifecycle
        .span("capture de l'encre", trace::snapshot(canvas))
        .await?;
    lifecycle
        .span("trace DOM", trace::draw_dom(canvas, &coordinates))
        .await?;
    record_samples(canvas, diagnostics).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ink = lifecycle
        .span("mesure de l'encre", trace::diff(canvas))
        .await?;
    let coverage = ink.map(|ink| ink.coverage(reference));
    diagnostics.add_step("trace direct", canvas, ink).await;
    diagnostics.set_coverage(coverage);
    if accepted(ink, coverage, threshold) {
        overlay::progress(page, 1.0).await?;
        return Ok(());
    }
    if lifecycle
        .track(
            "attente du canvas cliquable",
            trace::wait_hittable(canvas, Duration::from_secs(3)),
        )
        .await
    {
        let frame = lifecycle
            .span(
                "mesure du canvas stable apres le trace",
                trace::stable_box(canvas, Duration::from_secs(2)),
            )
            .await?
            .unwrap_or_else(|| frame.clone());
        let coordinates = signature::fit(
            points,
            frame.width,
            frame.height,
            options.config.signature.padding_ratio,
        );
        reference = trace::extent(&coordinates, frame.width, frame.height);
        // Le rejeu corrige le trace, mais les echantillons du premier passage
        // restent la reference pour comprendre l'incident : un canvas qui
        // s'efface au milieu ne se reproduit pas forcement au second passage.
        lifecycle
            .span(
                "rejeu souris",
                trace::draw_mouse(page, &frame, &coordinates),
            )
            .await?;
    } else {
        lifecycle
            .span("rejeu DOM", trace::draw_dom(canvas, &coordinates))
            .await?;
        record_samples(canvas, diagnostics).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    canvas_lifecycle::sample(page, "milieu").await;
    let ink = lifecycle
        .span("mesure de l'encre apres le rejeu", trace::diff(canvas))
        .await?;
    let coverage = ink.map(|ink| ink.coverage(reference));
    diagnostics.add_step("rejeu souris", canvas, ink).await;
    diagnostics.set_coverage(coverage);
    overlay::progress(page, 1.0).await?;
    if !accepted(ink, coverage, threshold) {
        // Relancer tout le parcours pourrait signer un autre creneau devenu
        // visible entre-temps, alors que le moteur croit encore traiter le
        // premier. Un trace partiel rend la main pour une decision fraiche.
        *after_confirmation = true;
        return Err(BrowserError::new(rejection(ink, coverage, threshold)));
    }
    Ok(())
}

/// Relit les echantillons d'encre que le trace DOM a consignes.
async fn record_samples(canvas: &Element, diagnostics: &mut Diagnostics) {
    let samples = trace::samples(canvas).await.unwrap_or_default();
    let stats = trace::sampling(canvas).await.ok().flatten();
    diagnostics.set_samples(&samples, stats);
}

/// Vrai si la mesure d'encre ressemble au trace complet de reference.
fn accepted(ink: Option<trace::Ink>, coverage: Option<f64>, threshold: f64) -> bool {
    ink.is_some_and(|ink| !ink.incomplete()) && coverage.is_some_and(|value| value >= threshold)
}

/// Explique pourquoi le trace a ete refuse, sans valeur rejouable.
fn rejection(ink: Option<trace::Ink>, coverage: Option<f64>, threshold: f64) -> String {
    match ink {
        Some(ink) if ink.incomplete() => {
            "la signature n'a pas été prise par le canvas CESAR (trace réduit à un point ou à une ligne)".to_owned()
        }
        Some(_) => format!(
            "la signature n'a pas été prise par le canvas CESAR (couverture {:.0} % du tracé de référence, seuil {:.0} %)",
            coverage.unwrap_or(0.0) * 100.0,
            threshold * 100.0
        ),
        None => "la signature n'a pas été prise par le canvas CESAR (encre illisible)".to_owned(),
    }
}

async fn verify_after_reload(page: &Page, options: &SignOptions) -> Result<(), BrowserError> {
    page.reload()
        .await
        .map_err(|error| BrowserError::new(format!("rafraichissement impossible : {error}")))?;
    session::wait_interactive(page, session::NAVIGATION_TIMEOUT).await?;
    let still = session::first_visible(page, &options.config.selectors.attendance_button).await?;
    if still.is_some() {
        return Err(BrowserError::new(
            "bouton d'emargement toujours visible apres rafraichissement",
        ));
    }
    Ok(())
}

/// Vrai si l'erreur remontee par un echec est une fermeture du navigateur.
#[must_use]
pub fn closed(error: &BrowserError) -> bool {
    is_closed(&error.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ink(min_x: i64, max_x: i64, min_y: i64, max_y: i64) -> trace::Ink {
        trace::Ink {
            count: 400,
            min_x,
            min_y,
            max_x,
            max_y,
            width: 320,
            height: 150,
        }
    }

    fn reference() -> trace::Extent {
        trace::extent(&[(10.0, 10.0), (300.0, 140.0)], 320.0, 150.0)
    }

    #[test]
    fn accepte_un_trace_complet() {
        let full = ink(10, 300, 10, 140);
        let coverage = Some(full.coverage(reference()));
        assert!(accepted(Some(full), coverage, 0.6));
    }

    #[test]
    fn rejoue_un_arc_partiel() {
        let arc = ink(10, 74, 10, 85);
        let coverage = Some(arc.coverage(reference()));
        assert!(!accepted(Some(arc), coverage, 0.6));
        assert!(rejection(Some(arc), coverage, 0.6).contains("couverture"));
    }

    #[test]
    fn rejette_un_point() {
        let point = trace::Ink {
            count: 1,
            min_x: 40,
            min_y: 60,
            max_x: 40,
            max_y: 60,
            width: 320,
            height: 150,
        };
        let coverage = Some(point.coverage(reference()));
        assert!(!accepted(Some(point), coverage, 0.6));
        assert!(rejection(Some(point), coverage, 0.6).contains("trace réduit"));
    }

    #[test]
    fn refuse_une_mesure_absente() {
        assert!(!accepted(None, None, 0.6));
        assert!(rejection(None, None, 0.6).contains("encre illisible"));
    }
}
