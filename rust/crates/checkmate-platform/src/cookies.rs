//! Jar de cookies persistant, compatible avec `http_cookies_file` de Python.
//!
//! Le fichier reste une liste JSON d'objets `{name, value, domain, path,
//! secure, expires, discard, rest}`. Python le relit avec `Cookie(*values)`,
//! donc seuls ces champs comptent ; `rest` porte `HttpOnly` et `SameSite`.
//! Aucune valeur de cookie n'est journalisee.

use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use time::PrimitiveDateTime;
use time::macros::format_description;

/// Cookie persistant.
///
/// Les booleens refletent un modele normalise, presentation d'un seul cookie.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub expires: Option<i64>,
    pub discard: bool,
    pub http_only: bool,
    pub same_site: Option<String>,
    /// Cookie sans attribut `Domain` : visible uniquement sur son hote exact.
    pub host_only: bool,
}

impl Cookie {
    #[allow(clippy::cast_possible_truncation)]
    fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let text = |key: &str| object.get(key).and_then(Value::as_str);
        let name = text("name")?;
        let value = text("value")?;
        let domain = text("domain")?;
        let path = text("path")?;
        let secure = object.get("secure").and_then(Value::as_bool)?;
        let rest = object.get("rest").and_then(Value::as_object);
        let expires = match object.get("expires") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => Some(number.as_f64()? as i64),
            Some(_) => return None,
        };
        let host_only = rest
            .and_then(|items| items.get("HostOnly"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| !domain.starts_with('.'));
        Some(Self {
            name: name.to_owned(),
            value: value.to_owned(),
            domain: domain.to_owned(),
            path: path.to_owned(),
            secure,
            expires,
            discard: object
                .get("discard")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            http_only: rest
                .and_then(|items| items.get("HttpOnly"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            same_site: rest
                .and_then(|items| items.get("SameSite"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            host_only,
        })
    }

    fn to_json(&self) -> Value {
        let mut rest = Map::new();
        if let Some(same_site) = &self.same_site {
            rest.insert("SameSite".to_owned(), json!(same_site));
        }
        if self.http_only {
            rest.insert("HttpOnly".to_owned(), json!(true));
        }
        if self.host_only {
            rest.insert("HostOnly".to_owned(), json!(true));
        }
        let mut object = Map::new();
        object.insert("name".to_owned(), json!(self.name));
        object.insert("value".to_owned(), json!(self.value));
        object.insert("domain".to_owned(), json!(self.domain));
        object.insert("path".to_owned(), json!(self.path));
        object.insert("secure".to_owned(), json!(self.secure));
        object.insert("expires".to_owned(), json!(self.expires));
        object.insert("discard".to_owned(), json!(self.discard));
        object.insert("rest".to_owned(), Value::Object(rest));
        Value::Object(object)
    }

    fn expired(&self, now: i64) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// Ensemble de cookies charges depuis le disque.
#[derive(Debug, Clone, Default)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
}

impl CookieJar {
    /// Charge les cookies valides pour un hote donne.
    #[must_use]
    pub fn load(path: &Path, host: &str) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else {
            return Self::default();
        };
        let now = now();
        let cookies = items
            .iter()
            .filter_map(Cookie::from_json)
            .filter(|cookie| cookie.matches(host) && !cookie.expired(now))
            .collect();
        Self { cookies }
    }

    /// Ecrit le jar au format Python, en 0600 sous Unix.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = Value::Array(self.cookies.iter().map(Cookie::to_json).collect());
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".to_owned());
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        if let Err(error) = write_private(&temporary, text.as_bytes()) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&temporary);
            }
            return Err(error);
        }
        fs::rename(&temporary, path).inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })
    }

    /// Jar vide.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Nombre de cookies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// Cookie visible par nom, si present.
    #[must_use]
    pub fn get(&self, host: &str, name: &str) -> Option<&Cookie> {
        let now = now();
        self.cookies
            .iter()
            .find(|cookie| cookie.name == name && cookie.visible(host, "/", now))
    }

    /// En-tete `Cookie` pour une requete, ou `None`.
    #[must_use]
    pub fn header(&self, host: &str, path: &str, secure_transport: bool) -> Option<String> {
        let now = now();
        let values: Vec<String> = self
            .cookies
            .iter()
            .filter(|cookie| cookie.visible(host, path, now))
            .filter(|cookie| !cookie.secure || secure_transport)
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        (!values.is_empty()).then(|| values.join("; "))
    }

    /// Enregistre les cookies d'une reponse et applique les suppressions.
    pub fn store(&mut self, host: &str, request_path: &str, header: &str) {
        let Some(cookie) = parse_set_cookie(host, request_path, header, now()) else {
            return;
        };
        self.cookies.retain(|existing| {
            !(existing.name == cookie.name
                && domain_key(&existing.domain) == domain_key(&cookie.domain)
                && existing.host_only == cookie.host_only
                && existing.path == cookie.path)
        });
        if !cookie.expired(now()) {
            self.cookies.push(cookie);
        }
    }

    /// Supprime tous les cookies.
    pub fn clear(&mut self) {
        self.cookies.clear();
    }
}

impl Cookie {
    fn matches(&self, host: &str) -> bool {
        if self.host_only {
            return host.eq_ignore_ascii_case(self.domain.trim_start_matches('.'));
        }
        domain_allowed(host, &self.domain)
    }

    fn visible(&self, host: &str, request_path: &str, now: i64) -> bool {
        self.matches(host) && path_matches(request_path, &self.path) && !self.expired(now)
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

fn domain_key(domain: &str) -> String {
    domain.trim_start_matches('.').to_lowercase()
}

fn domain_allowed(host: &str, domain: &str) -> bool {
    let normalized = domain_key(domain);
    if normalized.is_empty() {
        return false;
    }
    let host = host.to_lowercase();
    host == normalized || host.ends_with(&format!(".{normalized}"))
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    request_path
        .strip_prefix(cookie_path)
        .is_some_and(|rest| cookie_path.ends_with('/') || rest.starts_with('/'))
}

fn default_path(request_path: &str) -> String {
    match request_path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(index) => request_path[..index].to_owned(),
    }
}

fn parse_set_cookie(host: &str, request_path: &str, header: &str, now: i64) -> Option<Cookie> {
    let mut parts = header.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut cookie = Cookie {
        name: name.to_owned(),
        value: value.trim().to_owned(),
        domain: host.to_lowercase(),
        path: default_path(request_path),
        secure: false,
        expires: None,
        discard: true,
        http_only: false,
        same_site: None,
        host_only: true,
    };
    for attribute in parts {
        let (key, value) = attribute
            .split_once('=')
            .map_or((attribute.trim(), ""), |(key, value)| {
                (key.trim(), value.trim())
            });
        match key.to_ascii_lowercase().as_str() {
            "path" if value.starts_with('/') => value.clone_into(&mut cookie.path),
            "domain" if !value.is_empty() => {
                cookie.domain = accepted_domain(host, value)?;
                cookie.host_only = false;
            }
            "secure" => cookie.secure = true,
            "httponly" => cookie.http_only = true,
            "samesite" => cookie.same_site = Some(value.to_owned()),
            "max-age" => {
                if let Ok(seconds) = value.parse::<i64>() {
                    cookie.expires = Some(now + seconds);
                }
            }
            "expires" => {
                if let Some(stamp) = parse_http_date(value) {
                    cookie.expires = Some(stamp);
                }
            }
            _ => {}
        }
    }
    Some(cookie)
}

/// Domaine qu'un hote emetteur a le droit de declarer, ou `None`.
///
/// L'hote ne peut poser un cookie que pour lui-meme ou un parent. Les suffixes
/// publics connus et les domaines a label unique sont refuses.
fn accepted_domain(host: &str, declared: &str) -> Option<String> {
    let host = host.trim().trim_start_matches('.').to_lowercase();
    let domain = declared.trim().trim_start_matches('.').to_lowercase();
    let normalized = domain.trim_end_matches('.');
    if normalized.is_empty() || !normalized.contains('.') {
        return None;
    }
    if is_public_suffix(normalized) {
        return None;
    }
    if host != normalized && !host.ends_with(&format!(".{normalized}")) {
        return None;
    }
    Some(format!(".{normalized}"))
}

fn is_public_suffix(domain: &str) -> bool {
    const SUFFIXES: [&str; 12] = [
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "com.br", "com.mx", "co.jp",
        "co.nz", "co.za", "com.tr",
    ];
    SUFFIXES.contains(&domain)
}

fn parse_http_date(value: &str) -> Option<i64> {
    let format = format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    PrimitiveDateTime::parse(value, &format)
        .ok()
        .map(|moment| moment.assume_utc().unix_timestamp())
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("checkmate-cookies-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("dossier");
        path
    }

    #[test]
    fn retient_le_cookie_de_session() {
        let mut jar = CookieJar::default();
        jar.store(
            "cesar.example.fr",
            "/connexion",
            "PHPSESSID=secret; Path=/; HttpOnly; SameSite=Lax",
        );
        let cookie = jar.get("cesar.example.fr", "PHPSESSID").expect("cookie");
        assert_eq!(cookie.value, "secret");
        assert!(cookie.http_only);
        assert_eq!(cookie.same_site.as_deref(), Some("Lax"));
        assert_eq!(
            jar.header("cesar.example.fr", "/", true).as_deref(),
            Some("PHPSESSID=secret")
        );
        assert!(jar.get("autre.example.fr", "PHPSESSID").is_none());
    }

    #[test]
    fn supprime_sur_max_age_zero() {
        let mut jar = CookieJar::default();
        jar.store("cesar.example.fr", "/", "PHPSESSID=a; Path=/");
        jar.store("cesar.example.fr", "/", "PHPSESSID=; Path=/; Max-Age=0");
        assert!(jar.is_empty());
    }

    #[test]
    fn relit_et_reecrit_un_fichier_python() {
        let dir = temporary("python");
        let path = dir.join("cookies.json");
        fs::write(
            &path,
            r#"[
  {
    "name": "PHPSESSID",
    "value": "abc",
    "domain": ".cesar.example.fr",
    "path": "/",
    "secure": true,
    "expires": 4102444800,
    "discard": false,
    "rest": {"HttpOnly": true, "SameSite": "Strict"}
  }
]"#,
        )
        .expect("ecriture");
        let jar = CookieJar::load(&path, "cesar.example.fr");
        assert_eq!(jar.len(), 1);
        assert!(jar.header("cesar.example.fr", "/", false).is_none());
        jar.save(&path).expect("sauvegarde");
        let reparsed = CookieJar::load(&path, "cesar.example.fr");
        assert_eq!(
            reparsed
                .get("cesar.example.fr", "PHPSESSID")
                .map(|c| c.value.as_str()),
            Some("abc")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignore_un_fichier_illisible() {
        let dir = temporary("broken");
        let path = dir.join("cookies.json");
        fs::write(&path, "{pas une liste").expect("ecriture");
        assert!(CookieJar::load(&path, "cesar.example.fr").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn respecte_le_chemin() {
        assert!(path_matches("/a/b", "/a"));
        assert!(path_matches("/a", "/a"));
        assert!(!path_matches("/ab", "/a"));
        assert_eq!(default_path("/a/b/c"), "/a/b");
        assert_eq!(default_path("/"), "/");
    }

    #[test]
    fn un_cookie_sans_domain_reste_sur_son_hote() {
        let mut jar = CookieJar::default();
        jar.store("cesar.example.fr", "/", "PHPSESSID=secret; Path=/");
        assert!(jar.get("cesar.example.fr", "PHPSESSID").is_some());
        assert!(jar.get("autre.cesar.example.fr", "PHPSESSID").is_none());
    }

    #[test]
    fn un_domain_parent_valide_est_accepte() {
        let mut jar = CookieJar::default();
        jar.store(
            "cesar.example.fr",
            "/",
            "PHPSESSID=secret; Path=/; Domain=example.fr",
        );
        assert!(jar.get("cesar.example.fr", "PHPSESSID").is_some());
        assert!(jar.get("autre.example.fr", "PHPSESSID").is_some());
        assert!(jar.get("evil.fr", "PHPSESSID").is_none());
    }

    #[test]
    fn un_domain_etranger_ou_public_est_refuse() {
        let mut jar = CookieJar::default();
        jar.store(
            "cesar.example.fr",
            "/",
            "PHPSESSID=secret; Path=/; Domain=evil.fr",
        );
        jar.store(
            "cesar.example.fr",
            "/",
            "PHPSESSID=secret; Path=/; Domain=fr",
        );
        assert!(jar.is_empty());
    }
}
