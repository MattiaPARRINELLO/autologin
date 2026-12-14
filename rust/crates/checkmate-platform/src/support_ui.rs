//! Petite interface locale d'assistance, servie sur `127.0.0.1`.
//!
//! La page liste les appareils, permet d'envoyer une commande signee avec la
//! cle privee locale, de suivre l'historique et de telecharger les journaux
//! dechiffres. Le serveur n'ecoute que sur la boucle locale et exige un jeton
//! aleatoire ; rien ne sort de la machine hors des appels au collecteur.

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
}

fn serve(mut stream: TcpStream, context: &Context) -> std::io::Result<()> {
    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    let authorized = request
        .query
        .get("token")
        .or(request.token.as_ref())
        .is_some_and(|value| value == &context.token);
    if !authorized {
        return respond(&mut stream, 401, "text/plain", b"jeton invalide", None);
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            PAGE.as_bytes(),
            None,
        ),
        ("GET", "/api/devices") => proxy(&mut stream, context, "/api/devices"),
        ("GET", "/api/commands") => proxy(&mut stream, context, "/api/commands"),
        ("GET", "/api/log") => download_log(&mut stream, context, &request.query),
        ("POST", "/api/send") => send_command(&mut stream, context, &request.body),
        _ => respond(&mut stream, 404, "text/plain", b"introuvable", None),
    }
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
    }))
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
    let reason = match status {
        200 => "OK",
        201 => "Created",
        401 => "Unauthorized",
        404 => "Not Found",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    if let Some((name, value)) = extra {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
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
    let command = match signed_command(&context.sign_seed, install, action) {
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

fn signed_command(seed: &str, install: &str, action: &str) -> Result<SignedCommand, String> {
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
:root { --bg:#0f0d17; --card:#171326; --line:#2a2340; --ink:#ece9f6;
  --muted:#a79fc0; --accent:#a78bfa; --ok:#34d399; --bad:#f87171; }
* { box-sizing: border-box; }
body { margin:0; padding:28px; background:var(--bg); color:var(--ink);
  font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; }
h1 { margin:0 0 4px; font-size:24px; }
.sub { color:var(--muted); margin-bottom:24px; }
h2 { font-size:16px; margin:28px 0 10px; }
table { width:100%; border-collapse:collapse; background:var(--card);
  border:1px solid var(--line); border-radius:12px; overflow:hidden; }
th, td { text-align:left; padding:10px 12px; border-bottom:1px solid var(--line);
  font-size:13px; vertical-align:top; }
th { color:var(--muted); font-weight:600; }
tr:last-child td { border-bottom:0; }
code, .mono { font-family: ui-monospace, "Geist Mono", monospace; font-size:12px; }
button { border:0; border-radius:999px; padding:6px 12px; font:inherit;
  font-size:12px; font-weight:600; cursor:pointer; background:var(--accent);
  color:#120f1d; margin-right:6px; }
button.ghost { background:transparent; border:1px solid var(--line); color:var(--ink); }
a { color:var(--accent); }
.empty { color:var(--muted); }
#status { margin-top:14px; min-height:20px; color:var(--muted); }
#status.ok { color:var(--ok); }
#status.bad { color:var(--bad); }
</style>
</head>
<body>
<h1>Assistance CheckMate</h1>
<div class="sub">Commandes signees avec ta cle locale. Rien n'est envoye hors du collecteur.</div>
<h2>Appareils</h2>
<table><thead><tr><th>Machine</th><th>Compte CESAR</th><th>Installation</th>
<th>Version</th><th>Vu</th><th>Actions</th></tr></thead>
<tbody id="devices"></tbody></table>
<h2>Commandes</h2>
<table><thead><tr><th>Installation</th><th>Action</th><th>Statut</th><th>Detail</th>
<th>Date</th><th>Journal</th></tr></thead><tbody id="commands"></tbody></table>
<div id="status"></div>
<script>
const token = new URLSearchParams(location.search).get("token") || "";
const people = { "logs": "Journaux", "update": "Mettre a jour", "restart": "Redemarrer" };
function headers() { return { "X-Checkmate-Token": token, "Accept": "application/json" }; }
function text(value) { const td = document.createElement("td"); td.textContent = value; return td; }
function status(message, bad) {
  const node = document.getElementById("status");
  node.textContent = message; node.className = bad ? "bad" : "ok";
}
function actions(row) {
  const td = document.createElement("td");
  for (const [action, label] of Object.entries(people)) {
    const button = document.createElement("button");
    button.textContent = label;
    button.onclick = () => send(row.install_id, action);
    td.append(button);
  }
  return td;
}
async function send(install, action) {
  status("Envoi de " + people[action].toLowerCase() + "...", false);
  try {
    const response = await fetch("api/send", { method: "POST", headers: headers(),
      body: JSON.stringify({ install, action }) });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error || response.status);
    status("Commande envoyee : " + (body.id || ""), false);
    loadCommands();
  } catch (error) { status("Echec : " + error.message, true); }
}
async function loadDevices() {
  const body = document.getElementById("devices");
  try {
    const response = await fetch("api/devices", { headers: headers() });
    const data = await response.json();
    body.replaceChildren();
    if (!data.devices || !data.devices.length) {
      const tr = document.createElement("tr"); const td = text("Aucun appareil");
      td.className = "empty"; td.colSpan = 6; tr.append(td); body.append(tr); return;
    }
    for (const row of data.devices) {
      const tr = document.createElement("tr");
      tr.append(text(row.host || "-"), text(row.cesar || "-"),
        Object.assign(text(row.install_id), { className: "mono" }),
        text(row.version), text(row.seen_at || "-"), actions(row));
      body.append(tr);
    }
  } catch (error) { status("Appareils indisponibles : " + error.message, true); }
}
async function loadCommands() {
  const body = document.getElementById("commands");
  try {
    const response = await fetch("api/commands", { headers: headers() });
    const data = await response.json();
    body.replaceChildren();
    if (!data.commands || !data.commands.length) {
      const tr = document.createElement("tr"); const td = text("Aucune commande");
      td.className = "empty"; td.colSpan = 6; tr.append(td); body.append(tr); return;
    }
    for (const row of data.commands) {
      const tr = document.createElement("tr");
      const log = document.createElement("td");
      if (row.has_log) {
        const link = document.createElement("a");
        link.href = "api/log?token=" + encodeURIComponent(token) +
          "&install=" + encodeURIComponent(row.install) + "&id=" + encodeURIComponent(row.id);
        link.textContent = "Telecharger";
        log.append(link);
      } else { log.textContent = "-"; }
      tr.append(Object.assign(text(row.install), { className: "mono" }), text(row.action),
        text(row.status), text(row.detail || "-"), text(row.created_at), log);
      body.append(tr);
    }
  } catch (error) { status("Commandes indisponibles : " + error.message, true); }
}
loadDevices();
loadCommands();
</script>
</body>
</html>
"#;
