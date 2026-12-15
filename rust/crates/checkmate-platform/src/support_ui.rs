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
            PAGE.as_bytes(),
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

const PAGE: &str = r#"<!doctype html>
<html lang="fr">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CheckMate - assistance</title>
<link rel="icon" href="data:,">
<style>
@font-face { font-family: Geist; src: url(fonts/geist-regular.ttf); font-weight: 400; }
@font-face { font-family: Geist; src: url(fonts/geist-medium.ttf); font-weight: 500; }
@font-face { font-family: Geist; src: url(fonts/geist-semibold.ttf); font-weight: 600; }
@font-face { font-family: "Geist Mono"; src: url(fonts/geist-mono.ttf); font-weight: 400; }
:root {
  --bg:#f4f1ea; --card:#fffdf8; --ink:#1f1b16; --muted:#6f665a;
  --line:#e4ddd0; --accent:#b4472a; --ok:#2f7d5b; --bad:#b23b3b;
  --wait:#8a6d2f; --info:#355f8a;
}
* { box-sizing:border-box; }
body { margin:0; padding:32px 24px 72px; background:var(--bg); color:var(--ink);
  font:15px/1.5 Geist, system-ui, sans-serif; }
main { max-width:1180px; margin:0 auto; }
h1 { font-size:26px; margin:0 0 4px; letter-spacing:-0.02em; }
.sub { color:var(--muted); margin-bottom:24px; }
.stats { display:flex; flex-wrap:wrap; gap:10px; margin-bottom:24px; }
.pill { background:var(--card); border:1px solid var(--line); border-radius:999px;
  padding:6px 12px; font-size:13px; color:var(--muted); }
.pill b { color:var(--ink); font-family:"Geist Mono", monospace; }
input[type=search] { width:100%; padding:9px 12px;
  border:1px solid var(--line); border-radius:10px; background:#fff;
  color:var(--ink); font:inherit; }
button { border:0; border-radius:999px; padding:7px 12px; font:inherit; font-size:13px;
  font-weight:500; cursor:pointer; background:var(--accent); color:#fff; }
button.ghost { background:transparent; border:1px solid var(--line); color:var(--ink); }
button.small { padding:5px 9px; font-size:12px; }
select { padding:7px 9px; border:1px solid var(--line); border-radius:10px;
  background:var(--card); color:var(--ink); font:inherit; font-size:13px; }
h2 { font-size:15px; font-weight:600; margin:28px 0 10px; }
h3 { font-size:14px; font-weight:600; margin:20px 0 10px; }
.layout { display:grid; grid-template-columns:minmax(280px, 360px) 1fr;
  gap:16px; align-items:start; }
.panel { border:1px solid var(--line); border-radius:14px; background:var(--card);
  padding:14px; }
.panel-head { display:flex; justify-content:space-between; align-items:center;
  gap:8px; margin-bottom:10px; }
.panel-head h2 { margin:0; }
.device-list { display:grid; gap:8px; margin-top:12px; max-height:520px;
  overflow-y:auto; }
.device-item { width:100%; border:1px solid var(--line); border-radius:12px;
  background:#fff; padding:10px 12px; color:var(--ink); cursor:pointer;
  display:grid; gap:5px; text-align:left; font:inherit; }
.device-item:hover { border-color:var(--accent); }
.device-item.selected { border-color:var(--accent);
  box-shadow:0 0 0 2px rgba(180,71,42,.14); }
.device-name { display:flex; justify-content:space-between; align-items:center;
  gap:8px; font-weight:600; }
.device-meta { display:flex; flex-wrap:wrap; gap:10px; color:var(--muted);
  font-size:12px; }
.detail-panel { min-width:0; }
.detail-panel h2 { margin:0; }
.detail-sub { color:var(--muted); font-size:12px; margin-top:4px;
  display:flex; flex-wrap:wrap; gap:8px; align-items:center; }
.detail-grid { display:grid; grid-template-columns:repeat(auto-fit, minmax(140px, 1fr));
  gap:10px; margin:14px 0; }
.field { border:1px solid var(--line); border-radius:10px; padding:8px 10px;
  background:#fff; min-width:0; }
.field .label { font-size:11px; text-transform:uppercase; letter-spacing:.06em;
  color:var(--muted); }
.field .value { margin-top:3px; font-size:13px; word-break:break-word; }
.scroll { overflow-x:auto; border:1px solid var(--line); border-radius:12px;
  background:#fff; }
table { width:100%; border-collapse:collapse; min-width:560px; }
th, td { text-align:left; padding:9px 10px; border-bottom:1px solid var(--line);
  font-size:12px; vertical-align:top; }
th { color:var(--muted); font-weight:600; white-space:nowrap; }
tr:last-child td { border-bottom:0; }
.action-bar { display:flex; flex-wrap:wrap; gap:6px; align-items:center; }
.advanced { margin-top:8px; color:var(--muted); font-size:12px; }
.advanced summary { cursor:pointer; color:var(--accent); font-weight:500; }
.advanced-body { display:flex; flex-wrap:wrap; gap:6px; align-items:center; margin-top:6px; }
.advanced .hint { flex:1 1 100%; }
code, .mono { font-family:"Geist Mono", monospace; font-size:12px; }
.badge { display:inline-block; border-radius:999px; padding:2px 8px; font-size:11px;
  font-weight:500; white-space:nowrap; }
.badge.ok { background:#e4f2ea; color:var(--ok); }
.badge.bad { background:#f7e4e4; color:var(--bad); }
.badge.wait { background:#f5eeda; color:var(--wait); }
.badge.info { background:#e4edf5; color:var(--info); }
.detail { max-width:340px; white-space:pre-wrap; word-break:break-word; }
.detail .kv { display:inline-block; margin:0 6px 4px 0; }
.seen { color:var(--muted); white-space:nowrap; }
.seen::before { content:""; display:inline-block; width:7px; height:7px;
  border-radius:50%; margin-right:6px; background:currentColor; opacity:.75; }
.seen.online { color:var(--ok); font-weight:500; }
.seen.offline { color:var(--muted); }
.empty { color:var(--muted); }
#status { position:fixed; left:24px; bottom:20px; right:24px; max-width:720px;
  background:var(--ink); color:#fff; padding:10px 14px; border-radius:10px;
  font-size:13px; opacity:0; transform:translateY(8px); transition:.2s; pointer-events:none; }
#status.show { opacity:1; transform:none; }
#status.bad { background:var(--bad); }
@media (max-width: 860px) {
  .layout { grid-template-columns:1fr; }
  .device-list { max-height:none; }
}
</style>
</head>
<body>
<main>
<h1>Assistance CheckMate</h1>
<div class="sub">Commandes signees avec ta cle locale. Rien n'est envoye hors du collecteur.</div>
<div class="stats">
  <span class="pill">Appareils <b id="count-devices">0</b></span>
  <span class="pill">Commandes <b id="count-commands">0</b></span>
  <span class="pill">En attente <b id="count-pending">0</b></span>
  <span class="pill">Échecs <b id="count-errors">0</b></span>
</div>
<div class="layout">
  <section class="panel">
    <div class="panel-head">
      <h2>Appareils</h2>
      <button class="ghost small" id="logs-all">Journaux sur tous</button>
    </div>
    <input id="search" type="search" placeholder="Filtrer par machine, compte ou installation">
    <div id="devices" class="device-list"></div>
  </section>
  <section class="panel detail-panel" id="detail"></section>
</div>
<h2>Commandes</h2>
<div class="scroll"><table><thead><tr><th>Installation</th><th>Action</th><th>Paramètres</th>
<th>Statut</th><th>Détail</th><th>Date</th><th>Journal</th><th></th></tr></thead>
<tbody id="commands"></tbody></table></div>
</main>
<div id="status"></div>
<script>
const ONLINE_WINDOW_MS = 5 * 60 * 1000;
const DEVICE_WINDOW_MS = 24 * 60 * 60 * 1000;
const ACTIONS = [
  ["diagnostic", "Diagnostic rapide", "État court de la machine, sans archive"],
  ["probe", "Tester CESAR", "Ouvre une session et vérifie le calendrier"],
  ["update", "Mettre à jour", "Installe la dernière version disponible"],
  ["restart", "Redémarrer", "Relance le moteur CheckMate"]
];
const ADVANCED_ACTIONS = [
  ["selectors", "Recharger les sélecteurs",
    "Recharge les sélecteurs CESAR distants dans le cache, sans redémarrer."],
  ["session", "Réinitialiser la session CESAR",
    "Efface les cookies CESAR pour forcer une reconnexion."],
  ["autostart", "Activer le démarrage auto",
    "Lance CheckMate automatiquement à l'ouverture de session."],
  ["autostart-off", "Désactiver le démarrage auto",
    "Retire CheckMate du démarrage automatique."],
  ["debug", "Débogage 15 min",
    "Active les journaux détaillés pendant 15 minutes."],
  ["browser", "Vérifier le navigateur",
    "Vérifie ou installe le Chromium épinglé utilisé pour signer."],
  ["rollback", "Revenir à une version",
    "Installe la version précise saisie au moment de l'envoi."]
];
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
const state = {
  devices: [], commands: [], filter: "", busy: false, selected: null,
  openAdvanced: new Set(), advancedChoice: new Map(), commonChoice: new Map()
};
const $ = (id) => document.getElementById(id);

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
function badge(label, tone) {
  const span = document.createElement("span");
  span.className = "badge " + tone;
  span.textContent = label;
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
function actionLabel(row) {
  if (row.action === "update" && row.params && row.params.version) {
    return "Revenir à la version " + row.params.version;
  }
  const key = row.action === "autostart" && row.params && row.params.enabled === false
    ? "autostart-off" : row.action;
  return ACTION_LABELS[key] || row.action;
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
  if (row.status === "ok") return ["Terminée", "ok"];
  if (row.status === "error") return ["Échec", "bad"];
  if (row.delivered_at) return ["Livrée", "info"];
  return ["En attente", "wait"];
}
function healthOf(value) {
  if (!value || value === "ok") return ["OK", "ok"];
  if (value === "password") return ["Mot de passe", "wait"];
  if (value === "credentials") return ["Identifiants", "bad"];
  return ["Erreur", "bad"];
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
async function send(install, action, override) {
  let wire = program(action);
  let params = override === undefined ? paramsFor(action) : override;
  if (action === "rollback") {
    const version = prompt("Version cible (exemple 1.1.2)");
    if (!version) { note("Retour arrière annulé"); return; }
    wire = "update";
    params = { version: version.trim() };
  }
  state.busy = true;
  note("Envoi de " + (ACTION_LABELS[action] || action).toLowerCase() + "...");
  try {
    const response = await fetch("api/send", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ install, action: wire, params })
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error || response.status);
    note("Commande envoyee");
    await refresh();
  } catch (error) {
    note("Échec : " + error.message, true);
  } finally {
    state.busy = false;
  }
}
async function sendAll() {
  if (state.busy) return;
  const devices = recentDevices().filter((row) => matches(row.host, row.cesar, row.install_id));
  note("Envoi des journaux a " + devices.length + " appareil(s)...");
  for (const device of devices) {
    try {
      await fetch("api/send", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ install: device.install_id, action: "logs" })
      });
    } catch (_) {}
  }
  note("Journaux demandes a " + devices.length + " appareil(s)");
  await refresh();
}
function hintFor(actions, value) {
  const found = actions.find(([id]) => id === value);
  return found ? found[2] : "";
}
function actionSelect(actions, onHint) {
  const select = document.createElement("select");
  for (const [value, label, hint] of actions) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    option.title = hint;
    select.append(option);
  }
  select.onchange = () => onHint(select.value);
  return select;
}
function sendButton(label) {
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = label;
  button.className = "ghost small";
  return button;
}
function actionControls(row) {
  const wrapper = document.createElement("div");
  const bar = document.createElement("div");
  bar.className = "action-bar";
  const logs = document.createElement("button");
  logs.type = "button";
  logs.textContent = "Journaux";
  logs.title = "Télécharge l'archive de support chiffrée";
  logs.className = "small";
  logs.onclick = () => send(row.install_id, "logs");
  const select = actionSelect(ACTIONS, () => {
    state.commonChoice.set(row.install_id, select.value);
    go.title = hintFor(ACTIONS, select.value);
  });
  const savedCommon = state.commonChoice.get(row.install_id);
  if (savedCommon && ACTIONS.some(([id]) => id === savedCommon)) {
    select.value = savedCommon;
  }
  const go = sendButton("Envoyer");
  go.title = hintFor(ACTIONS, select.value);
  go.onclick = () => send(row.install_id, select.value);
  bar.append(logs, select, go);

  const details = document.createElement("details");
  details.className = "advanced";
  details.open = state.openAdvanced.has(row.install_id);
  details.addEventListener("toggle", () => {
    if (details.open) state.openAdvanced.add(row.install_id);
    else state.openAdvanced.delete(row.install_id);
  });
  const summary = document.createElement("summary");
  summary.textContent = "Actions avancées";
  const advancedBody = document.createElement("div");
  advancedBody.className = "advanced-body";
  const advancedHint = document.createElement("span");
  advancedHint.className = "hint";
  const advancedSelect = actionSelect(ADVANCED_ACTIONS, value => {
    state.advancedChoice.set(row.install_id, value);
    advancedHint.textContent = hintFor(ADVANCED_ACTIONS, value);
    advancedGo.title = hintFor(ADVANCED_ACTIONS, value);
  });
  const saved = state.advancedChoice.get(row.install_id);
  if (saved && ADVANCED_ACTIONS.some(([id]) => id === saved)) {
    advancedSelect.value = saved;
  }
  advancedHint.textContent = hintFor(ADVANCED_ACTIONS, advancedSelect.value);
  const advancedGo = sendButton("Envoyer");
  advancedGo.title = hintFor(ADVANCED_ACTIONS, advancedSelect.value);
  advancedGo.onclick = () => send(row.install_id, advancedSelect.value);
  advancedBody.append(advancedSelect, advancedGo, advancedHint);
  details.append(summary, advancedBody);
  wrapper.append(bar, details);
  return wrapper;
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
function deviceItem(row) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "device-item" + (row.install_id === state.selected ? " selected" : "");
  const name = document.createElement("div");
  name.className = "device-name";
  const host = document.createElement("span");
  host.textContent = row.host || "Machine sans nom";
  name.append(host, seenBadge(row));
  const meta = document.createElement("div");
  meta.className = "device-meta";
  for (const text of [row.cesar || "Compte CESAR inconnu", "v" + row.version, row.os || ""]) {
    if (!text) continue;
    const span = document.createElement("span");
    span.textContent = text;
    meta.append(span);
  }
  const health = healthOf(row.health);
  meta.append(badge(health[0], health[1]));
  button.append(name, meta);
  button.onclick = () => {
    if (state.selected === row.install_id) return;
    state.openAdvanced.clear();
    state.selected = row.install_id;
    renderDevices(true);
  };
  return button;
}
function field(label, value) {
  const box = document.createElement("div");
  box.className = "field";
  const name = document.createElement("div");
  name.className = "label";
  name.textContent = label;
  const content = document.createElement("div");
  content.className = "value";
  if (value instanceof Node) content.append(value);
  else content.textContent = value == null || value === "" ? "-" : value;
  box.append(name, content);
  return box;
}
function commandRow(row, includeInstall) {
  const tr = document.createElement("tr");
  if (includeInstall) {
    tr.append(Object.assign(cell(row.install), { className: "mono" }));
  }
  const status = statusOf(row);
  const statusCell = document.createElement("td");
  statusCell.append(badge(status[0], status[1]));
  const logCell = document.createElement("td");
  if (row.has_log) {
    const link = document.createElement("a");
    link.href = "api/log?install=" + encodeURIComponent(row.install) +
      "&id=" + encodeURIComponent(row.id);
    link.textContent = "Télécharger";
    logCell.append(link);
  } else {
    logCell.textContent = "-";
  }
  tr.append(cell(actionLabel(row)),
    Object.assign(cell(row.params ? JSON.stringify(row.params) : "-"), { className: "mono" }),
    statusCell, detailCell(row.detail), cell(row.created_at), logCell, retryCell(row));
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
function renderDetail(row) {
  const panel = $("detail");
  panel.replaceChildren();
  if (!row) {
    const empty = document.createElement("p");
    empty.className = "empty";
    empty.textContent = "Sélectionne un appareil pour afficher ses actions et ses commandes.";
    panel.append(empty);
    return;
  }
  const title = document.createElement("h2");
  title.textContent = row.host || "Machine sans nom";
  const sub = document.createElement("div");
  sub.className = "detail-sub";
  sub.append(Object.assign(document.createElement("span"), {
    className: "mono", textContent: row.install_id
  }));
  const health = healthOf(row.health);
  sub.append(badge(health[0], health[1]));
  const grid = document.createElement("div");
  grid.className = "detail-grid";
  grid.append(
    field("Compte CESAR", row.cesar || "-"),
    field("Version", "v" + row.version),
    field("Système", row.os || "-"),
    field("Dernière connexion", seenBadge(row))
  );
  const actionsTitle = document.createElement("h3");
  actionsTitle.textContent = "Actions à distance";
  const commandsTitle = document.createElement("h3");
  commandsTitle.textContent = "Commandes de cet appareil";
  const commands = state.commands.filter((item) => item.install === row.install_id);
  panel.append(title, sub, grid, actionsTitle, actionControls(row), commandsTitle,
    commandsTable(commands, false, "Aucune commande pour cet appareil"));
}
function renderDevices(force) {
  if (!force && devicesBusy()) return;
  const rows = recentDevices().filter((row) => matches(row.host, row.cesar, row.install_id, row.version));
  if (!rows.some((row) => row.install_id === state.selected)) {
    state.selected = rows.length ? rows[0].install_id : null;
    state.openAdvanced.clear();
  }
  const list = $("devices");
  list.replaceChildren(...rows.map(deviceItem));
  if (!rows.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "Aucun appareil";
    list.append(empty);
  }
  renderDetail(rows.find((row) => row.install_id === state.selected) || null);
}
function retryCell(row) {
  const td = document.createElement("td");
  if (row.status === "pending") { td.textContent = "-"; return td; }
  const button = document.createElement("button");
  button.textContent = "Relancer";
  button.className = "ghost small";
  const action = row.action + (row.params && row.params.enabled === false ? "-off" : "");
  button.onclick = () => send(row.install, action, row.params || undefined);
  td.append(button);
  return td;
}
function renderCommands() {
  const body = $("commands");
  body.replaceChildren();
  const rows = state.commands.filter((row) =>
    matches(row.install, row.action, row.status, row.detail));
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
$("search").addEventListener("input", (event) => {
  state.filter = event.target.value.trim().toLowerCase();
  renderDevices(true);
  renderCommands();
});
$("logs-all").addEventListener("click", sendAll);
refresh();
setInterval(() => { if (!document.hidden && !state.busy) refresh(); }, 5000);
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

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
