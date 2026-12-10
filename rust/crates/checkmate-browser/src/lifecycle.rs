//! Vie de la page pendant une tentative : qui ferme quoi, et pendant quel appel.
//!
//! Le cas reel du 1er et du 2 decembre montre une confirmation CESAR correcte,
//! puis `Target page, context or browser has been closed` pendant la
//! verification. Ce module enregistre les fermetures vues par le protocole CDP
//! (`Target.targetDestroyed`, `Target.targetCrashed`, fin du flux du
//! gestionnaire pour la deconnexion du navigateur) avec un horodatage, l'appel
//! en cours et une cause : fermeture demandee par l'application ou fermeture
//! exterieure. Il journalise aussi le debut et la fin de chaque appel instrumente,
//! dont les bascules visible et invisible.
//!
//! Le journal est ecrit dans `lifecycle.json` de la tentative et fusionne dans
//! `diagnostic.json` des qu'il existe, y compris quand la page a ete fermee
//! avant la fin de la verification. Aucun message d'erreur brut n'y est copie :
//! seuls des noms d'appels et des horodatages le sont.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::target::{
    EventDetachedFromTarget, EventTargetCrashed, EventTargetDestroyed,
};
use chromiumoxide::page::Page;
use futures::StreamExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::task::JoinHandle;

use crate::diagnostics::MAX_FILE_BYTES;

/// Nombre maximal d'appels instrumentes conserves.
pub const MAX_SPANS: usize = 64;
/// Nombre maximal de fermetures conservees.
pub const MAX_CLOSES: usize = 16;
/// Delai accorde aux taches d'ecoute pour se terminer avant le dernier releve.
pub const FINISH_TIMEOUT: Duration = Duration::from_millis(500);

/// Cause d'une fermeture, telle qu'elle apparait dans le journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// L'application a demande la fermeture.
    Application,
    /// La page ou le navigateur a ete ferme de l'exterieur.
    Exterieure,
    /// Aucune fermeture n'a ete observee.
    Aucune,
}

impl Cause {
    /// Texte ecrit dans le diagnostic.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Application => "application",
            Self::Exterieure => "exterieure",
            Self::Aucune => "aucune",
        }
    }
}

/// Appel en cours au moment d'un evenement.
#[derive(Debug, Clone)]
struct InFlight {
    name: String,
    started_at: i64,
    since: Instant,
}

#[derive(Debug)]
struct State {
    started_at: i64,
    started: Instant,
    /// Pile des appels en cours : un appel peut en contenir d'autres, et la fin
    /// d'un enfant doit rendre la main a son parent.
    in_flight: Vec<InFlight>,
    last_call: Option<String>,
    closure_call: Option<String>,
    spans: Vec<Value>,
    closes: Vec<Value>,
    app_close_at: Option<i64>,
    /// Premiere fermeture decisive vue de l'exterieur, conservee meme quand
    /// l'application demande ensuite la fermeture pour son propre nettoyage.
    external_close_at: Option<i64>,
    page_closed: bool,
    browser_closed: bool,
}

impl State {
    fn new() -> Self {
        Self {
            started_at: now_ms(),
            started: Instant::now(),
            in_flight: Vec::new(),
            last_call: None,
            closure_call: None,
            spans: Vec::new(),
            closes: Vec::new(),
            app_close_at: None,
            external_close_at: None,
            page_closed: false,
            browser_closed: false,
        }
    }

    fn elapsed(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn cause(&self) -> Cause {
        if self.external_close_at.is_some() {
            Cause::Exterieure
        } else if self.app_close_at.is_some() {
            Cause::Application
        } else {
            Cause::Aucune
        }
    }

    fn current_call(&self) -> Option<String> {
        match (self.in_flight.last(), &self.last_call) {
            (Some(in_flight), _) => Some(in_flight.name.clone()),
            (None, last) => last.clone(),
        }
    }

    fn running_call(&self) -> Option<String> {
        self.in_flight
            .last()
            .map(|in_flight| in_flight.name.clone())
    }
}

/// Journal de vie de la page, partage entre le flux de signature et les taches
/// d'ecoute CDP.
pub struct Lifecycle {
    state: Arc<Mutex<State>>,
    attempt: Arc<PathBuf>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for Lifecycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Lifecycle")
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl Lifecycle {
    /// Branche l'ecoute des fermetures sur le navigateur et la page.
    pub async fn attach(browser: &Browser, page: &Page, attempt: PathBuf) -> Self {
        let state = Arc::new(Mutex::new(State::new()));
        let lifecycle = Self {
            state: state.clone(),
            attempt: Arc::new(attempt),
            tasks: Mutex::new(Vec::new()),
        };
        let target = page.target_id().clone();
        lifecycle
            .listen_destroyed(browser, &state, target.clone())
            .await;
        lifecycle.listen_crashed(browser, &state, target).await;
        lifecycle.listen_detached(browser, &state).await;
        lifecycle
    }

    async fn listen_destroyed(
        &self,
        browser: &Browser,
        state: &Arc<Mutex<State>>,
        target: chromiumoxide::cdp::browser_protocol::target::TargetId,
    ) {
        let Ok(mut stream) = browser.event_listener::<EventTargetDestroyed>().await else {
            return;
        };
        let state = state.clone();
        let attempt = self.attempt.clone();
        self.spawn(async move {
            while let Some(event) = stream.next().await {
                // Seule la cible suivie cloture la tentative : la fermeture d'un
                // autre onglet ne doit pas devenir la cause du releve.
                let page_closed = event.target_id == target;
                let kind = if page_closed { "page" } else { "cible" };
                record_close(
                    &state,
                    &attempt,
                    kind,
                    "Target.targetDestroyed",
                    page_closed,
                );
            }
            // Le flux se termine quand le gestionnaire CDP s'arrete : le
            // navigateur s'est deconnecte, sans autre evenement possible.
            record_close(&state, &attempt, "navigateur", "flux CDP termine", true);
        });
    }

    async fn listen_crashed(
        &self,
        browser: &Browser,
        state: &Arc<Mutex<State>>,
        target: chromiumoxide::cdp::browser_protocol::target::TargetId,
    ) {
        let Ok(mut stream) = browser.event_listener::<EventTargetCrashed>().await else {
            return;
        };
        let state = state.clone();
        let attempt = self.attempt.clone();
        self.spawn(async move {
            while let Some(event) = stream.next().await {
                if event.target_id == target {
                    record_close(&state, &attempt, "page", "Target.targetCrashed", true);
                }
            }
        });
    }

    async fn listen_detached(&self, browser: &Browser, state: &Arc<Mutex<State>>) {
        let Ok(mut stream) = browser.event_listener::<EventDetachedFromTarget>().await else {
            return;
        };
        let state = state.clone();
        let attempt = self.attempt.clone();
        self.spawn(async move {
            while stream.next().await.is_some() {
                record_close(
                    &state,
                    &attempt,
                    "contexte",
                    "Target.detachedFromTarget",
                    false,
                );
            }
        });
    }

    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        let task = tokio::spawn(future);
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(task);
        }
    }

    /// Declare le debut d'un appel instrumente.
    pub fn start(&self, name: &str) {
        let mut state = lock(&self.state);
        state.in_flight.push(InFlight {
            name: name.to_owned(),
            started_at: now_ms(),
            since: Instant::now(),
        });
        state.last_call = Some(name.to_owned());
    }

    /// Declare la fin d'un appel instrumente.
    ///
    /// Chaque appel garde son propre chronometre : terminer un enfant rend la
    /// main au parent au lieu de vider la pile.
    pub fn end(&self, name: &str, outcome: &str) {
        let mut state = lock(&self.state);
        let position = state
            .in_flight
            .iter()
            .rposition(|in_flight| in_flight.name == name);
        let finished = position.map(|index| state.in_flight.remove(index));
        let duration = finished.as_ref().map_or(0, |in_flight| {
            u64::try_from(in_flight.since.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        let started_at = finished
            .as_ref()
            .map_or_else(now_ms, |in_flight| in_flight.started_at);
        state.last_call = Some(name.to_owned());
        if state.page_closed || state.browser_closed {
            state.closure_call.get_or_insert_with(|| name.to_owned());
        }
        if state.spans.len() >= MAX_SPANS {
            state.spans.remove(0);
        }
        let elapsed = state.elapsed();
        state.spans.push(json!({
            "name": name,
            "startedAt": started_at,
            "endedAt": now_ms(),
            "elapsedMs": elapsed,
            "durationMs": duration,
            "outcome": outcome
        }));
    }

    /// Instrumente un appel qui rend un resultat.
    pub async fn span<T, E>(
        &self,
        name: &str,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.start(name);
        let result = future.await;
        self.end(name, if result.is_ok() { "ok" } else { "erreur" });
        result
    }

    /// Instrumente un appel sans resultat a interpreter.
    pub async fn track<T>(&self, name: &str, future: impl Future<Output = T>) -> T {
        self.start(name);
        let result = future.await;
        self.end(name, "termine");
        result
    }

    /// Marque la fermeture demandee par l'application, avant `close`.
    pub fn app_close(&self) {
        let mut state = lock(&self.state);
        if state.app_close_at.is_some() {
            return;
        }
        let at = now_ms();
        state.app_close_at = Some(at);
        let elapsed = state.elapsed();
        let in_flight = state.running_call();
        let last_call = state.last_call.clone();
        push_close(
            &mut state,
            json!({
                "kind": "navigateur",
                "source": "close demande par l'application",
                "at": at,
                "elapsedMs": elapsed,
                "cause": Cause::Application.as_str(),
                "decisive": true,
                "inFlight": in_flight,
                "lastCall": last_call
            }),
        );
    }

    /// Ecrit `lifecycle.json` et met a jour `diagnostic.json` s'il existe.
    pub fn flush(&self) {
        with_diagnostic_lock(|| {
            let snapshot = {
                let state = lock(&self.state);
                snapshot(&state)
            };
            write_report(&self.attempt, &snapshot);
            merge_diagnostic(&self.attempt, &snapshot);
        });
    }

    /// Arrete les taches d'ecoute puis produit le releve final.
    pub async fn finish(&self) {
        let tasks = {
            let tasks = self
                .tasks
                .lock()
                .map(|mut tasks| std::mem::take(&mut *tasks));
            tasks.unwrap_or_default()
        };
        for mut task in tasks {
            match tokio::time::timeout(FINISH_TIMEOUT, &mut task).await {
                Ok(_) => {}
                Err(_) => task.abort(),
            }
        }
        self.flush();
    }

    /// Etat courant, pour les tests et le diagnostic.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        snapshot(&lock(&self.state))
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

fn record_close(
    state: &Arc<Mutex<State>>,
    attempt: &Path,
    kind: &str,
    source: &str,
    decisive: bool,
) {
    with_diagnostic_lock(|| {
        let snapshot = {
            let mut state = lock(state);
            if decisive && kind == "navigateur" {
                state.browser_closed = true;
            }
            if decisive && kind == "page" {
                state.page_closed = true;
            }
            if decisive && state.app_close_at.is_none() {
                let at = now_ms();
                state.external_close_at.get_or_insert(at);
            }
            if decisive && state.closure_call.is_none() {
                state.closure_call = state.current_call();
            }
            let at = now_ms();
            let elapsed = state.elapsed();
            let cause = state.cause().as_str();
            let in_flight = state.running_call();
            let last_call = state.last_call.clone();
            push_close(
                &mut state,
                json!({
                    "kind": kind,
                    "source": source,
                    "at": at,
                    "elapsedMs": elapsed,
                    "cause": cause,
                    "decisive": decisive,
                    "inFlight": in_flight,
                    "lastCall": last_call
                }),
            );
            snapshot(&state)
        };
        write_report(attempt, &snapshot);
        merge_diagnostic(attempt, &snapshot);
    });
}

fn push_close(state: &mut State, event: Value) {
    if state.closes.len() >= MAX_CLOSES {
        state.closes.remove(0);
    }
    state.closes.push(event);
}

fn snapshot(state: &State) -> Value {
    json!({
        "startedAt": state.started_at,
        "endedAt": if state.cause() == Cause::Aucune { Value::Null } else { json!(now_ms()) },
        "cause": state.cause().as_str(),
        "pageClosed": state.page_closed,
        "browserDisconnected": state.browser_closed,
        "appCloseRequested": state.app_close_at.is_some(),
        "inFlight": state.running_call(),
        "lastCall": state.last_call.clone(),
        "closureCall": state.closure_call.clone(),
        "closes": state.closes,
        "spans": state.spans
    })
}

fn write_report(attempt: &Path, value: &Value) {
    if std::fs::create_dir_all(attempt).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(value) else {
        return;
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return;
    }
    let _ = std::fs::write(attempt.join("lifecycle.json"), &bytes);
    // Une tentative creee pour le seul journal de vie ne passe pas par
    // `Diagnostics::save()` : appliquer ici la meme purge que les diagnostics.
    if let Some(directory) = attempt.parent() {
        crate::diagnostics::prune_attempts(directory);
    }
}

/// Verrou process qui serialise le releve et la fusion pour toutes les
/// tentatives : deux ecouteurs CDP peuvent fermer la page au meme moment.
static DIAGNOSTIC_LOCK: Mutex<()> = Mutex::new(());

fn with_diagnostic_lock<T>(body: impl FnOnce() -> T) -> T {
    let guard = DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let value = body();
    drop(guard);
    value
}

fn merge_diagnostic(attempt: &Path, value: &Value) {
    let path = attempt.join("diagnostic.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut payload) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    object.insert("lifecycle".to_owned(), value.clone());
    let Ok(bytes) = serde_json::to_vec_pretty(&payload) else {
        return;
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return;
    }
    let temporary = attempt.join(".diagnostic.json.tmp");
    if std::fs::write(&temporary, &bytes).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

fn lock(state: &Arc<Mutex<State>>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distingue_application_et_exterieur() {
        let mut state = State::new();
        assert_eq!(state.cause(), Cause::Aucune);
        state.page_closed = true;
        state.external_close_at = Some(now_ms());
        assert_eq!(state.cause(), Cause::Exterieure);
        state.app_close_at = Some(now_ms());
        assert_eq!(state.cause(), Cause::Exterieure);
    }

    #[test]
    fn une_fermeture_application_seule_reste_application() {
        let mut state = State::new();
        state.app_close_at = Some(now_ms());
        assert_eq!(state.cause(), Cause::Application);
        state.page_closed = true;
        state.browser_closed = true;
        assert_eq!(state.cause(), Cause::Application);
    }

    #[test]
    fn borne_les_evenements_conserves() {
        let mut state = State::new();
        for index in 0..(MAX_CLOSES + 5) {
            push_close(&mut state, json!({"index": index}));
        }
        assert_eq!(state.closes.len(), MAX_CLOSES);
        assert_eq!(state.closes[0]["index"], 5);
    }

    #[test]
    fn retient_l_appel_en_cours_a_la_fermeture() {
        let mut state = State::new();
        state.in_flight.push(InFlight {
            name: "verification apres rafraichissement".to_owned(),
            started_at: now_ms(),
            since: Instant::now(),
        });
        assert_eq!(
            state.current_call().as_deref(),
            Some("verification apres rafraichissement")
        );
    }

    #[test]
    fn retablit_le_parent_a_la_fin_d_un_enfant() {
        let state = Arc::new(Mutex::new(State::new()));
        let lifecycle = Lifecycle {
            state: state.clone(),
            attempt: Arc::new(PathBuf::from("/tmp/checkmate-test")),
            tasks: Mutex::new(Vec::new()),
        };
        lifecycle.start("trace");
        lifecycle.start("trace partiel");
        lifecycle.end("trace partiel", "ok");
        assert_eq!(
            lock(&state).running_call().as_deref(),
            Some("trace"),
            "la fin d'un enfant doit rendre la main au parent"
        );
        lifecycle.end("trace", "ok");
        assert!(lock(&state).running_call().is_none());
    }

    #[test]
    fn nomme_la_cause_pour_un_humain() {
        assert_eq!(Cause::Application.as_str(), "application");
        assert_eq!(Cause::Exterieure.as_str(), "exterieure");
        assert_eq!(Cause::Aucune.as_str(), "aucune");
    }
}
