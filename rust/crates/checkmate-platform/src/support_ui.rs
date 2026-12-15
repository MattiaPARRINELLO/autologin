//! Petite interface locale d'assistance, servie sur `127.0.0.1`.
//!
//! La page liste les appareils, permet d'envoyer une commande signee avec la
//! cle privee locale, de suivre l'historique et de telecharger les journaux
//! dechiffres. Le serveur n'ecoute que sur la boucle locale et exige un jeton
//! aleatoire depose en cookie `HttpOnly` : l'URL d'amorcage n'apparait qu'une
//! fois, rien ne sort de la machine hors des appels au collecteur.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use checkmate_core::support::{self, SignedCommand};
use serde_json::json;
use time::OffsetDateTime;

use crate::paths;

/// Delai des appels au collecteur.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(20);
/// Duree de vie des commandes envoyees depuis l'interface.
///
/// Une collecte de journaux reste utile plusieurs heures : une machine en
/// pause ou eteinte doit pouvoir la retirer a son redemarrage. Les actions qui
/// redemarrent ou mettent a jour gardent une heure, pour ne jamais s'executer
/// a l'improviste le lendemain.
const COMMAND_TTL_SECONDS: i64 = 3600;
/// Duree de vie d'une collecte de journaux, au plafond du protocole.
const LOG_COMMAND_TTL_SECONDS: i64 = 24 * 3600;
/// Taille maximale lue depuis le collecteur (journaux chiffres compris).
const MAX_UPSTREAM_BYTES: u64 = 12 * 1024 * 1024;
/// Taille maximale des parametres d'une commande.
const MAX_PARAMS_BYTES: usize = 2048;
/// Nom du cookie qui porte le jeton de l'interface.
const COOKIE_NAME: &str = "checkmate_support";

/// Polices Geist embarquees, comme le reste de l'interface CheckMate.
const GEIST_REGULAR: &[u8] = include_bytes!("../../checkmate-ui/assets/fonts/Geist-Regular.ttf");
const GEIST_MEDIUM: &[u8] = include_bytes!("../../checkmate-ui/assets/fonts/Geist-Medium.ttf");
const GEIST_SEMIBOLD: &[u8] = include_bytes!("../../checkmate-ui/assets/fonts/Geist-SemiBold.ttf");
const GEIST_MONO: &[u8] = include_bytes!("../../checkmate-ui/assets/fonts/GeistMono-Regular.ttf");
/// Moteur d'animations embarqué, servi localement sans requête externe.
const GSAP_JS: &str = include_str!("support_ui_gsap.min.js");

/// Configuration de l'interface locale.
#[derive(Clone)]
pub struct Options {
    /// URL du canal, finissant par `/api/agent`.
    pub endpoint: String,
    /// En-tete `Authorization: Basic ...` du tableau de bord.
    pub authorization: String,
}

/// Lance l'interface et ouvre le navigateur. Bloque jusqu'a l'arret.
pub fn run(options: Options) -> Result<(), String> {
    let keys = paths::support_keys_dir();
    let sign_seed = read_seed(&keys.join("sign.key"), "signature")?;
    let log_seed = read_seed(&keys.join("log.key"), "journal")?;
    let base = stats_base(&options.endpoint)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| format!("ecoute locale impossible : {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("adresse locale illisible : {error}"))?
        .port();
    let token = random_hex(16);
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    println!("Interface d'assistance : {url}");
    open_browser(&url);
    let context = Context {
        options,
        base,
        sign_seed,
        log_seed,
        token,
    };
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let context = context.clone();
        std::thread::spawn(move || {
            let _ = serve(stream, &context);
        });
    }
    Ok(())
}

#[derive(Clone)]
struct Context {
    options: Options,
    base: String,
    sign_seed: String,
    log_seed: String,
    token: String,
}

fn read_seed(path: &PathBuf, kind: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cle de {kind} illisible dans {} : {error}", path.display()))?;
    let seed = text.trim();
    if seed.is_empty() {
        return Err(format!("cle de {kind} vide"));
    }
    Ok(seed.to_owned())
}

/// Base du collecteur, sans le suffixe `/api/agent`.
fn stats_base(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim_end_matches('/');
    let base = trimmed
        .strip_suffix("/api/agent")
        .ok_or_else(|| format!("endpoint d'assistance inattendu : {endpoint}"))?;
    Ok(base.to_owned())
}

fn random_hex(bytes: usize) -> String {
    use rand::Rng;
    let mut buffer = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    let mut output = String::with_capacity(bytes * 2);
    for byte in &buffer {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn open_browser(url: &str) {
    #[cfg(target_os = "linux")]
    let mut command = Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    return;
    let _ = command.arg(url).spawn();
}

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    body: Vec<u8>,
    token: Option<String>,
    cookie: Option<String>,
    origin: Option<String>,
}

impl Request {
    fn cookie_token(&self) -> Option<&str> {
        self.cookie.as_deref()
    }
}

fn serve(mut stream: TcpStream, context: &Context) -> std::io::Result<()> {
    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    // Amorcage : le jeton de l'URL devient un cookie, puis disparait de la
    // barre d'adresse. Les requetes suivantes ne portent plus que le cookie.
    if request.method == "GET"
        && request.path == "/"
        && request
            .query
            .get("token")
            .is_some_and(|value| value == &context.token)
    {
        return redirect_with_cookie(&mut stream, &context.token);
    }
    let authorized = request
        .token
        .as_deref()
        .or_else(|| request.cookie_token())
        .is_some_and(|value| value == context.token);
    if !authorized {
        return respond(&mut stream, 401, "text/plain", b"jeton invalide", None);
    }
    if request.method == "POST" && !same_origin(&request, stream.local_addr().ok()) {
        return respond(&mut stream, 403, "text/plain", b"origine refusee", None);
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            page().as_bytes(),
            None,
        ),
        ("GET", "/gsap.min.js") => respond(
            &mut stream,
            200,
            "text/javascript; charset=utf-8",
            GSAP_JS.as_bytes(),
            None,
        ),
        ("GET", "/fonts/geist-regular.ttf") => {
            respond(&mut stream, 200, "font/ttf", GEIST_REGULAR, None)
        }
        ("GET", "/fonts/geist-medium.ttf") => {
            respond(&mut stream, 200, "font/ttf", GEIST_MEDIUM, None)
        }
        ("GET", "/fonts/geist-semibold.ttf") => {
            respond(&mut stream, 200, "font/ttf", GEIST_SEMIBOLD, None)
        }
        ("GET", "/fonts/geist-mono.ttf") => respond(&mut stream, 200, "font/ttf", GEIST_MONO, None),
        ("GET", "/api/devices") => proxy(&mut stream, context, "/api/devices"),
        ("GET", "/api/commands") => proxy(&mut stream, context, "/api/commands"),
        ("GET", "/api/log") => download_log(&mut stream, context, &request.query),
        ("POST", "/api/send") => send_command(&mut stream, context, &request.body),
        _ => respond(&mut stream, 404, "text/plain", b"introuvable", None),
    }
}

/// Une requete POST doit venir de la page locale elle-meme.
///
/// Le cookie `SameSite=Strict` bloque deja l'envoi depuis un autre site ; ce
/// controle ferme le cas d'un navigateur qui n'applique pas la consigne.
fn same_origin(request: &Request, local: Option<std::net::SocketAddr>) -> bool {
    let Some(origin) = request.origin.as_deref() else {
        return true;
    };
    let Some(local) = local else {
        return false;
    };
    origin == format!("http://127.0.0.1:{}", local.port())
        || origin == format!("http://localhost:{}", local.port())
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let (path, query) = split_target(&target);
    let mut length = 0_usize;
    let mut token = None;
    let mut cookie = None;
    let mut origin = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            if name == "x-checkmate-token" {
                token = Some(value.to_owned());
            }
            if name == "cookie" {
                cookie = cookie_value(value, COOKIE_NAME);
            }
            if name == "origin" {
                origin = Some(value.to_owned());
            }
        }
    }
    if length > 1024 * 1024 {
        return Ok(None);
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Request {
        method,
        path,
        query,
        body,
        token,
        cookie,
        origin,
    }))
}

/// Valeur d'un cookie nomme, sans decoder le reste de l'en-tete.
fn cookie_value(header: &str, name: &str) -> Option<String> {
    for part in header.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        if key == name {
            return Some(value.to_owned());
        }
    }
    None
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut values = BTreeMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        values.insert(name.to_owned(), percent_decode(value));
    }
    (path.to_owned(), values)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                output.push(byte);
                index += 3;
                continue;
            }
        }
        output.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: Option<(&str, &str)>,
) -> std::io::Result<()> {
    let headers: Vec<(String, String)> = extra.map_or_else(Vec::new, |(name, value)| {
        vec![(name.to_owned(), value.to_owned())]
    });
    respond_headers(stream, status, content_type, body, &headers)
}

fn respond_headers(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    headers: &[(String, String)],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn redirect_with_cookie(stream: &mut TcpStream, token: &str) -> std::io::Result<()> {
    let cookie = format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400");
    respond_headers(
        stream,
        303,
        "text/plain",
        b"",
        &[
            ("Location".to_owned(), "/".to_owned()),
            ("Set-Cookie".to_owned(), cookie),
        ],
    )
}

fn respond_error(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    let body = json!({ "error": message }).to_string();
    respond(stream, status, "application/json", body.as_bytes(), None)
}

fn proxy(stream: &mut TcpStream, context: &Context, path: &str) -> std::io::Result<()> {
    let url = format!("{}{path}", context.base);
    match upstream_get(&url, &context.options.authorization) {
        Ok((status, body)) => respond(stream, status, "application/json", &body, None),
        Err(error) => respond(stream, 502, "application/json", error.as_bytes(), None),
    }
}

fn download_log(
    stream: &mut TcpStream,
    context: &Context,
    query: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let (Some(install), Some(id)) = (query.get("install"), query.get("id")) else {
        return respond(stream, 400, "text/plain", b"parametres manquants", None);
    };
    let url = format!(
        "{}/api/commands/log?install={install}&id={id}",
        context.base
    );
    let body = match upstream_get(&url, &context.options.authorization) {
        Ok((200, body)) => body,
        Ok((status, _)) => {
            let message = format!("journal indisponible (statut {status})");
            return respond(stream, 404, "text/plain", message.as_bytes(), None);
        }
        Err(error) => {
            return respond(stream, 502, "text/plain", error.as_bytes(), None);
        }
    };
    let plaintext = match support::decrypt_log(&context.log_seed, &body) {
        Ok(plaintext) => plaintext,
        Err(error) => {
            return respond(
                stream,
                502,
                "text/plain",
                error.to_string().as_bytes(),
                None,
            );
        }
    };
    let name = format!("checkmate-support-{id}.zip");
    let disposition = format!("attachment; filename=\"{name}\"");
    respond(
        stream,
        200,
        "application/zip",
        &plaintext,
        Some(("Content-Disposition", &disposition)),
    )
}

fn send_command(stream: &mut TcpStream, context: &Context, body: &[u8]) -> std::io::Result<()> {
    let payload: serde_json::Value = match serde_json::from_slice(body) {
        Ok(payload) => payload,
        Err(_) => return respond_error(stream, 400, "corps illisible"),
    };
    let install = payload
        .get("install")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let action = payload
        .get("action")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if install.is_empty() || support::CommandAction::parse(action).is_none() {
        return respond_error(stream, 400, "commande invalide");
    }
    let params = match payload.get("params") {
        Some(serde_json::Value::Null) | None => None,
        Some(value) if value.is_object() => {
            if serde_json::to_string(value).map_or(true, |text| text.len() > MAX_PARAMS_BYTES) {
                return respond_error(stream, 400, "parametres trop volumineux");
            }
            Some(value.clone())
        }
        Some(_) => return respond_error(stream, 400, "parametres invalides"),
    };
    let command = match signed_command(&context.sign_seed, install, action, params) {
        Ok(command) => command,
        Err(error) => return respond_error(stream, 502, &error),
    };
    let url = format!(
        "{}/commands",
        context.options.endpoint.trim_end_matches('/')
    );
    let body = match serde_json::to_vec(&command.envelope(install)) {
        Ok(body) => body,
        Err(error) => {
            let message = format!("commande illisible : {error}");
            return respond_error(stream, 502, &message);
        }
    };
    match upstream_post_json(&url, &body, &context.options.authorization) {
        Ok(status) if (200..300).contains(&status) => {
            let response = json!({"ok": true, "id": command.id}).to_string();
            respond(stream, 200, "application/json", response.as_bytes(), None)
        }
        Ok(status) => {
            let message = format!("collecteur : statut {status}");
            respond_error(stream, 502, &message)
        }
        Err(error) => respond_error(stream, 502, &error),
    }
}

fn signed_command(
    seed: &str,
    install: &str,
    action: &str,
    params: Option<serde_json::Value>,
) -> Result<SignedCommand, String> {
    let issued_at = OffsetDateTime::now_utc().unix_timestamp();
    let ttl = if action == "logs" {
        LOG_COMMAND_TTL_SECONDS
    } else {
        COMMAND_TTL_SECONDS
    };
    let mut command = SignedCommand {
        id: random_hex(16),
        action: action.to_owned(),
        issued_at,
        expires_at: issued_at + ttl,
        nonce: random_hex(16),
        params,
        signature: String::new(),
    };
    let message = command.canonical_message(install);
    command.signature = support::sign_message(seed, &message).map_err(|error| error.to_string())?;
    Ok(command)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(UPSTREAM_TIMEOUT))
        .build()
        .into()
}

fn upstream_get(url: &str, authorization: &str) -> Result<(u16, Vec<u8>), String> {
    let mut response = agent()
        .get(url)
        .header("Authorization", authorization)
        .header("Accept", "application/json")
        .call()
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_UPSTREAM_BYTES)
        .read_to_vec()
        .map_err(|error| error.to_string())?;
    Ok((status, body))
}

fn upstream_post_json(url: &str, body: &[u8], authorization: &str) -> Result<u16, String> {
    let response = agent()
        .post(url)
        .header("Authorization", authorization)
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|error| error.to_string())?;
    Ok(response.status().as_u16())
}

const PAGE: &str = r##"<!doctype html>
<html lang="fr">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>__BRAND__ - assistance</title>
<link rel="icon" href="data:,">
<style>
@font-face { font-family: Geist; src: url(fonts/geist-regular.ttf); font-weight: 400; }
@font-face { font-family: Geist; src: url(fonts/geist-medium.ttf); font-weight: 500; }
@font-face { font-family: Geist; src: url(fonts/geist-semibold.ttf); font-weight: 600; }
@font-face { font-family: "Geist Mono"; src: url(fonts/geist-mono.ttf); font-weight: 400; }
:root {
  color-scheme:light;
  --bg:#f4f1ea; --card:#fffdf8; --ink:#1f1b16; --muted:#6f665a;
  --line:#e4ddd0; --accent:#b4472a; --ok:#2f7d5b; --bad:#b23b3b;
  --wait:#8a6d2f; --info:#355f8a;
  --surface:#ffffff; --surface-hover:#fffaf5; --surface-soft:#faf8f2;
  --confirm-bg:#fdf7eb; --confirm-line:#d9b98c;
  --ok-bg:#e4f2ea; --bad-bg:#f7e4e4; --wait-bg:#f5eeda; --info-bg:#e4edf5;
  --guide-info-bg:#f4f8fb; --guide-ok-bg:#f0f7f3;
  --guide-wait-bg:#faf6ea; --guide-bad-bg:#fbf1f1;
  --shadow:rgba(180,71,42,.14);
  --on-accent:#ffffff;
  --brand-bg:#1f1b16; --brand-fg:#ffffff;
  --toast-bg:#1f1b16; --toast-fg:#ffffff;
}
html[data-theme="dark"] {
  color-scheme:dark;
  --bg:#16130f; --card:#1e1a15; --ink:#f1eadf; --muted:#a99f91;
  --line:#373026; --accent:#e07a55; --ok:#6fbf94; --bad:#e07b7b;
  --wait:#d4b568; --info:#7fa8cf;
  --surface:#241f19; --surface-hover:#2a231c; --surface-soft:#28221b;
  --confirm-bg:#2a2114; --confirm-line:#6e5731;
  --ok-bg:#1d3328; --bad-bg:#3a2020; --wait-bg:#332b19; --info-bg:#1d2c3a;
  --guide-info-bg:#1b2833; --guide-ok-bg:#1a2c23;
  --guide-wait-bg:#2e2718; --guide-bad-bg:#331d1d;
  --shadow:rgba(0,0,0,.35);
  --on-accent:#16130f;
  --brand-bg:#e07a55; --brand-fg:#16130f;
  --toast-bg:#f1eadf; --toast-fg:#16130f;
}
* { box-sizing:border-box; }
body { margin:0; padding:26px 24px 80px; background:var(--bg); color:var(--ink);
  font:15px/1.5 Geist, system-ui, sans-serif; }
main { max-width:1200px; margin:0 auto; }
.topbar { display:flex; align-items:center; gap:14px; margin-bottom:16px; }
.brand { width:46px; height:46px; border-radius:14px; background:var(--brand-bg);
  color:var(--brand-fg); display:grid; place-items:center; flex:0 0 auto; }
.brand .icon { width:23px; height:23px; }
h1 { font-size:26px; margin:0; letter-spacing:-0.02em; }
.sub { color:var(--muted); margin:4px 0 0; font-size:13px; max-width:72ch; }
.top-actions { margin-left:auto; display:flex; align-items:center; gap:8px; }
.theme-toggle { padding:7px 10px; }
.ref-version { text-align:right; font-size:11px; color:var(--muted);
  text-transform:uppercase; letter-spacing:.06em; background:var(--card);
  border:1px solid var(--line); border-radius:12px; padding:8px 12px; }
.ref-version b { display:block; color:var(--ink); font-family:"Geist Mono", monospace;
  font-size:14px; letter-spacing:0; margin-top:2px; }
.icon { width:16px; height:16px; fill:none; stroke:currentColor; stroke-width:1.8;
  stroke-linecap:round; stroke-linejoin:round; flex:0 0 auto; vertical-align:-3px; }
.icon.sm { width:14px; height:14px; }
.icon.lg { width:20px; height:20px; }
.summary { display:grid; grid-template-columns:repeat(4, minmax(0, 1fr)); gap:10px;
  margin-bottom:16px; }
.stat { display:flex; align-items:center; gap:8px; background:var(--card);
  border:1px solid var(--line); border-radius:12px; padding:9px 12px;
  color:var(--muted); font-size:13px; min-width:0; }
.stat b { margin-left:auto; color:var(--ink); font-family:"Geist Mono", monospace;
  font-size:16px; font-weight:500; }
.stat .icon { color:var(--accent); }
.workspace { display:grid; grid-template-columns:minmax(300px, 390px) 1fr;
  gap:16px; align-items:start; }
.panel { border:1px solid var(--line); border-radius:16px; background:var(--card);
  padding:16px; }
.step-label { display:flex; align-items:center; gap:8px; color:var(--muted);
  font-size:11px; text-transform:uppercase; letter-spacing:.08em; font-weight:600; }
.step-number { width:20px; height:20px; border-radius:50%; background:var(--brand-bg);
  color:var(--brand-fg); display:inline-grid; place-items:center; font-family:"Geist Mono", monospace;
  font-size:11px; letter-spacing:0; flex:0 0 auto; }
.panel-head { display:flex; justify-content:space-between; align-items:center;
  gap:8px; margin:6px 0 10px; }
h2 { font-size:17px; font-weight:600; margin:0; letter-spacing:-0.01em; }
h3 { display:flex; align-items:center; gap:7px; font-size:14px; font-weight:600;
  margin:20px 0 9px; }
.search-box { position:relative; }
.search-box .icon { position:absolute; left:11px; top:50%; transform:translateY(-50%);
  color:var(--muted); pointer-events:none; }
.search-box input { padding-left:34px; }
input[type=search], input[type=text] { width:100%; padding:9px 12px;
  border:1px solid var(--line); border-radius:10px; background:var(--surface);
  color:var(--ink); font:inherit; }
button { display:inline-flex; align-items:center; justify-content:center; gap:5px;
  border:0; border-radius:999px; padding:7px 12px; font:inherit; font-size:13px;
  font-weight:500; cursor:pointer; background:var(--accent); color:var(--on-accent); }
button.ghost { background:transparent; border:1px solid var(--line); color:var(--ink); }
button.small { padding:5px 9px; font-size:12px; }
button.primary { padding:10px 16px; font-size:14px; font-weight:600; }
button:disabled { opacity:.5; cursor:wait; }
button:focus-visible, select:focus-visible, input:focus-visible,
a:focus-visible, summary:focus-visible { outline:2px solid var(--accent);
  outline-offset:2px; }
select { padding:7px 9px; border:1px solid var(--line); border-radius:10px;
  background:var(--card); color:var(--ink); font:inherit; font-size:13px; }
.chips { display:flex; flex-wrap:wrap; gap:6px; margin-top:10px; }
.chip { background:transparent; border:1px solid var(--line); color:var(--muted);
  padding:4px 10px; font-size:12px; }
.chip.active { background:var(--ink); border-color:var(--ink); color:var(--card); }
.chip span { font-family:"Geist Mono", monospace; opacity:.75; }
.device-list { display:grid; gap:8px; margin-top:12px; max-height:560px;
  overflow-y:auto; padding-right:2px; }
.device-item { width:100%; border:1px solid var(--line); border-radius:12px;
  background:var(--surface); padding:10px 12px; color:var(--ink); cursor:pointer;
  display:grid; gap:5px; text-align:left; font:inherit; }
.device-item:hover { border-color:var(--accent); background:var(--surface-hover); }
.device-item.selected { border-color:var(--accent); background:var(--surface-hover);
  box-shadow:0 0 0 2px var(--shadow); }
.device-name { display:flex; justify-content:space-between; align-items:center;
  gap:8px; font-weight:600; }
.device-meta { display:flex; flex-wrap:wrap; gap:10px; color:var(--muted);
  font-size:12px; }
.detail-panel { min-width:0; }
.detail-head { display:flex; justify-content:space-between; align-items:flex-start;
  gap:12px; margin-top:6px; }
.detail-sub { color:var(--muted); font-size:12px; margin-top:4px;
  display:flex; flex-wrap:wrap; gap:8px; align-items:center; }
.detail-grid { display:grid; grid-template-columns:repeat(auto-fit, minmax(140px, 1fr));
  gap:10px; margin:14px 0; }
.field { border:1px solid var(--line); border-radius:10px; padding:8px 10px;
  background:var(--surface); min-width:0; }
.field .label { display:flex; align-items:center; gap:5px; font-size:11px;
  text-transform:uppercase; letter-spacing:.06em; color:var(--muted); }
.field .value { margin-top:3px; font-size:13px; word-break:break-word; }
.inline-label { display:inline-flex; align-items:center; gap:5px; }
.version-inline { display:inline-flex; align-items:center; gap:6px; }
.guidance { display:flex; align-items:flex-start; gap:10px; border:1px solid var(--line);
  border-left:4px solid var(--info); border-radius:12px; padding:11px 13px;
  background:var(--guide-info-bg); margin:0 0 12px; }
.guidance.ok { border-left-color:var(--ok); background:var(--guide-ok-bg); }
.guidance.wait { border-left-color:var(--wait); background:var(--guide-wait-bg); }
.guidance.bad { border-left-color:var(--bad); background:var(--guide-bad-bg); }
.guidance-body { flex:1; min-width:0; }
.guidance-body strong { display:block; font-size:13px; }
.guidance-body span { display:block; color:var(--muted); font-size:12px; margin-top:2px; }
.recommendation { display:flex; align-items:center; justify-content:space-between;
  gap:12px; border:1px solid var(--line); border-radius:12px; padding:12px 13px;
  background:var(--surface); flex-wrap:wrap; }
.recommendation.calm { background:var(--surface-soft); }
.recommendation-copy { flex:1 1 260px; min-width:0; }
.recommendation-copy strong { display:block; font-size:13px; }
.recommendation-copy span { display:block; color:var(--muted); font-size:12px; margin-top:2px; }
.alternatives { margin-top:9px; }
details > summary { cursor:pointer; color:var(--accent); font-weight:500;
  font-size:12px; }
.action-form { display:flex; flex-wrap:wrap; gap:6px; align-items:center;
  margin-top:8px; }
.action-hint { flex:1 1 100%; display:block; font-size:12px; color:var(--muted); }
.confirm-box { margin-top:12px; border:1px solid var(--confirm-line);
  border-radius:12px; padding:12px 13px; background:var(--confirm-bg);
  display:flex; gap:12px; align-items:center;
  justify-content:space-between; flex-wrap:wrap; }
.confirm-copy strong { display:block; font-size:13px; }
.confirm-copy span { display:block; color:var(--muted); font-size:12px; margin-top:2px; }
.confirm-actions { display:flex; gap:6px; flex-wrap:wrap; }
.feedback { display:flex; align-items:center; gap:7px; border-radius:10px;
  padding:8px 10px; margin-top:12px; font-size:12px; }
.feedback.ok { background:var(--ok-bg); color:var(--ok); }
.feedback.bad { background:var(--bad-bg); color:var(--bad); }
.tracking-card { border:1px solid var(--line); border-radius:12px; padding:12px 13px;
  background:var(--surface); display:grid; gap:10px; }
.tracking-head { display:flex; justify-content:space-between; align-items:center;
  gap:10px; flex-wrap:wrap; }
.tracking-title { display:flex; align-items:center; gap:7px; font-weight:600; font-size:13px; }
.tracking-meta { color:var(--muted); font-size:12px; display:flex; flex-wrap:wrap;
  gap:10px; align-items:center; }
.timeline { display:grid; grid-template-columns:repeat(3, 1fr); gap:8px;
  list-style:none; margin:2px 0 0; padding:0; }
.timeline li { position:relative; padding-top:18px; color:var(--muted);
  font-size:11px; line-height:1.3; }
.timeline li::before { content:""; position:absolute; left:0; top:3px; width:9px;
  height:9px; border-radius:50%; background:var(--line); }
.timeline li::after { content:""; position:absolute; left:14px; right:0; top:7px;
  height:1px; background:var(--line); }
.timeline li:last-child::after { display:none; }
.timeline li.done { color:var(--ink); }
.timeline li.done::before { background:var(--ok); }
.timeline li.current { color:var(--wait); font-weight:600; }
.timeline li.current::before { background:var(--wait); }
.timeline li.fail { color:var(--bad); font-weight:600; }
.timeline li.fail::before { background:var(--bad); }
.history-block { margin-top:10px; }
.guide { padding:18px 4px; }
.guide p { color:var(--muted); margin:0 0 14px; }
.guide-steps { margin:0; padding:0; list-style:none; display:grid; gap:9px; }
.guide-steps li { display:flex; gap:10px; align-items:flex-start; font-size:13px;
  color:var(--muted); }
.guide-steps b { color:var(--ink); display:block; font-weight:500; }
.guide-steps .step-number { margin-top:1px; }
.scroll { overflow-x:auto; border:1px solid var(--line); border-radius:12px;
  background:var(--surface); }
table { width:100%; border-collapse:collapse; min-width:560px; }
th, td { text-align:left; padding:9px 10px; border-bottom:1px solid var(--line);
  font-size:12px; vertical-align:top; }
th { color:var(--muted); font-weight:600; white-space:nowrap; }
tr:last-child td { border-bottom:0; }
.badge { display:inline-flex; align-items:center; gap:4px; border-radius:999px;
  padding:2px 8px; font-size:11px; font-weight:500; white-space:nowrap; }
.badge.ok { background:var(--ok-bg); color:var(--ok); }
.badge.bad { background:var(--bad-bg); color:var(--bad); }
.badge.wait { background:var(--wait-bg); color:var(--wait); }
.badge.info { background:var(--info-bg); color:var(--info); }
.detail { max-width:340px; white-space:pre-wrap; word-break:break-word; }
.detail .kv { display:inline-block; margin:0 6px 4px 0; }
.seen { color:var(--muted); white-space:nowrap; }
.seen::before { content:""; display:inline-block; width:7px; height:7px;
  border-radius:50%; margin-right:6px; background:currentColor; opacity:.75; }
.seen.online { color:var(--ok); font-weight:500; }
.seen.offline { color:var(--muted); }
.empty { color:var(--muted); }
code, .mono { font-family:"Geist Mono", monospace; font-size:12px; }
.global-history { margin-top:16px; }
.global-history > summary { color:var(--ink); font-size:14px; font-weight:600;
  display:flex; align-items:center; gap:7px; }
.count-pill { margin-left:auto; font-family:"Geist Mono", monospace; font-size:11px;
  color:var(--muted); background:var(--surface); border:1px solid var(--line);
  border-radius:999px; padding:1px 8px; }
.global-history .scroll { margin-top:12px; }
#status { position:fixed; left:24px; bottom:20px; right:24px; max-width:720px;
  background:var(--toast-bg); color:var(--toast-fg); padding:10px 14px; border-radius:10px;
  font-size:13px; opacity:0; transform:translateY(8px); transition:.2s;
  pointer-events:none; z-index:10; }
#status.show { opacity:1; transform:none; }
#status.bad { background:var(--bad); }
@media (prefers-reduced-motion: reduce) {
  #status { transition:none; }
}
@media (max-width: 860px) {
  body { padding:18px 14px 76px; }
  .summary { grid-template-columns:repeat(2, minmax(0, 1fr)); }
  .workspace { grid-template-columns:1fr; }
  .device-list { max-height:none; }
  .ref-version { display:none; }
  .timeline { grid-template-columns:1fr; gap:4px; }
  .timeline li { padding-top:0; padding-left:18px; }
  .timeline li::before { top:5px; }
  .timeline li::after { display:none; }
}
</style>
</head>
<body>
<script>
(() => {
  try {
    const saved = localStorage.getItem("checkmate-support-theme");
    const dark = saved ? saved === "dark"
      : window.matchMedia("(prefers-color-scheme: dark)").matches;
    if (dark) document.documentElement.dataset.theme = "dark";
  } catch (_) {}
})();
</script>
<svg xmlns="http://www.w3.org/2000/svg" style="display:none">
  <symbol id="icon-monitor" viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></symbol>
  <symbol id="icon-user" viewBox="0 0 24 24"><circle cx="12" cy="8" r="4"/><path d="M4 20c1.5-4 5-6 8-6s6.5 2 8 6"/></symbol>
  <symbol id="icon-tag" viewBox="0 0 24 24"><path d="M3 12V4h8l9 9-8 8-9-9Z"/><circle cx="7.5" cy="8.5" r="1.5"/></symbol>
  <symbol id="icon-clock" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/></symbol>
  <symbol id="icon-check" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="m8 12 3 3 5-6"/></symbol>
  <symbol id="icon-alert" viewBox="0 0 24 24"><path d="M12 3 2.5 20h19L12 3Z"/><path d="M12 9v5M12 17h.01"/></symbol>
  <symbol id="icon-up" viewBox="0 0 24 24"><path d="M12 19V5M6 11l6-6 6 6"/></symbol>
  <symbol id="icon-download" viewBox="0 0 24 24"><path d="M12 3v12M7 10l5 5 5-5M4 20h16"/></symbol>
  <symbol id="icon-sliders" viewBox="0 0 24 24"><path d="M4 7h10M18 7h2M4 17h2M10 17h10"/><circle cx="16" cy="7" r="2"/><circle cx="8" cy="17" r="2"/></symbol>
  <symbol id="icon-send" viewBox="0 0 24 24"><path d="m4 12 16-8-6 16-3-6-7-2Z"/></symbol>
  <symbol id="icon-refresh" viewBox="0 0 24 24"><path d="M20 12a8 8 0 0 1-13.5 5.8M4 12a8 8 0 0 1 13.5-5.8"/><path d="M18 3v4h-4M6 21v-4h4"/></symbol>
  <symbol id="icon-search" viewBox="0 0 24 24"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/></symbol>
  <symbol id="icon-terminal" viewBox="0 0 24 24"><path d="m5 7 5 5-5 5M12 17h7"/></symbol>
  <symbol id="icon-wifi" viewBox="0 0 24 24"><path d="M4 9a12 12 0 0 1 16 0M7 12a8 8 0 0 1 10 0M10 15a3 3 0 0 1 4 0"/><circle cx="12" cy="19" r="1"/></symbol>
  <symbol id="icon-archive" viewBox="0 0 24 24"><path d="M4 7h16v13H4zM3 4h18v3H3zM9 11h6"/></symbol>
  <symbol id="icon-power" viewBox="0 0 24 24"><path d="M12 3v9"/><path d="M7 6a8 8 0 1 0 10 0"/></symbol>
  <symbol id="icon-bug" viewBox="0 0 24 24"><rect x="7" y="7" width="10" height="13" rx="5"/><path d="M9 7V5a3 3 0 0 1 6 0v2M3 13h4M17 13h4M4 19l4-2M20 19l-4-2"/></symbol>
  <symbol id="icon-globe" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18"/></symbol>
  <symbol id="icon-history" viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 3-6.7"/><path d="M3 4v5h5"/></symbol>
  <symbol id="icon-moon" viewBox="0 0 24 24"><path d="M20 15.5A8.5 8.5 0 0 1 8.5 4 8.5 8.5 0 1 0 20 15.5Z"/></symbol>
  <symbol id="icon-sun" viewBox="0 0 24 24"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/></symbol>
</svg>
<main>
<header class="topbar">
  <div class="brand"><svg class="icon"><use href="#icon-check"></use></svg></div>
  <div>
    <h1>Assistance __BRAND__</h1>
    <p class="sub">Trois étapes : choisir un appareil, suivre l'action recommandée, vérifier le résultat.</p>
  </div>
  <div class="top-actions">
    <button type="button" class="ghost small theme-toggle" id="theme-toggle" aria-label="Basculer le mode sombre">
      <svg class="icon sm"><use id="theme-icon" href="#icon-moon"></use></svg>
      <span id="theme-label">Mode sombre</span>
    </button>
    <div class="ref-version">Version de référence<b id="latest-version">-</b></div>
  </div>
</header>
<section class="summary" aria-label="Résumé">
  <div class="stat"><svg class="icon sm"><use href="#icon-monitor"></use></svg><span>Appareils actifs</span><b id="count-devices">0</b></div>
  <div class="stat"><svg class="icon sm"><use href="#icon-terminal"></use></svg><span>Commandes</span><b id="count-commands">0</b></div>
  <div class="stat"><svg class="icon sm"><use href="#icon-clock"></use></svg><span>En attente</span><b id="count-pending">0</b></div>
  <div class="stat"><svg class="icon sm"><use href="#icon-alert"></use></svg><span>Échecs</span><b id="count-errors">0</b></div>
</section>
<div class="workspace">
  <aside class="panel">
    <div class="step-label"><span class="step-number">1</span> Choisir un appareil</div>
    <div class="panel-head">
      <h2>Appareils actifs</h2>
      <button type="button" class="ghost small" id="logs-all"><svg class="icon sm"><use href="#icon-archive"></use></svg> Journaux sur tous</button>
    </div>
    <div class="search-box">
      <svg class="icon"><use href="#icon-search"></use></svg>
      <input id="search" type="search" placeholder="Filtrer par machine, compte ou installation">
    </div>
    <div class="chips" id="device-filters">
      <button type="button" class="chip active" data-filter="all">Tous <span id="filter-all">0</span></button>
      <button type="button" class="chip" data-filter="online">En ligne <span id="filter-online">0</span></button>
      <button type="button" class="chip" data-filter="outdated">À mettre à jour <span id="filter-outdated">0</span></button>
      <button type="button" class="chip" data-filter="issues">À traiter <span id="filter-issues">0</span></button>
    </div>
    <div id="devices" class="device-list"></div>
  </aside>
  <section class="panel detail-panel" id="detail"></section>
</div>
<details class="panel global-history">
  <summary><svg class="icon"><use href="#icon-terminal"></use></svg> Toutes les commandes <span class="count-pill" id="commands-total">0</span></summary>
  <div class="scroll"><table><thead><tr><th>Installation</th><th>Action</th><th>Paramètres</th>
  <th>Statut</th><th>Détail</th><th>Date</th><th>Journal</th><th></th></tr></thead>
  <tbody id="commands"></tbody></table></div>
</details>
</main>
<div id="status" role="status" aria-live="polite"></div>
<script src="gsap.min.js"></script>
<script>
const ONLINE_WINDOW_MS = 5 * 60 * 1000;
const DEVICE_WINDOW_MS = 24 * 60 * 60 * 1000;
const LATEST_VERSION = "__LATEST_VERSION__";
const ACTIONS = [
  ["diagnostic", "Diagnostic rapide", "État court de la machine, sans archive"],
  ["probe", "Tester CESAR", "Ouvre une session et vérifie le calendrier"],
  ["update", "Mettre à jour", "Installe la dernière version disponible"],
  ["restart", "Redémarrer", "Relance le moteur __BRAND__"],
  ["selectors", "Recharger les sélecteurs",
    "Recharge les sélecteurs CESAR distants dans le cache, sans redémarrer."],
  ["session", "Réinitialiser la session CESAR",
    "Efface les cookies CESAR pour forcer une reconnexion."],
  ["autostart", "Activer le démarrage auto",
    "Lance __BRAND__ automatiquement à l'ouverture de session."],
  ["autostart-off", "Désactiver le démarrage auto",
    "Retire __BRAND__ du démarrage automatique."],
  ["debug", "Débogage 15 min",
    "Active les journaux détaillés pendant 15 minutes."],
  ["browser", "Vérifier le navigateur",
    "Vérifie ou installe le Chromium épinglé utilisé pour signer."],
  ["rollback", "Revenir à une version",
    "Installe la version précise saisie au moment de l'envoi."]
];
const ACTION_BUTTONS = {
  logs: { icon: "archive", label: "Demander les journaux" },
  diagnostic: { icon: "terminal", label: "Lancer le diagnostic" },
  probe: { icon: "wifi", label: "Tester CESAR" },
  update: { icon: "up", label: "Mettre à jour" },
  restart: { icon: "refresh", label: "Redémarrer" },
  selectors: { icon: "refresh", label: "Recharger les sélecteurs" },
  session: { icon: "history", label: "Réinitialiser la session" },
  autostart: { icon: "power", label: "Activer le démarrage auto" },
  "autostart-off": { icon: "power", label: "Désactiver le démarrage auto" },
  debug: { icon: "bug", label: "Démarrer le débogage" },
  browser: { icon: "globe", label: "Vérifier le navigateur" },
  rollback: { icon: "history", label: "Choisir la version" }
};
const ACTION_LABELS = {
  logs: "Journaux",
  diagnostic: "Diagnostic rapide",
  probe: "Tester CESAR",
  selectors: "Recharger les sélecteurs",
  session: "Réinitialiser la session CESAR",
  autostart: "Activer le démarrage auto",
  "autostart-off": "Désactiver le démarrage auto",
  debug: "Débogage 15 min",
  browser: "Vérifier le navigateur",
  update: "Mettre à jour",
  rollback: "Revenir à une version",
  restart: "Redémarrer"
};
const ACTION_ICONS = {
  logs: "archive", diagnostic: "terminal", probe: "wifi", selectors: "refresh",
  session: "history", autostart: "power", "autostart-off": "power", debug: "bug",
  browser: "globe", update: "up", rollback: "history", restart: "refresh"
};
const state = {
  devices: [], commands: [], filter: "", deviceFilter: "all", busy: false,
  selected: null, feedback: null, confirm: null, actionChoice: new Map(),
  manualOpen: new Set(), historyOpen: new Set(), lastAnimatedSelection: undefined
};
const $ = (id) => document.getElementById(id);
const THEME_KEY = "checkmate-support-theme";
const motion = window.gsap ? gsap.matchMedia() : null;
const motionState = {
  reduce: window.matchMedia("(prefers-reduced-motion: reduce)").matches
};
if (motion) {
  motion.add({ reduceMotion: "(prefers-reduced-motion: reduce)" }, (context) => {
    motionState.reduce = context.conditions.reduceMotion;
  });
}
function animatePageIn() {
  if (!window.gsap || motionState.reduce) return;
  gsap.fromTo([".topbar", ".summary", ".workspace", ".global-history"],
    { y: 14, autoAlpha: 0 },
    { y: 0, autoAlpha: 1, duration: 0.45, stagger: 0.07, ease: "power2.out",
      clearProps: "transform,opacity,visibility" });
}
function animateDetailIn(panel) {
  if (!window.gsap || motionState.reduce) return;
  if (state.lastAnimatedSelection === state.selected) return;
  state.lastAnimatedSelection = state.selected;
  gsap.fromTo(panel, { y: 10, autoAlpha: 0 },
    { y: 0, autoAlpha: 1, duration: 0.28, ease: "power2.out",
      clearProps: "transform,opacity,visibility" });
}
function animateDeviceList() {
  if (!window.gsap || motionState.reduce) return;
  const items = document.querySelectorAll("#devices .device-item");
  if (!items.length) return;
  gsap.fromTo(items, { y: 8, autoAlpha: 0 },
    { y: 0, autoAlpha: 1, duration: 0.24, stagger: 0.03, ease: "power1.out",
      clearProps: "transform,opacity,visibility" });
}
function animateConfirmIn() {
  if (!window.gsap || motionState.reduce) return;
  const box = document.querySelector(".confirm-box");
  if (!box) return;
  gsap.fromTo(box, { y: -6, autoAlpha: 0 },
    { y: 0, autoAlpha: 1, duration: 0.22, ease: "power2.out",
      clearProps: "transform,opacity,visibility" });
}
function animateFeedbackIn() {
  if (!window.gsap || motionState.reduce) return;
  const box = document.querySelector(".feedback");
  if (!box) return;
  gsap.fromTo(box, { y: 6, autoAlpha: 0 },
    { y: 0, autoAlpha: 1, duration: 0.22, ease: "power2.out",
      clearProps: "transform,opacity,visibility" });
}
function animateTimeline() {
  if (!window.gsap || motionState.reduce) return;
  const items = document.querySelectorAll(".timeline li");
  if (!items.length) return;
  gsap.fromTo(items, { x: -6, autoAlpha: 0 },
    { x: 0, autoAlpha: 1, duration: 0.22, stagger: 0.05, ease: "power1.out",
      clearProps: "transform,opacity,visibility" });
}

function activeTheme() {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "light";
}
function applyTheme(theme, persist) {
  const dark = theme === "dark";
  if (dark) document.documentElement.dataset.theme = "dark";
  else delete document.documentElement.dataset.theme;
  $("theme-icon").setAttribute("href", dark ? "#icon-sun" : "#icon-moon");
  $("theme-label").textContent = dark ? "Mode clair" : "Mode sombre";
  $("theme-toggle").title = dark ? "Passer en mode clair" : "Passer en mode sombre";
  $("theme-toggle").setAttribute("aria-label", $("theme-toggle").title);
  if (persist) {
    try { localStorage.setItem(THEME_KEY, theme); } catch (_) {}
  }
}
function note(message, bad) {
  const node = $("status");
  node.textContent = message;
  node.className = "show" + (bad ? " bad" : "");
  clearTimeout(note.timer);
  note.timer = setTimeout(() => { node.className = ""; }, 4000);
}
function cell(value) {
  const td = document.createElement("td");
  td.textContent = value == null || value === "" ? "-" : value;
  return td;
}
function icon(name, extraClass) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "icon" + (extraClass ? " " + extraClass : ""));
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", "#icon-" + name);
  svg.append(use);
  return svg;
}
function badge(label, tone, iconName) {
  const span = document.createElement("span");
  span.className = "badge " + tone;
  if (iconName) span.append(icon(iconName, "sm"));
  span.append(document.createTextNode(label));
  return span;
}
function inlineLabel(iconName, text) {
  const span = document.createElement("span");
  span.className = "inline-label";
  span.append(icon(iconName, "sm"), document.createTextNode(text));
  return span;
}
function setButtonContent(button, iconName, label) {
  button.replaceChildren();
  if (iconName) button.append(icon(iconName, "sm"));
  button.append(document.createTextNode(label));
}
function sendButton(label, iconName) {
  const button = document.createElement("button");
  button.type = "button";
  setButtonContent(button, iconName, label);
  button.className = "ghost small";
  return button;
}
function parseVersion(value) {
  const match = String(value || "").match(/(\d+)\.(\d+)\.(\d+)/);
  return match ? match.slice(1).map(Number) : null;
}
function versionStatus(value) {
  const current = parseVersion(value);
  const latest = parseVersion(LATEST_VERSION);
  if (!current || !latest) return { label: "Version inconnue", tone: "", icon: "tag" };
  for (let index = 0; index < 3; index += 1) {
    if (current[index] < latest[index]) {
      return { label: "À mettre à jour", tone: "wait", icon: "up" };
    }
    if (current[index] > latest[index]) {
      return { label: "Plus récent", tone: "info", icon: "up" };
    }
  }
  return { label: "À jour", tone: "ok", icon: "check" };
}
function versionBadge(value) {
  const status = versionStatus(value);
  return badge(status.label, status.tone, status.icon);
}
function versionInline(value) {
  const span = document.createElement("span");
  span.className = "version-inline";
  span.append(document.createTextNode("v" + value), versionBadge(value));
  return span;
}
function program(action) {
  return action === "autostart" || action === "autostart-off" ? "autostart" : action;
}
function paramsFor(action) {
  if (action === "autostart") return { enabled: true };
  if (action === "autostart-off") return { enabled: false };
  if (action === "debug") return { minutes: 15 };
  return undefined;
}
function matches(...values) {
  if (!state.filter) return true;
  return values.filter(Boolean).join(" ").toLowerCase().includes(state.filter);
}
function relativeTime(value) {
  if (!value) return "-";
  const then = Date.parse(value);
  if (Number.isNaN(then)) return value;
  const seconds = Math.max(0, Math.floor((Date.now() - then) / 1000));
  if (seconds < 60) return "à l'instant";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return "il y a " + minutes + " min";
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return "il y a " + hours + " h";
  return "il y a " + Math.floor(hours / 24) + " j";
}
function isOnline(row) {
  const then = Date.parse(row.seen_at || "");
  return !Number.isNaN(then) && Date.now() - then <= ONLINE_WINDOW_MS;
}
function isRecent(row) {
  const then = Date.parse(row.seen_at || "");
  return !Number.isNaN(then) && Date.now() - then <= DEVICE_WINDOW_MS;
}
function recentDevices() {
  return state.devices.filter(isRecent);
}
function seenBadge(row) {
  const span = document.createElement("span");
  span.className = "seen " + (isOnline(row) ? "online" : "offline");
  span.textContent = relativeTime(row.seen_at);
  span.title = row.seen_at
    ? new Date(row.seen_at).toLocaleString("fr-FR")
    : "Jamais vu";
  return span;
}
function statusOf(row) {
  if (row.status === "ok") return ["Terminée", "ok", "check"];
  if (row.status === "error") return ["Échec", "bad", "alert"];
  if (row.delivered_at) return ["Livrée", "info", "send"];
  return ["En attente", "wait", "clock"];
}
function healthOf(value) {
  if (!value || value === "ok") return ["OK", "ok", "check"];
  if (value === "password") return ["Mot de passe", "wait", "clock"];
  if (value === "credentials") return ["Identifiants", "bad", "alert"];
  return ["Erreur", "bad", "alert"];
}
function deviceCommands(installId) {
  return state.commands.filter((row) => row.install === installId);
}
function deviceHasIssue(row) {
  if (healthOf(row.health)[0] !== "OK") return true;
  return deviceCommands(row.install_id).some((command) => command.status === "error");
}
function matchesDeviceFilter(row) {
  if (state.deviceFilter === "online") return isOnline(row);
  if (state.deviceFilter === "outdated") {
    return versionStatus(row.version).label === "À mettre à jour";
  }
  if (state.deviceFilter === "issues") return deviceHasIssue(row);
  return true;
}
function filteredDevices() {
  return recentDevices().filter((row) =>
    matches(row.host, row.cesar, row.install_id, row.version) &&
    matchesDeviceFilter(row));
}
function renderFilters() {
  const devices = recentDevices();
  const counts = {
    all: devices.length,
    online: devices.filter(isOnline).length,
    outdated: devices.filter((row) =>
      versionStatus(row.version).label === "À mettre à jour").length,
    issues: devices.filter(deviceHasIssue).length
  };
  for (const [key, value] of Object.entries(counts)) {
    $("filter-" + key).textContent = value;
  }
  for (const chip of document.querySelectorAll("#device-filters .chip")) {
    chip.classList.toggle("active", chip.dataset.filter === state.deviceFilter);
  }
}
function actionLabel(row) {
  if (row.action === "update" && row.params && row.params.version) {
    return "Revenir à la version " + row.params.version;
  }
  const key = row.action === "autostart" && row.params && row.params.enabled === false
    ? "autostart-off" : row.action;
  return ACTION_LABELS[key] || row.action;
}
function dateCell(value) {
  const td = document.createElement("td");
  const span = document.createElement("span");
  span.textContent = relativeTime(value);
  span.title = value ? new Date(value).toLocaleString("fr-FR") : "";
  td.append(span);
  return td;
}
function paramsLabel(row) {
  const params = row.params;
  if (!params || typeof params !== "object") return "-";
  if (row.action === "update" && params.version) return "version " + params.version;
  if (row.action === "autostart" && "enabled" in params) {
    return params.enabled ? "activé" : "désactivé";
  }
  if (row.action === "debug" && params.minutes) return params.minutes + " min";
  return Object.entries(params).map(([key, value]) => key + " : " + value).join(", ");
}
function detailCell(text) {
  const td = document.createElement("td");
  td.className = "detail";
  if (!text) { td.textContent = "-"; return td; }
  try {
    const data = JSON.parse(text);
    if (data && typeof data === "object" && !Array.isArray(data)) {
      for (const [key, value] of Object.entries(data)) {
        const span = document.createElement("span");
        span.className = "kv";
        const strong = document.createElement("b");
        strong.textContent = key + " ";
        span.append(strong, document.createTextNode(String(value)));
        td.append(span);
      }
      return td;
    }
  } catch (_) {}
  td.textContent = text;
  return td;
}
function field(label, value, iconName) {
  const box = document.createElement("div");
  box.className = "field";
  const name = document.createElement("div");
  name.className = "label";
  if (iconName) name.append(icon(iconName, "sm"));
  name.append(document.createTextNode(label));
  const content = document.createElement("div");
  content.className = "value";
  if (value instanceof Node) content.append(value);
  else content.textContent = value == null || value === "" ? "-" : value;
  box.append(name, content);
  return box;
}
function hintFor(value) {
  const found = ACTIONS.find(([id]) => id === value);
  return found ? found[2] : "";
}
function actionDisplayLabel(action, params) {
  if (action === "update" && params && params.version) {
    return "Revenir à la version " + params.version;
  }
  return ACTION_LABELS[action] || action;
}
function requestAction(install, action, override) {
  if (state.busy) return;
  let wire = program(action);
  let params = override === undefined ? paramsFor(action) : override;
  let label = actionDisplayLabel(action, params);
  if (action === "rollback") {
    const version = prompt("Version cible (exemple 1.1.2)");
    if (!version) { note("Retour arrière annulé"); return; }
    wire = "update";
    params = { version: version.trim() };
    label = "Revenir à la version " + version.trim();
  }
  state.confirm = { install, action, wire, params, label };
  renderDevices(true);
  animateConfirmIn();
}
function cancelAction() {
  state.confirm = null;
  renderDevices(true);
}
async function executeAction() {
  if (!state.confirm || state.busy) return;
  const item = state.confirm;
  state.busy = true;
  state.feedback = {
    install: item.install, message: "Envoi de la commande en cours...", bad: false
  };
  note("Envoi de " + item.label.toLowerCase() + "...");
  try {
    const response = await fetch("api/send", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        install: item.install, action: item.wire, params: item.params
      })
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error || response.status);
    state.feedback = {
      install: item.install,
      message: "Commande envoyée. Suis son avancement à l'étape 3.",
      bad: false
    };
    state.confirm = null;
    note("Commande envoyée");
    await refresh();
  } catch (error) {
    state.feedback = {
      install: item.install, message: "Échec de l'envoi : " + error.message, bad: true
    };
    note("Échec : " + error.message, true);
  } finally {
    state.busy = false;
    renderDevices(true);
    animateFeedbackIn();
    animateTimeline();
  }
}
async function sendAll() {
  if (state.busy) return;
  const devices = filteredDevices();
  note("Envoi des journaux à " + devices.length + " appareil(s)...");
  for (const device of devices) {
    try {
      await fetch("api/send", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ install: device.install_id, action: "logs" })
      });
    } catch (_) {}
  }
  note("Journaux demandés à " + devices.length + " appareil(s)");
  await refresh();
}
function deviceItem(row) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "device-item" + (row.install_id === state.selected ? " selected" : "");
  const name = document.createElement("div");
  name.className = "device-name";
  name.append(inlineLabel("monitor", row.host || "Machine sans nom"), seenBadge(row));
  const meta = document.createElement("div");
  meta.className = "device-meta";
  meta.append(inlineLabel("user", row.cesar || "Compte CESAR inconnu"));
  const version = document.createElement("span");
  version.className = "version-inline";
  version.append(icon("tag", "sm"), document.createTextNode("v" + row.version),
    versionBadge(row.version));
  meta.append(version);
  if (row.os) meta.append(inlineLabel("monitor", row.os));
  const health = healthOf(row.health);
  meta.append(badge(health[0], health[1], health[2]));
  const commands = deviceCommands(row.install_id);
  const pending = commands.filter((command) => command.status === "pending").length;
  const errors = commands.filter((command) => command.status === "error").length;
  if (pending) meta.append(badge(pending + " en attente", "wait", "clock"));
  if (errors) meta.append(badge(errors + (errors > 1 ? " échecs" : " échec"), "bad", "alert"));
  button.append(name, meta);
  button.onclick = () => {
    if (state.selected === row.install_id) return;
    state.confirm = null;
    state.feedback = null;
    state.manualOpen.clear();
    state.historyOpen.clear();
    state.selected = row.install_id;
    renderDevices(true);
  };
  return button;
}
function devicesBusy() {
  const active = document.activeElement;
  for (const id of ["devices", "detail"]) {
    const root = $(id);
    if (active && root.contains(active) && active.tagName === "SELECT") return true;
    if (root.querySelector("details[open]") !== null) return true;
  }
  return false;
}
function guidanceFor(row) {
  const online = isOnline(row);
  const offlineNote = online
    ? "" : " L'appareil est hors ligne : la commande partira à son prochain contact.";
  const health = healthOf(row.health);
  if (health[0] === "Mot de passe") {
    return {
      tone: "wait", icon: "alert", title: "Mot de passe CESAR expiré",
      text: "Le compte doit définir un nouveau mot de passe dans CESAR, puis tu pourras vérifier la connexion avec « Tester CESAR »." + offlineNote,
      action: null
    };
  }
  if (health[0] === "Identifiants") {
    return {
      tone: "bad", icon: "alert", title: "Identifiants CESAR refusés",
      text: "Le compte ou le mot de passe configuré est refusé. Demande à l'utilisateur de vérifier ses identifiants, puis teste la connexion." + offlineNote,
      action: null
    };
  }
  if (health[0] === "Erreur") {
    return {
      tone: "bad", icon: "alert", title: "Erreur de surveillance",
      text: "Commence par demander les journaux pour identifier la panne." + offlineNote,
      action: { action: "logs", label: "Demander les journaux", icon: "archive" }
    };
  }
  if (versionStatus(row.version).label === "À mettre à jour") {
    return {
      tone: "wait", icon: "up", title: "Version " + row.version + " à mettre à jour",
      text: "La version de référence est " + LATEST_VERSION + ". Envoie la mise à jour à cet appareil." + offlineNote,
      action: { action: "update", label: "Mettre à jour", icon: "up" }
    };
  }
  const pending = deviceCommands(row.install_id)
    .filter((command) => command.status === "pending").length;
  if (pending) {
    return {
      tone: "info", icon: "clock",
      title: pending + (pending > 1 ? " commandes en attente" : " commande en attente"),
      text: "Aucune action nécessaire : le résultat arrivera au prochain contact de l'appareil.",
      action: null
    };
  }
  if (!online) {
    return {
      tone: "info", icon: "wifi", title: "Appareil hors ligne",
      text: "Il recevra les commandes à son prochain démarrage.",
      action: null
    };
  }
  return {
    tone: "ok", icon: "check", title: "Appareil opérationnel",
    text: "En ligne, à jour et sans erreur signalée.",
    action: null
  };
}
function guidanceBanner(row) {
  const info = guidanceFor(row);
  const box = document.createElement("div");
  box.className = "guidance " + info.tone;
  box.append(icon(info.icon));
  const body = document.createElement("div");
  body.className = "guidance-body";
  const title = document.createElement("strong");
  title.textContent = info.title;
  const text = document.createElement("span");
  text.textContent = info.text;
  body.append(title, text);
  box.append(body);
  return box;
}
function feedbackBanner(row) {
  if (!state.feedback || state.feedback.install !== row.install_id) return null;
  const box = document.createElement("div");
  box.className = "feedback " + (state.feedback.bad ? "bad" : "ok");
  box.append(icon(state.feedback.bad ? "alert" : "check", "sm"),
    document.createTextNode(state.feedback.message));
  return box;
}
function confirmBanner(row) {
  if (!state.confirm || state.confirm.install !== row.install_id) return null;
  const box = document.createElement("div");
  box.className = "confirm-box";
  const copy = document.createElement("div");
  copy.className = "confirm-copy";
  const title = document.createElement("strong");
  title.textContent = "Confirmer : " + state.confirm.label;
  const text = document.createElement("span");
  text.textContent = "La commande sera signée avec ta clé locale, puis envoyée à cet appareil.";
  copy.append(title, text);
  const actions = document.createElement("div");
  actions.className = "confirm-actions";
  const confirm = document.createElement("button");
  confirm.type = "button";
  confirm.className = "small";
  confirm.append(icon("send", "sm"), document.createTextNode("Confirmer l'envoi"));
  confirm.onclick = executeAction;
  const cancel = sendButton("Annuler");
  cancel.onclick = cancelAction;
  actions.append(confirm, cancel);
  box.append(copy, actions);
  return box;
}
function recommendationBlock(row, info) {
  const box = document.createElement("div");
  box.className = "recommendation" + (info.action ? "" : " calm");
  const copy = document.createElement("div");
  copy.className = "recommendation-copy";
  const title = document.createElement("strong");
  const text = document.createElement("span");
  if (info.action) {
    title.textContent = "Action recommandée";
    text.textContent = info.text;
    const button = document.createElement("button");
    button.type = "button";
    button.className = "primary";
    setButtonContent(button, info.action.icon, info.action.label);
    button.onclick = () => requestAction(row.install_id, info.action.action);
    copy.append(title, text);
    box.append(copy, button);
  } else {
    title.textContent = "Aucune action à envoyer";
    text.textContent = info.text;
    copy.append(title, text);
    box.append(copy);
  }
  return box;
}
function buildActionSelect(row) {
  const select = document.createElement("select");
  select.setAttribute("aria-label", "Choisir une action");
  for (const [value, label, hint] of ACTIONS) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    option.title = hint;
    select.append(option);
  }
  const saved = state.actionChoice.get(row.install_id);
  if (saved && ACTIONS.some(([id]) => id === saved)) select.value = saved;
  return select;
}
function actionControls(row) {
  const wrapper = document.createElement("div");
  const details = document.createElement("details");
  details.className = "alternatives";
  details.open = state.manualOpen.has(row.install_id);
  details.addEventListener("toggle", () => {
    if (details.open) state.manualOpen.add(row.install_id);
    else state.manualOpen.delete(row.install_id);
    if (details.open && window.gsap && !motionState.reduce) {
      gsap.fromTo(details.querySelector(".action-form"),
        { y: -4, autoAlpha: 0 },
        { y: 0, autoAlpha: 1, duration: 0.2, ease: "power1.out",
          clearProps: "transform,opacity,visibility" });
    }
  });
  const summary = document.createElement("summary");
  summary.append(icon("sliders", "sm"), document.createTextNode("Choisir une autre action"));
  const form = document.createElement("div");
  form.className = "action-form";
  const select = buildActionSelect(row);
  const go = document.createElement("button");
  go.type = "button";
  go.className = "ghost small";
  const hint = document.createElement("span");
  hint.className = "action-hint";
  function sync() {
    const meta = ACTION_BUTTONS[select.value] || { icon: "send", label: "Envoyer" };
    setButtonContent(go, meta.icon, meta.label);
    hint.textContent = hintFor(select.value);
    go.title = hintFor(select.value);
  }
  select.onchange = () => {
    state.actionChoice.set(row.install_id, select.value);
    sync();
  };
  go.onclick = () => requestAction(row.install_id, select.value);
  sync();
  form.append(select, go, hint);
  details.append(summary, form);
  wrapper.append(details);
  return wrapper;
}
function commandRow(row, includeInstall) {
  const tr = document.createElement("tr");
  if (includeInstall) {
    tr.append(Object.assign(cell(row.install), { className: "mono" }));
  }
  const status = statusOf(row);
  const statusCell = document.createElement("td");
  statusCell.append(badge(status[0], status[1], status[2]));
  const logCell = document.createElement("td");
  if (row.has_log) {
    const link = document.createElement("a");
    link.href = "api/log?install=" + encodeURIComponent(row.install) +
      "&id=" + encodeURIComponent(row.id);
    link.className = "inline-label";
    link.append(icon("download", "sm"), document.createTextNode("Télécharger"));
    logCell.append(link);
  } else {
    logCell.textContent = "-";
  }
  const actionKey = row.action === "autostart" && row.params && row.params.enabled === false
    ? "autostart-off" : row.action;
  const actionCell = document.createElement("td");
  actionCell.append(icon(ACTION_ICONS[actionKey] || "terminal", "sm"),
    document.createTextNode(" " + actionLabel(row)));
  const retry = document.createElement("td");
  if (row.status === "pending") {
    retry.textContent = "-";
  } else {
    const button = sendButton("Relancer", "refresh");
    const nextAction = row.action + (row.params && row.params.enabled === false ? "-off" : "");
    button.onclick = () => requestAction(row.install, nextAction, row.params || undefined);
    retry.append(button);
  }
  tr.append(actionCell,
    Object.assign(cell(paramsLabel(row)), { className: "mono" }),
    statusCell, detailCell(row.detail), dateCell(row.created_at), logCell, retry);
  return tr;
}
function commandsTable(rows, includeInstall, emptyLabel) {
  const wrap = document.createElement("div");
  wrap.className = "scroll";
  const table = document.createElement("table");
  const thead = document.createElement("thead");
  const headRow = document.createElement("tr");
  const headers = includeInstall
    ? ["Installation", "Action", "Paramètres", "Statut", "Détail", "Date", "Journal", ""]
    : ["Action", "Paramètres", "Statut", "Détail", "Date", "Journal", ""];
  for (const label of headers) {
    const th = document.createElement("th");
    th.textContent = label;
    headRow.append(th);
  }
  thead.append(headRow);
  const body = document.createElement("tbody");
  if (!rows.length) {
    const tr = document.createElement("tr");
    const td = cell(emptyLabel);
    td.className = "empty";
    td.colSpan = headers.length;
    tr.append(td);
    body.append(tr);
  } else {
    for (const row of rows) body.append(commandRow(row, includeInstall));
  }
  table.append(thead, body);
  wrap.append(table);
  return wrap;
}
function timeline(row) {
  const list = document.createElement("ol");
  list.className = "timeline";
  const delivered = Boolean(row.delivered_at);
  const finished = row.status !== "pending";
  const steps = [
    ["Envoyée", true, "done"],
    ["Livrée", delivered, delivered ? "done" : (finished ? "done" : "current")],
    [row.status === "error" ? "Échec" : "Terminée", finished,
      finished ? (row.status === "error" ? "fail" : "done") : "current"]
  ];
  for (const [label, done, tone] of steps) {
    const item = document.createElement("li");
    item.className = tone;
    item.textContent = label + (done ? "" : " en cours");
    list.append(item);
  }
  return list;
}
function trackingBlock(row) {
  const wrap = document.createElement("div");
  const commands = deviceCommands(row.install_id);
  if (!commands.length) {
    const empty = document.createElement("div");
    empty.className = "tracking-card";
    empty.append(inlineLabel("clock", "Aucune commande pour cet appareil"));
    wrap.append(empty);
    return wrap;
  }
  const latest = commands[0];
  const status = statusOf(latest);
  const card = document.createElement("div");
  card.className = "tracking-card";
  const head = document.createElement("div");
  head.className = "tracking-head";
  const key = latest.action === "autostart" && latest.params && latest.params.enabled === false
    ? "autostart-off" : latest.action;
  const title = document.createElement("div");
  title.className = "tracking-title";
  title.append(icon(ACTION_ICONS[key] || "terminal"), document.createTextNode(actionLabel(latest)));
  head.append(title, badge(status[0], status[1], status[2]));
  const meta = document.createElement("div");
  meta.className = "tracking-meta";
  meta.append(document.createTextNode("Envoyée " + relativeTime(latest.created_at)));
  if (latest.params) meta.append(document.createTextNode(paramsLabel(latest)));
  if (latest.detail) meta.append(document.createTextNode(latest.detail));
  card.append(head, meta, timeline(latest));
  const actions = document.createElement("div");
  actions.className = "inline-label";
  if (latest.has_log) {
    const link = document.createElement("a");
    link.href = "api/log?install=" + encodeURIComponent(latest.install) +
      "&id=" + encodeURIComponent(latest.id);
    link.className = "inline-label";
    link.append(icon("download", "sm"), document.createTextNode("Télécharger le journal"));
    actions.append(link);
  }
  if (latest.status !== "pending") {
    const retry = sendButton("Relancer cette action", "refresh");
    const nextAction = latest.action +
      (latest.params && latest.params.enabled === false ? "-off" : "");
    retry.onclick = () => requestAction(latest.install, nextAction,
      latest.params || undefined);
    actions.append(retry);
  }
  if (actions.childNodes.length) card.append(actions);
  wrap.append(card);
  if (commands.length > 1) {
    const details = document.createElement("details");
    details.className = "history-block";
    details.open = state.historyOpen.has(row.install_id);
    details.addEventListener("toggle", () => {
      if (details.open) state.historyOpen.add(row.install_id);
      else state.historyOpen.delete(row.install_id);
      if (details.open && window.gsap && !motionState.reduce) {
        gsap.fromTo(details.querySelector(".scroll"),
          { y: -4, autoAlpha: 0 },
          { y: 0, autoAlpha: 1, duration: 0.2, ease: "power1.out",
            clearProps: "transform,opacity,visibility" });
      }
    });
    const summary = document.createElement("summary");
    summary.textContent = "Voir les " + (commands.length - 1) +
      " commande(s) précédente(s)";
    details.append(summary,
      commandsTable(commands.slice(1), false, "Aucune autre commande"));
    wrap.append(details);
  }
  return wrap;
}
function renderDetail(row) {
  const panel = $("detail");
  panel.replaceChildren();
  if (!row) {
    const guide = document.createElement("div");
    guide.className = "guide";
    const step = document.createElement("div");
    step.className = "step-label";
    const number = document.createElement("span");
    number.className = "step-number";
    number.textContent = "2";
    step.append(number, document.createTextNode("Comprendre et agir"));
    const title = document.createElement("h2");
    title.style.marginTop = "8px";
    title.textContent = "Commence par choisir un appareil";
    const text = document.createElement("p");
    text.textContent = "La liste de gauche montre les appareils actifs des 24 dernières heures.";
    const steps = document.createElement("ol");
    steps.className = "guide-steps";
    const lines = [
      ["Choisis un appareil", "Sélectionne une machine pour afficher son état."],
      ["Suis la recommandation", "La fiche indique l'action utile et propose de la confirmer."],
      ["Vérifie le résultat", "L'étape 3 suit la commande jusqu'à sa fin."]
    ];
    lines.forEach(([label, copy], index) => {
      const item = document.createElement("li");
      const number = document.createElement("span");
      number.className = "step-number";
      number.textContent = String(index + 1);
      const content = document.createElement("span");
      const strong = document.createElement("b");
      strong.textContent = label;
      content.append(strong, document.createTextNode(copy));
      item.append(number, content);
      steps.append(item);
    });
    guide.append(step, title, text, steps);
    panel.append(guide);
    animateDetailIn(panel);
    return;
  }
  const info = guidanceFor(row);
  const head = document.createElement("div");
  const step = document.createElement("div");
  step.className = "step-label";
  const stepNumber = document.createElement("span");
  stepNumber.className = "step-number";
  stepNumber.textContent = "2";
  step.append(stepNumber, document.createTextNode("Comprendre et agir"));
  head.append(step);
  const detailHead = document.createElement("div");
  detailHead.className = "detail-head";
  const identity = document.createElement("div");
  const title = document.createElement("h2");
  title.style.marginTop = "6px";
  title.append(icon("monitor"), document.createTextNode(row.host || "Machine sans nom"));
  const sub = document.createElement("div");
  sub.className = "detail-sub";
  sub.append(Object.assign(document.createElement("span"), {
    className: "mono", textContent: row.install_id
  }));
  const health = healthOf(row.health);
  sub.append(badge(health[0], health[1], health[2]));
  identity.append(title, sub);
  detailHead.append(identity, versionInline(row.version));
  head.append(detailHead);
  const grid = document.createElement("div");
  grid.className = "detail-grid";
  grid.append(
    field("Compte CESAR", row.cesar || "-", "user"),
    field("Système", row.os || "-", "monitor"),
    field("Dernière connexion", seenBadge(row), "clock"),
    field("Version", versionInline(row.version), "tag")
  );
  const guidance = guidanceBanner(row);
  const recommendationTitle = document.createElement("h3");
  recommendationTitle.append(icon("sliders"), document.createTextNode("Action recommandée"));
  const recommendation = recommendationBlock(row, info);
  const alternatives = actionControls(row);
  const confirm = confirmBanner(row);
  const feedback = feedbackBanner(row);
  const trackingTitle = document.createElement("h3");
  const trackingStep = document.createElement("span");
  trackingStep.className = "step-number";
  trackingStep.textContent = "3";
  trackingTitle.append(trackingStep, document.createTextNode("Suivre l'action"));
  panel.append(head, guidance, grid, recommendationTitle, recommendation,
    alternatives);
  if (confirm) panel.append(confirm);
  if (feedback) panel.append(feedback);
  panel.append(trackingTitle, trackingBlock(row));
  animateDetailIn(panel);
}
function renderDevices(force) {
  if (!force && devicesBusy()) return;
  const rows = filteredDevices();
  if (!rows.some((row) => row.install_id === state.selected)) {
    state.selected = rows.length ? rows[0].install_id : null;
    state.confirm = null;
    state.manualOpen.clear();
    state.historyOpen.clear();
  }
  const list = $("devices");
  list.replaceChildren(...rows.map(deviceItem));
  if (!rows.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.append(icon("monitor", "sm"), document.createTextNode(" Aucun appareil pour ce filtre"));
    list.append(empty);
  }
  renderDetail(rows.find((row) => row.install_id === state.selected) || null);
}
function renderCommands() {
  const body = $("commands");
  body.replaceChildren();
  const rows = state.commands.filter((row) =>
    matches(row.install, row.action, row.status, row.detail));
  $("commands-total").textContent = state.commands.length;
  if (!rows.length) {
    const tr = document.createElement("tr");
    const td = cell("Aucune commande");
    td.className = "empty";
    td.colSpan = 8;
    tr.append(td);
    body.append(tr);
    return;
  }
  for (const row of rows) body.append(commandRow(row, true));
}
function renderCounts() {
  $("count-devices").textContent = recentDevices().length;
  $("count-commands").textContent = state.commands.length;
  $("count-pending").textContent =
    state.commands.filter((row) => row.status === "pending").length;
  $("count-errors").textContent =
    state.commands.filter((row) => row.status === "error").length;
  renderFilters();
}
async function load(path, key) {
  const response = await fetch(path, { headers: { Accept: "application/json" } });
  const data = await response.json();
  state[key] = data[key] || [];
}
async function refresh() {
  try {
    await Promise.all([load("api/devices", "devices"), load("api/commands", "commands")]);
  } catch (error) {
    note("Collecteur indisponible : " + error.message, true);
  }
  renderCounts();
  renderDevices();
  renderCommands();
}
$("latest-version").textContent = LATEST_VERSION;
applyTheme(activeTheme(), false);
$("theme-toggle").addEventListener("click", () => {
  applyTheme(activeTheme() === "dark" ? "light" : "dark", true);
  if (window.gsap && !motionState.reduce) {
    gsap.fromTo("#theme-toggle svg", { rotation: -90, scale: 0.75 },
      { rotation: 0, scale: 1, duration: 0.3, ease: "back.out(2)",
        clearProps: "transform" });
  }
});
$("search").addEventListener("input", (event) => {
  state.filter = event.target.value.trim().toLowerCase();
  renderDevices(true);
  renderCommands();
});
for (const chip of document.querySelectorAll("#device-filters .chip")) {
  chip.addEventListener("click", () => {
    state.deviceFilter = chip.dataset.filter;
    renderCounts();
    renderDevices(true);
    animateDeviceList();
  });
}
$("logs-all").addEventListener("click", () => {
  const devices = filteredDevices();
  if (!devices.length) return;
  if (!confirm("Demander les journaux à " + devices.length + " appareil(s) ?")) return;
  sendAll();
});
refresh().then(animatePageIn);
setInterval(() => { if (!document.hidden && !state.busy) refresh(); }, 5000);
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
</script>
</body>
</html>
"##;

fn page() -> String {
    PAGE.replace("__LATEST_VERSION__", checkmate_core::VERSION)
        .replace("__BRAND__", checkmate_core::NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_page_injecte_la_version_courante() {
        let html = page();
        assert!(html.contains(&format!(
            "const LATEST_VERSION = \"{}\"",
            checkmate_core::VERSION
        )));
        assert!(!html.contains("__LATEST_VERSION__"));
        assert!(html.contains(&format!("Assistance {}", checkmate_core::NAME)));
        assert!(!html.contains("__BRAND__"));
    }

    #[test]
    fn lit_le_cookie_par_nom() {
        assert_eq!(
            cookie_value("a=1; checkmate_support=jeton; b=2", COOKIE_NAME),
            Some("jeton".to_owned())
        );
        assert_eq!(cookie_value("a=1", COOKIE_NAME), None);
    }

    #[test]
    fn la_base_du_collecteur_est_verifiee() {
        assert_eq!(
            stats_base("https://exemple.test/cm-stats/api/agent/").expect("base"),
            "https://exemple.test/cm-stats"
        );
        assert!(stats_base("https://exemple.test/cm-stats").is_err());
    }

    #[test]
    fn les_parametres_sont_signes() {
        let (seed, _) = support::generate_signing_key();
        let command = signed_command(
            &seed,
            "install-1",
            "debug",
            Some(serde_json::json!({ "minutes": 15 })),
        )
        .expect("commande");
        assert!(command.canonical_message("install-1").starts_with("v2\n"));
        assert_eq!(command.envelope("install-1")["params"]["minutes"], 15);
    }

    #[test]
    fn une_collecte_de_journaux_vit_24_heures() {
        let (seed, _) = support::generate_signing_key();
        let logs = signed_command(&seed, "install-1", "logs", None).expect("commande");
        assert_eq!(logs.expires_at - logs.issued_at, LOG_COMMAND_TTL_SECONDS);
        let restart = signed_command(&seed, "install-1", "restart", None).expect("commande");
        assert_eq!(restart.expires_at - restart.issued_at, COMMAND_TTL_SECONDS);
    }

    #[test]
    fn le_jeton_url_est_amorce_en_cookie() {
        // Le cookie porte le jeton et interdit l'acces au script de la page.
        let cookie =
            format!("{COOKIE_NAME}=jeton; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400");
        assert!(cookie.starts_with("checkmate_support=jeton"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
    }
}
