//! Capture bornee de la console, des exceptions et des requetes echouees.
//!
//! Pendant le trace, deux sources alimentent un tampon commun :
//!
//! - un enregistreur injecte dans la page enveloppe `console`, ecoute
//!   `error` (exception et ressource qui ne charge pas) et
//!   `unhandledrejection` ; il voit les erreurs levees par le widget meme
//!   quand le domaine `Runtime` ne les remonte pas pendant un rejeu ;
//! - le flux CDP `Network.loadingFailed` nomme les requetes reellement
//!   echouees, y compris celles qui ne passent pas par un element du DOM.
//!
//! Chaque entree garde un niveau, un texte court et un horodatage relatif au
//! debut de la capture. Le journal est ecrit sous `consoleEvents` dans
//! `diagnostic.json`, y compris quand la signature echoue.
//!
//! Les textes sont tronques et les data URL retirees : une erreur du widget ne
//! doit pas recopier une image complete dans le paquet de diagnostic.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chromiumoxide::cdp::browser_protocol::network::{
    EnableParams as NetworkEnableParams, EventLoadingFailed, EventRequestWillBeSent,
};
use chromiumoxide::page::Page;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::session;

/// Nombre maximal d'entrees conservees dans le diagnostic.
pub const MAX_ENTRIES: usize = 50;
/// Nombre maximal de caracteres par texte.
pub const MAX_TEXT_CHARS: usize = 300;
/// Nombre maximal d'entrees collectees cote page avant fusion.
const MAX_PAGE_ENTRIES: usize = 200;
/// Nombre maximal d'URL retenues pour nommer une requete echouee.
const MAX_URLS: usize = 200;

/// Enregistreur injecte dans la page.
pub const INSTALL_JS: &str = "function() {
  if (window.__checkmateConsoleCapture) return true;
  const state = { startedAt: performance.now(), total: 0, entries: [] };
  window.__checkmateConsoleCapture = state;
  const describe = (value) => {
    if (value instanceof Error) {
      return value.name + ': ' + value.message;
    }
    try {
      return typeof value === 'string' ? value : JSON.stringify(value);
    } catch (error) {
      return String(value);
    }
  };
  const push = (level, raw) => {
    state.total += 1;
    // Borner le texte avant de le garder en page : une erreur du widget ne doit
    // pas transferer des chaines entieres avant le filtre cote Rust.
    let text = String(raw == null ? '' : raw);
    text = text.replace(/data:\\S+/gi, 'data:<retire>');
    if (text.length > __MAX_TEXT_CHARS__ * 2) {
      let end = __MAX_TEXT_CHARS__ * 2;
      const code = text.charCodeAt(end - 1);
      // Ne pas couper une paire de substitution en deux.
      if (code >= 0xD800 && code <= 0xDBFF) end -= 1;
      text = text.slice(0, end);
    }
    // Couper sur des points de code : une paire coupee ferait rejeter tout le
    // JSON de la page par serde_json.
    const points = Array.from(text);
    if (points.length > __MAX_TEXT_CHARS__) {
      text = points.slice(0, __MAX_TEXT_CHARS__).join('') + '...';
    }
    // Garder les dernieres entrees : l'erreur qui explique un echec arrive
    // souvent apres une rafale de `log`.
    if (state.entries.length >= __MAX_PAGE_ENTRIES__) {
      state.entries.shift();
    }
    state.entries.push({
      at: Math.round((performance.now() - state.startedAt) * 10) / 10,
      level,
      text
    });
  };
  const levels = {
    log: 'log', info: 'info', warn: 'warning', error: 'error',
    debug: 'debug', assert: 'assert'
  };
  for (const [name, level] of Object.entries(levels)) {
    const original = console[name];
    if (typeof original !== 'function') continue;
    console[name] = function(...args) {
      push(level, args.map(describe).join(' '));
      return original.apply(this, args);
    };
  }
  window.addEventListener('error', (event) => {
    if (event instanceof ErrorEvent) {
      push('exception', event.message);
      return;
    }
    const target = event.target;
    const source = target && (target.src || target.href);
    push('requestfailed', source ? String(source) : 'ressource inconnue');
  }, true);
  window.addEventListener('unhandledrejection', (event) => {
    push('exception', describe(event.reason));
  }, true);
  return true;
}";

const COLLECT_JS: &str = "function() {
  const state = window.__checkmateConsoleCapture;
  if (!state) return null;
  return JSON.stringify({
    total: state.total,
    entries: state.entries.map((entry) => ({
      at: entry.at,
      level: entry.level,
      text: entry.text
    }))
  });
}";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    at_ms: u64,
    level: String,
    text: String,
}

#[derive(Debug, Default, Clone)]
struct Buffer {
    entries: Vec<Entry>,
    dropped: usize,
}

impl Buffer {
    fn push(&mut self, entry: Entry) {
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.remove(0);
            self.dropped += 1;
        }
        self.entries.push(entry);
    }

    fn to_json(&self) -> Value {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "at": entry.at_ms,
                    "level": entry.level,
                    "text": entry.text
                })
            })
            .collect();
        json!({
            "limit": MAX_ENTRIES,
            "kept": entries.len(),
            "dropped": self.dropped,
            "entries": entries
        })
    }
}

/// Capture en cours, arretee par [`ConsoleCapture::finish`].
#[derive(Debug)]
pub struct ConsoleCapture {
    buffer: Arc<Mutex<Buffer>>,
    urls: Arc<Mutex<HashMap<String, String>>>,
    started: Instant,
    /// Decalage entre l'origine CDP et le demarrage du script de page.
    page_origin_ms: u64,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ConsoleCapture {
    /// Installe l'enregistreur de page et branche le flux reseau.
    pub async fn start(page: &Page) -> Self {
        let mut capture = Self {
            buffer: Arc::new(Mutex::new(Buffer::default())),
            urls: Arc::new(Mutex::new(HashMap::new())),
            started: Instant::now(),
            page_origin_ms: 0,
            tasks: Vec::new(),
        };
        let function = INSTALL_JS
            .replace("__MAX_PAGE_ENTRIES__", &MAX_PAGE_ENTRIES.to_string())
            .replace("__MAX_TEXT_CHARS__", &MAX_TEXT_CHARS.to_string());
        let _ = session::evaluate(page, &function, Vec::new()).await;
        // `started` precede le demarrage du script : sans ce decalage, les
        // horodatages de page et de CDP ne partagent pas la meme origine.
        capture.page_origin_ms = elapsed_ms(capture.started);
        let _ = page.execute(NetworkEnableParams::default()).await;
        capture.spawn_requests(page).await;
        capture
    }

    async fn spawn_requests(&mut self, page: &Page) {
        let Ok(mut sent) = page.event_listener::<EventRequestWillBeSent>().await else {
            return;
        };
        let urls = Arc::clone(&self.urls);
        self.tasks.push(tokio::spawn(async move {
            while let Some(event) = sent.next().await {
                if let Ok(mut urls) = urls.lock() {
                    if urls.len() >= MAX_URLS {
                        urls.clear();
                    }
                    urls.insert(
                        event.request_id.as_ref().to_owned(),
                        sanitize(&event.request.url),
                    );
                }
            }
        }));
        let Ok(mut failed) = page.event_listener::<EventLoadingFailed>().await else {
            return;
        };
        let buffer = Arc::clone(&self.buffer);
        let urls = Arc::clone(&self.urls);
        let started = self.started;
        self.tasks.push(tokio::spawn(async move {
            while let Some(event) = failed.next().await {
                let url = urls
                    .lock()
                    .ok()
                    .and_then(|urls| urls.get(event.request_id.as_ref()).cloned())
                    .unwrap_or_else(|| "url inconnue".to_owned());
                let entry = Entry {
                    at_ms: elapsed_ms(started),
                    level: "requestfailed".to_owned(),
                    text: sanitize(&format!(
                        "{} {} ({:?})",
                        event.error_text, url, event.r#type
                    )),
                };
                if let Ok(mut buffer) = buffer.lock() {
                    buffer.push(entry);
                }
            }
        }));
    }

    /// Arrete la capture, relit la page et rend le journal borne.
    pub async fn finish(self, page: &Page) -> Value {
        let from_page = collect_page(page, self.page_origin_ms).await;
        for task in &self.tasks {
            task.abort();
        }
        self.buffer
            .lock()
            .map_or(Value::Null, |buffer| merge(buffer.clone(), from_page))
    }
}

impl Drop for ConsoleCapture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Entrees lues dans la page, avec le nombre d'entrees evincees cote page.
#[derive(Debug, Default)]
struct PageCapture {
    entries: Vec<Entry>,
    dropped: usize,
}

async fn collect_page(page: &Page, origin_ms: u64) -> PageCapture {
    let value = session::evaluate(page, COLLECT_JS, Vec::new())
        .await
        .unwrap_or(Value::Null);
    let Some(state) = value
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
    else {
        return PageCapture::default();
    };
    let total = state.get("total").and_then(Value::as_u64).unwrap_or(0);
    let mut capture = state.get("entries").and_then(Value::as_array).map_or_else(
        PageCapture::default,
        |entries| {
            let entries: Vec<Entry> = entries
                .iter()
                .filter_map(|entry| {
                    Some(Entry {
                        at_ms: relative_ms(entry.get("at")?)? + origin_ms,
                        level: entry.get("level")?.as_str()?.to_owned(),
                        text: sanitize(entry.get("text")?.as_str()?),
                    })
                })
                .collect();
            PageCapture {
                entries,
                dropped: 0,
            }
        },
    );
    capture.dropped = usize::try_from(total)
        .unwrap_or(usize::MAX)
        .saturating_sub(capture.entries.len());
    capture
}

/// Horodatage page en millisecondes, jamais negatif.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn relative_ms(value: &Value) -> Option<u64> {
    Some(value.as_f64()?.max(0.0).round() as u64)
}

fn merge(cdp: Buffer, mut from_page: PageCapture) -> Value {
    let mut entries = cdp.entries;
    entries.append(&mut from_page.entries);
    entries.sort_by_key(|entry| entry.at_ms);
    // Garder les evenements les plus recents : une erreur tardive explique
    // souvent mieux un echec qu'une rafale de `log` au demarrage.
    let excess = entries.len().saturating_sub(MAX_ENTRIES);
    entries.drain(..excess);
    let dropped = cdp.dropped + from_page.dropped + excess;
    Buffer { entries, dropped }.to_json()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Cles dont la valeur est masquee avant ecriture dans le diagnostic.
///
/// Les plus longues passent en premier pour que `access_token` ne soit pas
/// coupe par `token`.
const SECRET_KEYS: &[&str] = &[
    "authorization",
    "access_token",
    "refresh_token",
    "id_token",
    "set-cookie",
    "phpsessid",
    "csrftoken",
    "csrf_token",
    "sessionid",
    "password",
    "passwd",
    "session",
    "secret",
    "apikey",
    "api_key",
    "api-key",
    "token",
    "cookie",
    "auth",
    "pwd",
];

/// Retire les data URL et tronque un texte trop long.
pub fn sanitize(text: &str) -> String {
    let redacted = redact_credentials(text);
    let mut output = String::with_capacity(redacted.len().min(MAX_TEXT_CHARS));
    let mut rest = redacted.as_str();
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(index) = lower.find("data:") else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..index]);
        output.push_str("data:<retire>");
        let tail = &rest[index..];
        let end = tail
            .find(|character: char| {
                character.is_whitespace() || character == '"' || character == '\''
            })
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    if output.chars().count() > MAX_TEXT_CHARS {
        let mut truncated: String = output.chars().take(MAX_TEXT_CHARS).collect();
        truncated.push_str("...");
        return truncated;
    }
    output
}

/// Masque la valeur qui suit une cle d'identifiant (`cle=valeur`, `cle: valeur`).
fn redact_credentials(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().map(char::to_ascii_lowercase).collect();
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < chars.len() {
        if index > 0 && lower[index - 1].is_ascii_alphanumeric() {
            index += 1;
            continue;
        }
        let Some(key) = SECRET_KEYS
            .iter()
            .find(|key| starts_with_at(&lower, index, key))
        else {
            index += 1;
            continue;
        };
        let key_len = key.chars().count();
        let mut cursor = index + key_len;
        let limit = cursor + 4;
        let mut separator = None;
        while cursor < chars.len() && cursor <= limit {
            match chars[cursor] {
                '=' | ':' => {
                    separator = Some(cursor);
                    break;
                }
                '"' | '\'' | ' ' => cursor += 1,
                _ => break,
            }
        }
        let Some(separator) = separator else {
            index += key_len;
            continue;
        };
        let mut value_start = separator + 1;
        while value_start < chars.len() && chars[value_start] == ' ' {
            value_start += 1;
        }
        let mut end = if matches!(chars.get(value_start), Some('"' | '\'')) {
            // Valeur entre guillemets : consommer jusqu'au guillemet fermant,
            // echappements compris.
            quoted_end(&chars, value_start)
        } else {
            unquoted_end(&chars, value_start)
        };
        if matches!(*key, "authorization" | "auth")
            && !matches!(chars.get(value_start), Some('"' | '\''))
        {
            end = authorization_end(&chars, value_start, end);
        }
        if end == value_start {
            index = separator + 1;
            continue;
        }
        output.extend(&chars[copied..value_start]);
        output.push_str("<masque>");
        copied = end;
        index = end;
    }
    output.extend(&chars[copied..]);
    output
}

fn starts_with_at(haystack: &[char], start: usize, needle: &str) -> bool {
    needle
        .chars()
        .enumerate()
        .all(|(offset, expected)| haystack.get(start + offset) == Some(&expected))
}

/// Index qui suit le guillemet fermant, ou la fin du texte s'il manque.
fn quoted_end(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut index = start + 1;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            character if character == quote => return index + 1,
            _ => index += 1,
        }
    }
    chars.len()
}

fn unquoted_end(chars: &[char], start: usize) -> usize {
    let mut end = start;
    while end < chars.len() && !is_value_end(chars[end]) {
        end += 1;
    }
    end
}

/// Etend une valeur `Bearer` ou `Basic` au jeton qui la suit.
fn authorization_end(chars: &[char], value_start: usize, fallback: usize) -> usize {
    let scheme: String = chars[value_start..fallback].iter().collect();
    if !scheme.eq_ignore_ascii_case("bearer") && !scheme.eq_ignore_ascii_case("basic") {
        return fallback;
    }
    let mut start = fallback;
    while start < chars.len() && chars[start] == ' ' {
        start += 1;
    }
    let end = unquoted_end(chars, start);
    if end > start { end } else { fallback }
}

fn is_value_end(character: char) -> bool {
    character.is_whitespace()
        || character.is_control()
        || matches!(character, '&' | '"' | '\'' | ',' | ';' | ')' | ']' | '}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(level: &str, text: &str) -> Entry {
        Entry {
            at_ms: 0,
            level: level.to_owned(),
            text: sanitize(text),
        }
    }

    #[test]
    fn borne_le_tampon_a_cinquante_entrees() {
        let mut buffer = Buffer::default();
        for index in 0..MAX_ENTRIES + 7 {
            buffer.push(entry("log", &format!("entree {index}")));
        }
        let json = buffer.to_json();
        assert_eq!(json["kept"], MAX_ENTRIES);
        assert_eq!(json["dropped"], 7);
        assert_eq!(
            json["entries"].as_array().expect("entrees").len(),
            MAX_ENTRIES
        );
        assert_eq!(json["entries"][0]["text"], "entree 7");
    }

    #[test]
    fn retire_les_data_url_et_tronque_les_valeurs_longues() {
        let text = sanitize("image data:image/png;base64,AAAAABBBBBCCCC fin");
        assert!(!text.contains("AAAAA"));
        assert!(text.contains("data:<retire>"));
        assert!(text.ends_with("fin"));
        let long = sanitize(&"a".repeat(MAX_TEXT_CHARS + 40));
        assert_eq!(long.chars().count(), MAX_TEXT_CHARS + 3);
        assert!(long.ends_with("..."));
    }

    #[test]
    fn fusionne_les_sources_dans_l_ordre_et_borne_le_total() {
        let mut cdp = Buffer::default();
        cdp.push(Entry {
            at_ms: 30,
            level: "requestfailed".to_owned(),
            text: sanitize("net::ERR_FAILED"),
        });
        let mut page: Vec<Entry> = (0..10)
            .map(|index| Entry {
                at_ms: 1,
                level: "log".to_owned(),
                text: format!("page {index}"),
            })
            .collect();
        page.push(Entry {
            at_ms: 5,
            level: "error".to_owned(),
            text: "widget casse".to_owned(),
        });
        let json = merge(
            cdp,
            PageCapture {
                entries: page,
                dropped: 0,
            },
        );
        let entries = json["entries"].as_array().expect("entrees");
        assert_eq!(entries.len(), 12);
        assert_eq!(entries[0]["level"], "log");
        assert_eq!(entries[10]["level"], "error");
        assert_eq!(entries.last().expect("derniere")["level"], "requestfailed");
        assert_eq!(json["dropped"], 0);
    }

    #[test]
    fn enregistre_les_trois_familles_d_evenements() {
        for line in [
            "console[name]",
            "window.addEventListener('error'",
            "requestfailed",
            "unhandledrejection",
            "performance.now()",
        ] {
            assert!(INSTALL_JS.contains(line), "element absent : {line}");
        }
    }

    #[test]
    fn compte_les_entrees_evincees_cote_page() {
        let entries: Vec<Entry> = (0..MAX_ENTRIES + 3)
            .map(|index| Entry {
                at_ms: u64::try_from(index).unwrap_or(0),
                level: "log".to_owned(),
                text: format!("page {index}"),
            })
            .collect();
        let json = merge(
            Buffer::default(),
            PageCapture {
                entries,
                dropped: 120,
            },
        );
        assert_eq!(json["kept"], MAX_ENTRIES);
        assert_eq!(json["dropped"], 123);
        assert_eq!(json["entries"][0]["text"], "page 3");
    }

    #[test]
    fn borne_le_texte_avant_de_le_garder_en_page() {
        for line in [
            "__MAX_TEXT_CHARS__",
            "slice(0, __MAX_TEXT_CHARS__)",
            "state.entries.shift()",
            "data:<retire>",
        ] {
            assert!(INSTALL_JS.contains(line), "element absent : {line}");
        }
    }

    #[test]
    fn masque_les_identifiants_avant_ecriture() {
        assert_eq!(
            sanitize("password=hunter2&next=1"),
            "password=<masque>&next=1"
        );
        assert_eq!(sanitize("token=abc"), "token=<masque>");
        assert_eq!(sanitize("password=\"hunter2\""), "password=<masque>");
        assert_eq!(
            sanitize("Authorization: Bearer example-token"),
            "Authorization: <masque>"
        );
        assert_eq!(
            sanitize("Error: auth: Basic dXNlcg=="),
            "Error: auth: <masque>"
        );
        assert!(sanitize("Cookie: PHPSESSID=abcd; lang=fr").contains("<masque>"));
        assert_eq!(sanitize("il a dit bonjour"), "il a dit bonjour");
        assert_eq!(
            sanitize("https://x/?user=a&sessionid=secret"),
            "https://x/?user=a&sessionid=<masque>"
        );
    }

    #[test]
    fn retire_les_data_url_en_majuscules() {
        let text = sanitize("DATA:image/png;base64,AAAA fin");
        assert!(!text.contains("AAAA"));
        assert!(text.starts_with("data:<retire>"));
    }

    #[test]
    fn un_texte_vide_ou_court_reste_intact() {
        assert_eq!(sanitize("Signature refusee"), "Signature refusee");
        assert_eq!(sanitize(""), "");
    }
}
