//! Orchestration de la signature CESAR, sans Python.
//!
//! Port de `CesarSession.open`, `login`, `check`/`_sign` et des garde-fous de
//! `sign`: connexion si necessaire, bouton, canvas, overlay, trace, mesure
//! d'encre, confirmation et verification par rafraichissement. Le navigateur
//! est toujours ferme, y compris sur erreur.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use checkmate_core::config::Config;
use checkmate_core::setup::SignaturePoint;
use checkmate_core::signature;
use chromiumoxide::element::Element;
use chromiumoxide::page::Page;
use serde_json::{Value, json};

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
/// Delai accorde au canvas avant de rejouer le clic d'ouverture.
pub const OPEN_RETRY_DELAY: Duration = Duration::from_secs(10);
/// Delai d'apparition du bouton de confirmation.
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(15);
/// Delai d'attente de l'enregistrement CESAR, serveur surcharge compris.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
/// Delai accorde au premier clic avant de le rejouer une fois.
pub const CONFIRM_RETRY_DELAY: Duration = Duration::from_secs(3);
/// Premier message quand CESAR tarde a repondre.
pub const SLOW_RESPONSE_DELAY: Duration =
    Duration::from_secs(checkmate_core::SLOW_RESPONSE_SECONDS);
/// Second message quand CESAR reste muet.
pub const VERY_SLOW_RESPONSE_DELAY: Duration =
    Duration::from_secs(checkmate_core::VERY_SLOW_RESPONSE_SECONDS);
/// Nombre total de tentatives sur un meme creneau.
pub const SIGN_ATTEMPTS: u32 = 3;
/// Pause entre deux tentatives apres un echec prouve.
pub const RETRY_PAUSE: Duration = Duration::from_secs(5);
/// Delai avant de rafraichir pour verifier la signature.
pub const RELOAD_VERIFY_DELAY: Duration = Duration::from_secs(2);
/// Delai de connexion après navigation.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
/// Delai d'apparition du conteneur de calendrier.
pub const CALENDAR_TIMEOUT: Duration = Duration::from_secs(10);
/// Stabilisation apres le conteneur, avant de conclure a l'absence du bouton.
pub const CALENDAR_SETTLE: Duration = Duration::from_secs(1);

/// Selecteurs qui prouvent que la page CESAR est utilisable.
const READY_SELECTORS: [&str; 2] = [".toastui-calendar-day-view", "div.toastui-calendar-layout"];

/// Etat dom de la page quand le canvas ou la modale manquent.
const PAGE_STATE_JS: &str = "function(buttons, canvases, saves) {
  const visible = (element) => {
    if (!element) return false;
    const rect = element.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return false;
    const style = getComputedStyle(element);
    return style.visibility !== 'hidden' && style.display !== 'none';
  };
  const describe = (element) => element ? {
    tag: element.tagName,
    id: String(element.id || '').slice(0, 80),
    className: String(element.className || '').slice(0, 120)
  } : null;
  const match = (selectors) => {
    for (const selector of selectors) {
      const element = document.querySelector(selector);
      if (element && visible(element)) return { selector, element };
    }
    return null;
  };
  const button = match(buttons);
  let buttonState = null;
  if (button) {
    const rect = button.element.getBoundingClientRect();
    const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
    buttonState = {
      selector: button.selector,
      disabled: Boolean(button.element.disabled) || button.element.getAttribute('aria-disabled') === 'true',
      covered: !(hit === button.element || button.element.contains(hit)),
      hit: describe(hit)
    };
  }
  const canvas = match(canvases);
  const save = match(saves);
  const modal = document.querySelector('.swal2-container');
  return JSON.stringify({
    url: location.origin + location.pathname,
    readyState: document.readyState,
    visibility: document.visibilityState,
    focused: document.hasFocus(),
    button: buttonState,
    canvas: canvas ? {
      selector: canvas.selector,
      width: canvas.element.width,
      height: canvas.element.height
    } : null,
    canvasCount: document.querySelectorAll('canvas').length,
    save: save ? save.selector : null,
    modalOpen: Boolean(modal && visible(modal)),
    modalClass: modal ? String(modal.className || '').slice(0, 120) : null
  });
}";

/// Observateur des etapes d'une signature, branche sur le journal du moteur.
#[derive(Clone)]
pub struct StepObserver {
    callback: Arc<dyn Fn(&str) + Send + Sync>,
}

impl StepObserver {
    /// Enveloppe une fonction appelee a chaque etape.
    #[must_use]
    pub fn new(callback: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            callback: Arc::new(callback),
        }
    }

    /// Transmet un message d'etape, deja filtre des secrets.
    pub fn notify(&self, message: &str) {
        (self.callback)(message);
    }
}

impl std::fmt::Debug for StepObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("StepObserver")
    }
}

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
    /// Observateur facultatif pour journaliser chaque etape.
    pub observer: Option<StepObserver>,
}

fn notify(options: &SignOptions, message: &str) {
    if let Some(observer) = &options.observer {
        observer.notify(message);
    }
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

    fn signed_with(confirmation: Option<String>) -> Self {
        Self {
            status: "signed".to_owned(),
            confirmation,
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

/// Echec interne avec la preuve que la signature n'a pas ete enregistree.
struct Failure {
    error: SignError,
    retryable: bool,
}

/// Signature complete, avec plusieurs tentatives tant qu'un echec prouve que
/// CESAR n'a rien enregistre. Un echec apres le clic sans preuve contraire
/// n'est jamais rejoue, pour ne pas signer deux fois.
pub async fn sign(options: &SignOptions) -> Result<Outcome, SignError> {
    let points =
        signature::load(&options.config.signature.file).map_err(|error| SignError::new(error.0))?;
    let executable = executable(options).await?;
    retry_attempts(SIGN_ATTEMPTS, RETRY_PAUSE, |index| {
        notify(options, &format!("tentative {index}/{SIGN_ATTEMPTS}"));
        Box::pin(attempt(options, &executable, &points))
    })
    .await
}

/// Future d'une tentative, pour garder la boucle testable sans navigateur.
type Attempt<'a> = Pin<Box<dyn Future<Output = Result<Outcome, Failure>> + 'a>>;

/// Enchaine les tentatives tant que l'echec autorise un nouvel essai.
async fn retry_attempts<'a, F>(
    limit: u32,
    pause: Duration,
    mut run: F,
) -> Result<Outcome, SignError>
where
    F: FnMut(u32) -> Attempt<'a>,
{
    for index in 1..=limit {
        match run(index).await {
            Ok(outcome) => return Ok(outcome),
            Err(failure) if failure.retryable && index < limit => {
                tokio::time::sleep(pause).await;
            }
            Err(failure) => return Err(failure.error),
        }
    }
    unreachable!("la boucle rend toujours un resultat")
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

/// Ce que la tentative sait de l'enregistrement au moment de son echec.
#[derive(Debug, Default)]
struct SaveState {
    /// Un nouvel essai complet pourrait signer un autre creneau ou doubler une
    /// signature deja envoyee : il est interdit tant que rien ne prouve l'echec.
    forbid_retry: bool,
    /// CESAR a prouve qu'il n'avait rien enregistre.
    unsaved: bool,
}

impl SaveState {
    /// Un nouvel essai complet est sur, soit avant tout clic, soit apres une
    /// absence d'enregistrement constatee.
    fn retryable(&self) -> bool {
        !self.forbid_retry || self.unsaved
    }

    /// Un essai rapide est sur uniquement apres une absence prouvee.
    fn retry_soon(&self) -> bool {
        self.unsaved
    }

    /// Le site vient de prouver que la signature n'est pas enregistree.
    fn proved_unsaved(&mut self) {
        self.unsaved = true;
    }
}

async fn attempt(
    options: &SignOptions,
    executable: &std::path::Path,
    points: &[SignaturePoint],
) -> Result<Outcome, Failure> {
    let mut save = SaveState::default();
    let result = attempt_inner(options, executable, points, &mut save).await;
    result.map_err(|error| {
        let mut error = SignError::from_browser(&error);
        error.retry_soon = save.retry_soon();
        Failure {
            error,
            retryable: save.retryable(),
        }
    })
}

async fn attempt_inner(
    options: &SignOptions,
    executable: &std::path::Path,
    points: &[SignaturePoint],
    save: &mut SaveState,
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
        save,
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
    save: &mut SaveState,
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
) -> Result<Outcome, BrowserError> {
    let page = &session.page;
    open_cesar(session, options, lifecycle).await?;
    let buttons = &options.config.selectors.attendance_button;
    let button_selector = lifecycle
        .span(
            "attente du bouton d'emargement",
            session::wait_visible(page, buttons, session::FIND_TIMEOUT),
        )
        .await;
    let Ok(selector) = button_selector else {
        notify(
            options,
            "bouton d'emargement absent apres 15 s : aucun emargement visible",
        );
        return Ok(Outcome::absent());
    };
    notify(
        options,
        &format!("bouton d'emargement visible ({selector})"),
    );
    let button = page
        .find_element(selector)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    let capture = ConsoleCapture::start(page).await;
    lifecycle
        .span("clic d'ouverture", async {
            button
                .click()
                .await
                .map_err(|error| BrowserError::new(format!("clic d'emargement refuse : {error}")))
        })
        .await?;
    notify(options, "clic d'ouverture envoye");
    retry_canvas_open(page, options, buttons, lifecycle).await;
    sign_canvas(
        session,
        options,
        points,
        save,
        diagnostics,
        lifecycle,
        capture,
    )
    .await
}

/// Ouvre CESAR, se connecte si besoin et attend le calendrier.
async fn open_cesar(
    session: &BrowserSession,
    options: &SignOptions,
    lifecycle: &Lifecycle,
) -> Result<(), BrowserError> {
    let page = &session.page;
    notify(
        options,
        if options.session_cookie.is_some() {
            "cookie de session CESAR fourni"
        } else {
            "sans cookie de session CESAR"
        },
    );
    if let Some(cookie) = &options.session_cookie {
        session::set_session_cookie(page, &options.config.cesar.base_url, cookie).await?;
    }
    lifecycle
        .span(
            "ouverture du tableau de bord",
            open_dashboard(session, options),
        )
        .await?;
    notify(
        options,
        &format!(
            "page CESAR ouverte : {}",
            safe_url(&session::current_url(page).await)
        ),
    );
    let needs_login = lifecycle
        .span(
            "verification de la connexion",
            login_required(page, options),
        )
        .await?;
    if needs_login {
        notify(options, "connexion CESAR requise");
        lifecycle
            .span("connexion CESAR", login(session, options))
            .await?;
        notify(options, "connexion CESAR reussie");
        lifecycle
            .span(
                "ouverture du tableau de bord apres connexion",
                open_dashboard(session, options),
            )
            .await?;
    } else {
        notify(options, "session CESAR deja active");
    }
    // Le calendrier est interactif avant d'avoir rendu les donnees du creneau :
    // attendre son conteneur evite de conclure a tort que le bouton est absent.
    let calendar: Vec<String> = READY_SELECTORS
        .iter()
        .map(|selector| (*selector).to_owned())
        .collect();
    let calendar_shown = lifecycle
        .span(
            "attente du calendrier",
            session::wait_visible(page, &calendar, CALENDAR_TIMEOUT),
        )
        .await;
    if calendar_shown.is_ok() {
        notify(options, "calendrier CESAR visible");
    } else {
        notify(options, "calendrier CESAR non detecte apres 10 s");
    }
    tokio::time::sleep(CALENDAR_SETTLE).await;
    Ok(())
}

/// Attend le canvas apres le premier clic et reclique une fois si besoin.
async fn retry_canvas_open(
    page: &Page,
    options: &SignOptions,
    buttons: &[String],
    lifecycle: &Lifecycle,
) {
    // Un clic d'ouverture peut se perdre pendant l'animation ou sous charge :
    // si le canvas n'apparait pas vite, recliquer une fois. On ne rejoue que
    // si la modale n'est pas ouverte (bouton de validation absent), pour ne
    // pas cliquer pendant une ouverture encore en cours. Le canvas garde
    // ensuite son delai complet.
    let early = lifecycle
        .span(
            "attente rapide du canvas",
            session::wait_visible(
                page,
                &options.config.selectors.signature_canvas,
                OPEN_RETRY_DELAY,
            ),
        )
        .await;
    if early.is_ok() {
        notify(options, "canvas visible avant la fin du delai d'ouverture");
        return;
    }
    let modal_closed = matches!(
        session::first_visible(page, &options.config.selectors.signature_save).await,
        Ok(None)
    );
    let button_state = session::first_visible(page, buttons).await;
    let button_visible = matches!(button_state, Ok(Some(_)));
    notify(
        options,
        &format!(
            "canvas absent apres 10 s (modale fermee: {modal_closed}, bouton visible: {button_visible})"
        ),
    );
    if !modal_closed {
        notify(options, "reclic ignore : modale deja ouverte");
        return;
    }
    match button_state {
        Ok(Some(selector)) => match page.find_element(selector).await {
            Ok(button) => match button.click().await {
                Ok(_) => notify(options, "reclic d'ouverture envoye"),
                Err(error) => notify(options, &format!("reclic d'ouverture refuse : {error}")),
            },
            Err(error) => {
                notify(
                    options,
                    &format!("reclic impossible : bouton introuvable ({error})"),
                );
            }
        },
        Ok(None) => notify(options, "reclic impossible : bouton absent"),
        Err(error) => {
            notify(
                options,
                &format!("reclic impossible : etat du bouton illisible ({error})"),
            );
        }
    }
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

/// URL sans requete ni fragment, pour le journal.
fn safe_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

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

/// Releve l'etat utile de la page quand la signature n'a pas demarre.
async fn page_state(page: &Page, options: &SignOptions) -> Value {
    let arguments = vec![
        json!(options.config.selectors.attendance_button),
        json!(options.config.selectors.signature_canvas),
        json!(options.config.selectors.signature_save),
    ];
    let value = session::evaluate(page, PAGE_STATE_JS, arguments)
        .await
        .unwrap_or(Value::Null);
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// Conserve page, console et etat DOM quand le canvas n'apparait pas.
async fn save_canvas_failure(
    page: &Page,
    options: &SignOptions,
    diagnostics: &mut Diagnostics,
    capture: ConsoleCapture,
) {
    let state = page_state(page, options).await;
    notify(options, &format!("etat de la page a l'echec : {state}"));
    diagnostics.set_section("consoleEvents", capture.finish(page).await);
    diagnostics.set_section("failure", state);
    diagnostics.save_failure(page).await;
}

async fn wait_canvas(
    page: &Page,
    options: &SignOptions,
    lifecycle: &Lifecycle,
) -> Result<String, BrowserError> {
    let wait = lifecycle
        .span(
            "attente du canvas",
            session::wait_visible(
                page,
                &options.config.selectors.signature_canvas,
                CANVAS_TIMEOUT,
            ),
        )
        .await;
    match wait {
        Ok(selector) => {
            notify(
                options,
                &format!("canvas de signature visible ({selector})"),
            );
            Ok(selector)
        }
        Err(error) => {
            notify(
                options,
                &format!(
                    "canvas de signature absent apres 30 s sur {}",
                    safe_url(&session::current_url(page).await)
                ),
            );
            Err(error)
        }
    }
}

async fn sign_canvas(
    session: &BrowserSession,
    options: &SignOptions,
    points: &[SignaturePoint],
    save: &mut SaveState,
    diagnostics: &mut Diagnostics,
    lifecycle: &Lifecycle,
    capture: ConsoleCapture,
) -> Result<Outcome, BrowserError> {
    let page = &session.page;
    let selector = match wait_canvas(page, options, lifecycle).await {
        Ok(selector) => selector,
        Err(error) => {
            save_canvas_failure(page, options, diagnostics, capture).await;
            return Err(error);
        }
    };
    let canvas = page
        .find_element(selector.clone())
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    let _ = canvas.scroll_into_view().await;
    let frame = match lifecycle
        .span(
            "mesure du canvas stable",
            trace::stable_box(&canvas, Duration::from_secs(2)),
        )
        .await
    {
        Ok(Some(frame)) if frame.width > 0.0 && frame.height > 0.0 => frame,
        Ok(_) => {
            save_canvas_failure(page, options, diagnostics, capture).await;
            return Err(BrowserError::new("canvas de signature sans dimensions"));
        }
        Err(error) => {
            save_canvas_failure(page, options, diagnostics, capture).await;
            return Err(error);
        }
    };
    notify(options, "canvas stable et mesurable");
    diagnostics.begin(&canvas).await;
    input_events::install(&canvas).await;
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
                save,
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
    confirm_signature(page, options, save, lifecycle).await
}

/// Envoie la confirmation et attend l'enregistrement par CESAR.
async fn confirm_signature(
    page: &Page,
    options: &SignOptions,
    save: &mut SaveState,
    lifecycle: &Lifecycle,
) -> Result<Outcome, BrowserError> {
    notify(
        options,
        "trace accepte, recherche du bouton de confirmation",
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let save_selector = lifecycle
        .span(
            "attente du bouton de confirmation",
            session::wait_visible(page, &options.config.selectors.signature_save, SAVE_TIMEOUT),
        )
        .await?;
    notify(options, "bouton de confirmation visible");
    let save_button = page
        .find_element(save_selector)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    // L'overlay reste affiche pendant l'attente : CESAR peut tarder, et il doit
    // pouvoir l'annoncer. Il ne capture aucun clic (pointer-events: none).
    // Une erreur pendant ce clic ne prouve pas que le site n'a rien recu : ne
    // jamais rejouer toute la signature apres l'avoir tente.
    save.forbid_retry = true;
    lifecycle
        .span("clic de confirmation", click_save(&save_button))
        .await?;
    notify(options, "clic de confirmation envoye");
    let _ = overlay::status(page, "Envoi à CESAR…").await;
    match lifecycle
        .span(
            "attente de l'enregistrement CESAR",
            await_save(page, options),
        )
        .await
    {
        Ok(confirmation) => {
            notify(options, "confirmation CESAR recue");
            finish_signed(page, options, lifecycle, confirmation).await
        }
        Err(error) => {
            notify(
                options,
                "confirmation CESAR non recue, verification par rechargement",
            );
            finish_timeout(page, options, save, error).await
        }
    }
}

/// Verifie par rechargement, puis rend la main.
async fn finish_signed(
    page: &Page,
    options: &SignOptions,
    lifecycle: &Lifecycle,
    confirmation: String,
) -> Result<Outcome, BrowserError> {
    tokio::time::sleep(RELOAD_VERIFY_DELAY).await;
    let verified = lifecycle
        .span(
            "verification apres rafraichissement",
            verify_after_reload(page, options),
        )
        .await;
    if verified.is_ok() {
        notify(options, "signature verifiee apres rafraichissement");
    }
    // Le site a annonce le succes : un rechargement en retard ou un bouton
    // encore visible ne prouvent pas le contraire. Ne jamais renvoyer une
    // signature sur ce doute, c'est le cycle suivant qui tranchera.
    let _ = overlay::remove(page).await;
    Ok(Outcome::signed_with(Some(confirmation)))
}

/// CESAR n'a pas affiche le succes : le rafraichissement tranche entre un
/// enregistrement retarde et un echec prouve.
async fn finish_timeout(
    page: &Page,
    options: &SignOptions,
    save: &mut SaveState,
    error: BrowserError,
) -> Result<Outcome, BrowserError> {
    let verified = reload_shows_button(page, options).await;
    let _ = overlay::remove(page).await;
    match verified {
        Ok(false) => Ok(Outcome::signed_with(None)),
        Ok(true) => {
            save.proved_unsaved();
            Err(error)
        }
        // Un rechargement impossible, un navigateur ferme ou une navigation
        // expiree ne prouvent rien : ne jamais renvoyer de signature.
        Err(reload_error) => Err(reload_error),
    }
}

async fn click_save(save: &Element) -> Result<(), BrowserError> {
    save.click()
        .await
        .map_err(|error| BrowserError::new(format!("clic de confirmation refusé : {error}")))?;
    Ok(())
}

/// Attend que CESAR remplace le formulaire de signature par sa confirmation.
///
/// Le compte a rebours du dialogue change chaque seconde : seule la disparition
/// du texte « merci de signer » compte. Un clic perdu est rejoue une fois.
async fn await_save(page: &Page, options: &SignOptions) -> Result<String, BrowserError> {
    let started = Instant::now();
    let mut replayed = false;
    let mut notice = 0;
    loop {
        let text = confirm::confirmation_text(page, &options.config.selectors.confirmation).await?;
        if confirm::is_saved(&text) {
            return Ok(text);
        }
        let elapsed = started.elapsed();
        notice = slow_notice(page, notice, elapsed).await;
        if !replayed && elapsed >= CONFIRM_RETRY_DELAY {
            replayed = true;
            let _ = overlay::status(page, "CESAR n'a pas répondu, nouvel envoi…").await;
            let _ = click_save_again(page, options).await;
        }
        if elapsed >= CONFIRM_TIMEOUT {
            return Err(BrowserError::new(
                "CESAR n'a pas enregistré la signature à temps",
            ));
        }
        tokio::time::sleep(confirm::CONFIRM_POLL).await;
    }
}

/// Affiche un message d'attente quand CESAR tarde, sans le reecrire a chaque
/// tour de lecture.
async fn slow_notice(page: &Page, notice: u8, elapsed: Duration) -> u8 {
    let wanted = if elapsed >= VERY_SLOW_RESPONSE_DELAY {
        2
    } else if elapsed >= SLOW_RESPONSE_DELAY {
        1
    } else {
        return notice;
    };
    if wanted == notice {
        return notice;
    }
    let text = if wanted == 1 {
        "CESAR met du temps à répondre…"
    } else {
        "CESAR est très lent, on attend encore…"
    };
    let _ = overlay::status(page, text).await;
    wanted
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
    save: &mut SaveState,
) -> Result<(), BrowserError> {
    lifecycle
        .span("bascule visible (overlay)", overlay::show(canvas))
        .await?;
    // L'overlay n'est pas retire ici : sign_canvas le garde pendant l'envoi
    // pour annoncer un CESAR lent, puis le retire lui-meme.
    draw_checked(
        session,
        canvas,
        frame,
        options,
        points,
        diagnostics,
        lifecycle,
        save,
    )
    .await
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
    save: &mut SaveState,
) -> Result<(), BrowserError> {
    let page = &session.page;
    let threshold = options.config.signature.min_coverage;
    let coordinates = signature::fit_strokes(
        points,
        frame.width,
        frame.height,
        options.config.signature.padding_ratio,
    );
    let mut reference = fitted_extent(&coordinates, frame.width, frame.height);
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
        notify(options, "trace direct accepte");
        overlay::progress(page, 1.0).await?;
        return Ok(());
    }
    notify(options, "trace direct insuffisant, rejeu du trace");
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
        let coordinates = signature::fit_strokes(
            points,
            frame.width,
            frame.height,
            options.config.signature.padding_ratio,
        );
        reference = fitted_extent(&coordinates, frame.width, frame.height);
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
        notify(options, "trace refuse apres rejeu");
        // Relancer tout le parcours pourrait signer un autre creneau devenu
        // visible entre-temps, alors que le moteur croit encore traiter le
        // premier. Un trace partiel rend la main pour une decision fraiche.
        save.forbid_retry = true;
        return Err(BrowserError::new(rejection(ink, coverage, threshold)));
    }
    notify(options, "trace accepte apres rejeu");
    Ok(())
}

/// Emprise de tous les traits mis a l'echelle, pour la couverture d'encre.
fn fitted_extent(strokes: &[Vec<(f64, f64)>], width: f64, height: f64) -> trace::Extent {
    let coordinates: Vec<(f64, f64)> = strokes.iter().flatten().copied().collect();
    trace::extent(&coordinates, width, height)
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

/// Recharge la page et dit si le bouton d'emargement y est encore.
///
/// Une erreur de rechargement ou de navigation n'est pas une reponse : elle ne
/// prouve jamais que le site n'a rien enregistre.
async fn reload_shows_button(page: &Page, options: &SignOptions) -> Result<bool, BrowserError> {
    page.reload()
        .await
        .map_err(|error| BrowserError::new(format!("rafraichissement impossible : {error}")))?;
    session::wait_interactive(page, session::NAVIGATION_TIMEOUT).await?;
    let still = session::first_visible(page, &options.config.selectors.attendance_button).await?;
    Ok(still.is_some())
}

async fn verify_after_reload(page: &Page, options: &SignOptions) -> Result<(), BrowserError> {
    if reload_shows_button(page, options).await? {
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
    fn transmet_les_etapes_a_l_observateur() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let observer = StepObserver::new(move |message| {
            recorded.lock().expect("verrou").push(message.to_owned());
        });
        observer.notify("clic d'ouverture envoye");
        assert_eq!(
            seen.lock().expect("verrou").as_slice(),
            ["clic d'ouverture envoye"]
        );
    }

    #[test]
    fn releve_l_etat_de_la_page_sans_secret() {
        for key in [
            "readyState",
            "visibility",
            "button",
            "covered",
            "disabled",
            "canvas",
            "canvasCount",
            "save",
            "modalOpen",
            "modalClass",
        ] {
            assert!(PAGE_STATE_JS.contains(key), "cle absente : {key}");
        }
        for secret in ["password", "cookie", "localStorage", "sessionStorage"] {
            assert!(
                !PAGE_STATE_JS.contains(secret),
                "le releve ne doit pas lire {secret}"
            );
        }
    }

    #[test]
    fn retire_la_requete_de_l_url_journalisee() {
        assert_eq!(
            safe_url("https://cesar.example/dashboard?token=secret#ancre"),
            "https://cesar.example/dashboard"
        );
        assert_eq!(
            safe_url("https://cesar.example/connexion"),
            "https://cesar.example/connexion"
        );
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

    fn failure(retryable: bool) -> Failure {
        Failure {
            error: SignError::new("echec de test"),
            retryable,
        }
    }

    #[test]
    fn un_echec_avant_le_clic_est_rejouable() {
        let save = SaveState::default();
        assert!(save.retryable());
        assert!(!save.retry_soon());
    }

    #[test]
    fn un_clic_sans_preuve_interdit_le_rejeu() {
        let mut save = SaveState {
            forbid_retry: true,
            unsaved: false,
        };
        assert!(!save.retryable());
        save.proved_unsaved();
        assert!(save.retryable());
        assert!(save.retry_soon());
    }

    #[tokio::test]
    async fn trois_echecs_prouves_epuisent_les_tentatives() {
        let mut calls = 0;
        let result = retry_attempts(3, Duration::ZERO, |_| {
            calls += 1;
            let attempt: Attempt<'_> = Box::pin(async { Err(failure(true)) });
            attempt
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn un_echec_sans_preuve_ne_relance_pas() {
        let mut calls = 0;
        let result = retry_attempts(3, Duration::ZERO, |_| {
            calls += 1;
            let attempt: Attempt<'_> = Box::pin(async { Err(failure(false)) });
            attempt
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn un_succes_arrete_les_tentatives() {
        let mut calls = 0;
        let result = retry_attempts(3, Duration::ZERO, |index| {
            calls += 1;
            let attempt: Attempt<'_> = Box::pin(async move {
                if index == 1 {
                    Err(failure(true))
                } else {
                    Ok(Outcome::signed_with(None))
                }
            });
            attempt
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(calls, 2);
    }
}
