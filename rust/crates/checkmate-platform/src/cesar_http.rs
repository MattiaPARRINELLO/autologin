//! Session HTTP CESAR : cookie jar partage, connexion CSRF, etape CVEC.
//!
//! Port de `HttpCesarSession` dans `http_session.py`. Le transport est un
//! `ureq` epingle avec des redirections suivies a la main : c'est le seul moyen
//! de voir chaque `Set-Cookie` d'un enchainement de redirections, comme le fait
//! `curl_cffi`. Les cookies sont partages avec Python via `http_cookies_file`.
//!
//! Aucun mot de passe, jeton CSRF ou valeur de cookie n'apparait dans un
//! message d'erreur ou dans un journal.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use checkmate_core::config::Config;
use checkmate_core::detection::{self, AttendanceSignal};
use checkmate_core::html;
use checkmate_core::login;
use time::Date;

use crate::cookies::CookieJar;

/// Cookie de session CESAR.
pub const SESSION_COOKIE: &str = "PHPSESSID";

/// Identite envoyee a CESAR, comme l'impersonation Chrome de Python.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";
const TIMEOUT: Duration = Duration::from_secs(45);
const MAX_REDIRECTS: usize = 10;
/// Delai minimal entre deux reconnexions forcees apres une page inattendue.
///
/// Sans ce garde-fou, un CESAR qui ne renvoie plus son calendrier ferait un
/// login complet a chaque cycle de sondage.
const FORCED_LOGIN_COOLDOWN: Duration = Duration::from_mins(10);

/// Panne de transport qui empeche une detection fiable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError(pub String);

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TransportError {}

impl From<String> for TransportError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

/// Reponse apres redirections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub status: u16,
    pub body: String,
    pub url: String,
    pub retry_after: Option<String>,
}

impl Fetched {
    fn check(&self) -> Result<(), TransportError> {
        if login::is_password_expiry_path(path_of(&self.url)) {
            return Err(TransportError(login::EXPIRED_PASSWORD.to_owned()));
        }
        login::classify_response(self.status, &self.body, self.retry_after.as_deref())
            .map_err(TransportError)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
}

/// Session HTTP adossee a la configuration CESAR.
#[derive(Debug)]
pub struct CesarHttp {
    agent: ureq::Agent,
    jar: CookieJar,
    cookie_path: PathBuf,
    base_url: String,
    login_url: String,
    login_path: String,
    dashboard_url: String,
    username: String,
    password: String,
    origin: Origin,
    last_forced_login: Option<Instant>,
}

impl CesarHttp {
    /// Ouvre la session, en se connectant si aucun cookie de session ne traine.
    pub fn open(config: &Config) -> Result<Self, TransportError> {
        let base_url = config.cesar.base_url.trim_end_matches('/').to_owned();
        let login_url = config.cesar.login_url();
        let dashboard_url = config.cesar.dashboard_url();
        let host = host_of(&base_url)?;
        let origin = origin_of(&base_url)?;
        if origin.scheme == "http" && !is_loopback(&origin.host) {
            return Err(TransportError(
                "CESAR doit utiliser HTTPS hors emulateur local".to_owned(),
            ));
        }
        let jar = CookieJar::load(&config.watcher.http_cookies_file, &host);
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .max_redirects(0)
            .build()
            .into();
        let mut session = Self {
            agent,
            jar,
            cookie_path: config.watcher.http_cookies_file.clone(),
            base_url,
            login_url,
            login_path: config.cesar.login_path.clone(),
            dashboard_url,
            username: config.cesar.username.clone(),
            password: config.cesar.password.clone(),
            origin,
            last_forced_login: None,
        };
        if session.jar.get(&host, SESSION_COOKIE).is_none() {
            session.login()?;
        }
        Ok(session)
    }

    /// Cookie de session courant, sans exposer sa valeur.
    #[must_use]
    pub fn has_session(&self) -> bool {
        host_of(&self.base_url).is_ok_and(|host| self.jar.get(&host, SESSION_COOKIE).is_some())
    }

    /// Refuse toute URL qui sort de l'origine CESAR configuree.
    fn check_origin(&self, url: &str) -> Result<(), TransportError> {
        let origin = origin_of(url)?;
        if origin == self.origin {
            return Ok(());
        }
        Err(TransportError(format!(
            "redirection CESAR hors origine refusee : {}",
            origin.display()
        )))
    }

    /// Valeur du cookie de session, pour l'injection CDP.
    ///
    /// Le moteur la transmet directement au navigateur sans la journaliser.
    #[must_use]
    pub fn session_cookie(&self) -> Option<String> {
        let host = host_of(&self.base_url).ok()?;
        self.jar
            .get(&host, SESSION_COOKIE)
            .map(|cookie| cookie.value.clone())
    }

    /// Connexion CSRF puis etape CVEC.
    pub fn login(&mut self) -> Result<(), TransportError> {
        let page = self.follow(Method::Get, self.login_url.clone(), None, &[])?;
        page.check()?;
        let csrf = html::first_input(&page.body, login::CSRF_FIELD)?;
        let fields = login::login_fields(&self.username, &self.password, &csrf);
        let headers = login::login_headers(&self.base_url, &self.login_url);
        let response = self.follow(Method::Post, page.url.clone(), Some(&fields), &headers)?;
        self.finish_login(&response)
    }

    fn finish_login(&mut self, response: &Fetched) -> Result<(), TransportError> {
        response.check()?;
        let path = path_of(&response.url);
        if login::is_login_path(path, &self.login_path) {
            return Err(TransportError(login::REFUSED_LOGIN.to_owned()));
        }
        if login::is_cvec_path(path) {
            self.skip_cvec(response)?;
            return Ok(());
        }
        self.save_cookies();
        Ok(())
    }

    fn skip_cvec(&mut self, response: &Fetched) -> Result<(), TransportError> {
        let token = html::first_input(&response.body, login::CVEC_FIELD)?;
        let fields = login::cvec_fields(&token);
        let skipped = self.follow(Method::Post, response.url.clone(), Some(&fields), &[])?;
        skipped.check()?;
        let path = path_of(&skipped.url);
        if login::is_login_path(path, &self.login_path) || login::is_cvec_path(path) {
            return Err(TransportError(login::BLOCKED_CVEC.to_owned()));
        }
        self.save_cookies();
        Ok(())
    }

    /// Tableau de bord, apres renouvellement de session si besoin.
    pub fn dashboard(&mut self) -> Result<Fetched, TransportError> {
        self.dashboard_with_login(true).map(|(fetched, _)| fetched)
    }

    /// Tableau de bord, avec ou sans reconnexion automatique sur `/connexion`.
    ///
    /// Le drapeau indique si cette lecture a deja fait un login. `check` s'en
    /// sert pour ne pas en relancer un second quand la page reste inattendue.
    fn dashboard_with_login(&mut self, relogin: bool) -> Result<(Fetched, bool), TransportError> {
        let response = self.follow(Method::Get, self.dashboard_url.clone(), None, &[])?;
        response.check()?;
        if !login::is_login_path(path_of(&response.url), &self.login_path) {
            return Ok((response, false));
        }
        if !relogin {
            return Err(TransportError(login::EXPIRED_SESSION.to_owned()));
        }
        self.login()?;
        let refreshed = self.follow(Method::Get, self.dashboard_url.clone(), None, &[])?;
        refreshed.check()?;
        if login::is_login_path(path_of(&refreshed.url), &self.login_path) {
            return Err(TransportError(login::EXPIRED_SESSION.to_owned()));
        }
        Ok((refreshed, true))
    }

    /// Ecrit le jar au mieux : un echec coute seulement une reconnexion.
    /// Detecte un emargement ouvert, ou `None`.
    ///
    /// Une page inattendue est traitee comme une session peut-etre invalide :
    /// CESAR peut servir son formulaire sur l'URL du tableau de bord sans
    /// redirection, auquel cas `dashboard` ne voit pas `/connexion` et ne se
    /// reconnecte jamais. La reconnexion est bornee par un delai pour ne pas
    /// transformer une vraie panne CESAR en boucle de logins, et elle est
    /// inutile si le tableau de bord vient deja de se reconnecter.
    pub fn check(&mut self, today: Date) -> Result<Option<AttendanceSignal>, TransportError> {
        let (response, logged_in) = self.dashboard_with_login(true)?;
        match detection::calendar_signal(&response.body, today) {
            Ok(signal) => Ok(signal),
            Err(error) if !logged_in && self.should_force_login(&error) => {
                self.last_forced_login = Some(Instant::now());
                self.jar.clear();
                self.login()?;
                let (refreshed, _) = self.dashboard_with_login(false)?;
                detection::calendar_signal(&refreshed.body, today)
                    .map_err(|error| TransportError(page_context(&error, &refreshed)))
            }
            Err(error) => Err(TransportError(page_context(&error, &response))),
        }
    }

    /// Reconnexion utile pour cette erreur et autorisee par le delai.
    fn should_force_login(&self, error: &str) -> bool {
        forced_login_due(error, self.last_forced_login)
    }

    /// Ecrit le jar au mieux : un echec coute seulement une reconnexion.
    fn save_cookies(&self) {
        let _ = self.jar.save(&self.cookie_path);
    }

    fn follow(
        &mut self,
        method: Method,
        url: String,
        form: Option<&[(String, String)]>,
        headers: &[(String, String)],
    ) -> Result<Fetched, TransportError> {
        let mut current = url;
        let mut method = method;
        for _ in 0..=MAX_REDIRECTS {
            self.check_origin(&current)?;
            let host = host_of(&current)?;
            let path = path_of(&current).to_owned();
            let secure = current.starts_with("https://");
            let cookie = self.jar.header(&host, &path, secure);
            let mut response = if let (Method::Post, Some(fields)) = (method, form) {
                let mut request = self
                    .agent
                    .post(&current)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept", ACCEPT);
                if let Some(cookie) = cookie {
                    request = request.header("Cookie", &cookie);
                }
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                request
                    .send_form(fields.iter().map(|(name, value)| (name, value)))
                    .map_err(|error| transport_reason(&error))?
            } else {
                let mut request = self
                    .agent
                    .get(&current)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept", ACCEPT);
                if let Some(cookie) = cookie {
                    request = request.header("Cookie", &cookie);
                }
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                request.call().map_err(|error| transport_reason(&error))?
            };
            let status = response.status().as_u16();
            let retry_after = header_value(&response, "retry-after");
            let cookies: Vec<String> = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|value| value.to_str().ok().map(str::to_owned))
                .collect();
            for cookie in cookies {
                self.jar.store(&host, &path, &cookie);
            }
            if let Some(location) = header_value(&response, "location")
                && matches!(status, 301..=303 | 307 | 308)
            {
                current = resolve_url(&current, &location)?;
                self.check_origin(&current)?;
                if matches!(status, 301..=303) {
                    method = Method::Get;
                }
                continue;
            }
            let body = response
                .body_mut()
                .read_to_string()
                .map_err(|error| TransportError(format!("lecture CESAR impossible : {error}")))?;
            return Ok(Fetched {
                status,
                body,
                url: current,
                retry_after,
            });
        }
        Err(TransportError("trop de redirections CESAR".to_owned()))
    }
}

fn transport_reason(error: &ureq::Error) -> TransportError {
    TransportError(format!("transport CESAR indisponible : {error}"))
}

fn header_value(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl Origin {
    fn display(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }
}

fn origin_of(url: &str) -> Result<Origin, TransportError> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| TransportError("URL CESAR invalide".to_owned()))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(TransportError("URL CESAR invalide".to_owned()));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, explicit) = split_authority(authority)?;
    let port = explicit.or(match scheme.as_str() {
        "https" => Some(443),
        _ => Some(80),
    });
    Ok(Origin { scheme, host, port })
}

fn split_authority(authority: &str) -> Result<(String, Option<u16>), TransportError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| TransportError("hote CESAR invalide".to_owned()))?;
        let port = match tail.strip_prefix(':') {
            Some(value) => Some(
                value
                    .parse::<u16>()
                    .map_err(|_| TransportError("port CESAR invalide".to_owned()))?,
            ),
            None => None,
        };
        return Ok((host.to_ascii_lowercase(), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, value)) if value.chars().all(|c| c.is_ascii_digit()) && !value.is_empty() => (
            host,
            Some(
                value
                    .parse::<u16>()
                    .map_err(|_| TransportError("port CESAR invalide".to_owned()))?,
            ),
        ),
        _ => (authority, None),
    };
    if host.is_empty() {
        return Err(TransportError("hote CESAR invalide".to_owned()));
    }
    Ok((host.to_ascii_lowercase(), port))
}

fn is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

/// Hote d'une URL absolue, sans port ni identifiants.
pub fn host_of(url: &str) -> Result<String, TransportError> {
    let rest = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| TransportError("URL CESAR invalide".to_owned()))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() {
        return Err(TransportError("hote CESAR invalide".to_owned()));
    }
    Ok(host.to_lowercase())
}

/// Une page inattendue merite une reconnexion, au plus une fois par delai.
fn forced_login_due(error: &str, last: Option<Instant>) -> bool {
    error == detection::CALENDAR_ABSENT
        && last.is_none_or(|attempt| attempt.elapsed() >= FORCED_LOGIN_COOLDOWN)
}

/// Ajoute au message ce qu'il faut pour identifier la page recue.
///
/// Sans cela, « calendrier absent » ne distingue pas une page de connexion,
/// une maintenance ou une reponse tronquee.
fn page_context(error: &str, fetched: &Fetched) -> String {
    format!(
        "{error} (HTTP {}, {}, {} octets)",
        fetched.status,
        path_of(&fetched.url),
        fetched.body.len()
    )
}

/// Chemin d'une URL, sans requete ni fragment.
#[must_use]
pub fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let start = rest.find('/').unwrap_or(rest.len());
    let path = &rest[start..];
    let end = path.find(['?', '#']).unwrap_or(path.len());
    if end == 0 { "/" } else { &path[..end] }
}

fn resolve_url(base: &str, location: &str) -> Result<String, TransportError> {
    let location = location.trim();
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_owned());
    }
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| TransportError("URL CESAR invalide".to_owned()))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if location.starts_with("//") {
        return Ok(format!("{scheme}:{location}"));
    }
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    let path = path_of(base);
    let directory = path.rfind('/').map_or("/", |index| &path[..=index]);
    Ok(format!("{scheme}://{authority}{directory}{location}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lit_host_et_chemin() {
        assert_eq!(
            host_of("https://cesar.example.fr/x").as_deref(),
            Ok("cesar.example.fr")
        );
        assert_eq!(
            host_of("https://user:pass@cesar.example.fr:8443/").as_deref(),
            Ok("cesar.example.fr")
        );
        assert!(host_of("pas une url").is_err());
        assert_eq!(path_of("https://a.fr"), "/");
        assert_eq!(path_of("https://a.fr/x?y=1"), "/x");
        assert_eq!(path_of("https://a.fr/x#z"), "/x");
    }

    #[test]
    fn resout_les_redirections() {
        let base = "https://a.fr/connexion";
        assert_eq!(resolve_url(base, "/").as_deref(), Ok("https://a.fr/"));
        assert_eq!(
            resolve_url(base, "upload/cvec").as_deref(),
            Ok("https://a.fr/upload/cvec")
        );
        assert_eq!(
            resolve_url(base, "//b.fr/x").as_deref(),
            Ok("https://b.fr/x")
        );
        assert_eq!(
            resolve_url(base, "https://c.fr/y").as_deref(),
            Ok("https://c.fr/y")
        );
    }

    #[test]
    fn compare_schema_hote_et_port_de_l_origine() {
        assert_eq!(origin_of("https://a.fr/x"), origin_of("https://a.fr:443/y"));
        assert_ne!(
            origin_of("https://a.fr/x"),
            origin_of("https://a.fr:8443/y")
        );
        assert_ne!(origin_of("https://a.fr/x"), origin_of("http://a.fr/x"));
        assert_ne!(origin_of("https://a.fr/x"), origin_of("https://b.fr/x"));
        assert!(origin_of("pas une url").is_err());
    }

    #[test]
    fn http_reste_limite_a_la_boucle_locale() {
        assert!(is_loopback("localhost"));
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("127.0.0.2"));
        assert!(is_loopback("::1"));
        assert!(!is_loopback("127.cesar.example.fr"));
        assert!(!is_loopback("cesar.example.fr"));
    }

    #[test]
    fn decrit_la_page_recue() {
        let fetched = Fetched {
            status: 200,
            body: "abc".to_owned(),
            url: "https://a.fr/x?y=1".to_owned(),
            retry_after: None,
        };
        assert_eq!(
            page_context(detection::CALENDAR_ABSENT, &fetched),
            format!("{} (HTTP 200, /x, 3 octets)", detection::CALENDAR_ABSENT)
        );
    }

    #[test]
    fn refuse_la_page_de_mot_de_passe_expire() {
        let fetched = Fetched {
            status: 200,
            body: "abc".to_owned(),
            url: "https://a.fr/expiration-mot-de-passe".to_owned(),
            retry_after: None,
        };
        assert_eq!(
            fetched.check().unwrap_err().0,
            checkmate_core::login::EXPIRED_PASSWORD
        );
        assert!(!forced_login_due(
            checkmate_core::login::EXPIRED_PASSWORD,
            None
        ));
    }

    #[test]
    fn limite_les_reconnexions_forcees() {
        assert!(forced_login_due(detection::CALENDAR_ABSENT, None));
        assert!(!forced_login_due("transport CESAR indisponible", None));
        assert!(!forced_login_due(
            detection::CALENDAR_ABSENT,
            Some(Instant::now())
        ));
        assert!(forced_login_due(
            detection::CALENDAR_ABSENT,
            Some(
                Instant::now()
                    .checked_sub(FORCED_LOGIN_COOLDOWN)
                    .expect("instant")
            )
        ));
    }
}

#[cfg(test)]
mod integration {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;

    use checkmate_core::config::{self, Config, DefaultPaths};

    use super::*;

    fn directory(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("checkmate-cesar-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dossier");
        path
    }

    fn respond(stream: &mut std::net::TcpStream, status: u16, extra: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    }

    fn read_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];
        while let Ok(read) = stream.read(&mut chunk) {
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer);
            if let Some(header_end) = text.find("\r\n\r\n") {
                let length = text[..header_end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if buffer.len() >= header_end + 4 + length {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&buffer).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_owned();
        let headers = lines.collect::<Vec<_>>().join("\n");
        (request_line, headers, body.to_owned())
    }

    fn config_for(port: u16, dir: &std::path::Path) -> Config {
        let mut config =
            config::default_config(&DefaultPaths::placeholder(), checkmate_core::VERSION);
        config.cesar.base_url = format!("http://127.0.0.1:{port}");
        config.cesar.username = "demo".to_owned();
        config.cesar.password = "demo".to_owned();
        config.watcher.http_cookies_file = dir.join("http-cookies.json");
        config
    }

    #[test]
    fn login_complet_avec_cvec_et_cookie() {
        let dir = directory("login");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let server = std::thread::spawn(move || {
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().expect("connexion");
                let (line, _headers, _body) = read_request(&mut stream);
                if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input name="_csrf_token" value="tok"></form>"#,
                    );
                } else if line.starts_with("POST /connexion") {
                    respond(
                        &mut stream,
                        303,
                        "Location: /upload/cvec\r\nSet-Cookie: PHPSESSID=abc; Path=/; HttpOnly; SameSite=Lax\r\n",
                        "",
                    );
                } else if line.starts_with("GET /upload/cvec") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<input name="cvec_file[_token]" value="cv">"#,
                    );
                } else if line.starts_with("POST /upload/cvec") {
                    respond(&mut stream, 303, "Location: /\r\n", "");
                } else if line.starts_with("GET /") {
                    respond(&mut stream, 200, "", "<html>accueil</html>");
                } else {
                    respond(&mut stream, 404, "", "");
                }
            }
        });
        let config = config_for(port, &dir);
        let mut session = CesarHttp::open(&config).expect("session");
        assert!(session.has_session());
        assert_eq!(session.session_cookie().as_deref(), Some("abc"));
        let dashboard = session.dashboard().expect("tableau de bord");
        assert_eq!(dashboard.body, "<html>accueil</html>");
        let saved = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        assert_eq!(
            saved
                .get("127.0.0.1", SESSION_COOKIE)
                .map(|cookie| cookie.value.as_str()),
            Some("abc")
        );
        server.join().expect("serveur");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuse_les_identifiants_refuses() {
        let dir = directory("refus");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("connexion");
                let (line, _, _) = read_request(&mut stream);
                if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<input name="_csrf_token" value="tok">"#,
                    );
                } else {
                    respond(&mut stream, 303, "Location: /connexion?error=1\r\n", "");
                }
            }
        });
        let config = config_for(port, &dir);
        let error = CesarHttp::open(&config).expect_err("refus");
        assert_eq!(error.0, login::REFUSED_LOGIN);
        server.join().expect("serveur");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnecte_sur_une_page_de_connexion_sans_redirection() {
        let dir = directory("page-inattendue");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let config = config_for(port, &dir);
        let mut jar = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        jar.store(
            "127.0.0.1",
            "/",
            "PHPSESSID=stale; Path=/; HttpOnly; SameSite=Lax",
        );
        jar.save(&config.watcher.http_cookies_file).expect("jar");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arret = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("non bloquant");
            let mut authenticated = false;
            while !arret.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                // Sous Windows, le flux accepte herite du mode non bloquant.
                stream.set_nonblocking(false).expect("flux bloquant");
                let (line, headers, _) = read_request(&mut stream);
                if line.starts_with("POST /connexion") {
                    authenticated = true;
                    respond(
                        &mut stream,
                        303,
                        "Location: /\r\nSet-Cookie: PHPSESSID=fresh; Path=/; HttpOnly; SameSite=Lax\r\n",
                        "",
                    );
                } else if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input name="_csrf_token" value="tok"></form>"#,
                    );
                } else if authenticated && headers.to_ascii_lowercase().contains("phpsessid=fresh")
                {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<div data-tui-calendar-event-lesson-schedules-value="[]" data-tui-calendar-student-registration-value="{&quot;uuid&quot;:&quot;etudiant&quot;}" data-tui-calendar-max-time-attendance-value="60" data-tui-calendar-time-server-value="1700000030"></div>"#,
                    );
                } else {
                    // Formulaire de connexion servi sur l'URL du tableau de bord.
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input id="username"></form>"#,
                    );
                }
            }
        });

        let mut session = CesarHttp::open(&config).expect("session");
        let today = Date::from_calendar_date(2026, time::Month::November, 16).expect("date");
        let signal = session.check(today).expect("reconnexion");
        assert_eq!(signal, None);

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().expect("serveur");
        let saved = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        assert_eq!(
            saved
                .get("127.0.0.1", SESSION_COOKIE)
                .map(|cookie| cookie.value.as_str()),
            Some("fresh")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ne_force_qu_une_reconnexion_par_delai() {
        let dir = directory("cooldown-reconnexion");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let config = config_for(port, &dir);
        let mut jar = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        jar.store(
            "127.0.0.1",
            "/",
            "PHPSESSID=stale; Path=/; HttpOnly; SameSite=Lax",
        );
        jar.save(&config.watcher.http_cookies_file).expect("jar");

        let logins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compteur = std::sync::Arc::clone(&logins);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arret = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("non bloquant");
            while !arret.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                // Sous Windows, le flux accepte herite du mode non bloquant.
                stream.set_nonblocking(false).expect("flux bloquant");
                let (line, _, _) = read_request(&mut stream);
                if line.starts_with("POST /connexion") {
                    compteur.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    respond(
                        &mut stream,
                        303,
                        "Location: /\r\nSet-Cookie: PHPSESSID=fresh; Path=/; HttpOnly; SameSite=Lax\r\n",
                        "",
                    );
                } else if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input name="_csrf_token" value="tok"></form>"#,
                    );
                } else {
                    // Le dashboard renvoie toujours une page sans calendrier.
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input id="username"></form>"#,
                    );
                }
            }
        });

        let mut session = CesarHttp::open(&config).expect("session");
        let today = Date::from_calendar_date(2026, time::Month::November, 16).expect("date");
        let first = session.check(today).expect_err("page inattendue");
        assert!(first.0.contains(detection::CALENDAR_ABSENT));
        let second = session.check(today).expect_err("page inattendue");
        assert!(second.0.contains(detection::CALENDAR_ABSENT));

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().expect("serveur");
        assert_eq!(logins.load(std::sync::atomic::Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ne_reconnecte_pas_deux_fois_dans_le_meme_controle() {
        let dir = directory("double-login");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let config = config_for(port, &dir);
        let mut jar = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        jar.store(
            "127.0.0.1",
            "/",
            "PHPSESSID=stale; Path=/; HttpOnly; SameSite=Lax",
        );
        jar.save(&config.watcher.http_cookies_file).expect("jar");

        let logins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compteur = std::sync::Arc::clone(&logins);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arret = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("non bloquant");
            let mut authenticated = false;
            let mut dashboards = 0_u8;
            while !arret.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                stream.set_nonblocking(false).expect("flux bloquant");
                let (line, _, _) = read_request(&mut stream);
                if line.starts_with("POST /connexion") {
                    authenticated = true;
                    compteur.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    respond(
                        &mut stream,
                        303,
                        "Location: /\r\nSet-Cookie: PHPSESSID=fresh; Path=/; HttpOnly; SameSite=Lax\r\n",
                        "",
                    );
                } else if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input name="_csrf_token" value="tok"></form>"#,
                    );
                } else if authenticated && dashboards == 0 {
                    // Le GET qui suit le POST termine la connexion.
                    dashboards += 1;
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<div data-tui-calendar-event-lesson-schedules-value="[]" data-tui-calendar-student-registration-value="{&quot;uuid&quot;:&quot;etudiant&quot;}" data-tui-calendar-max-time-attendance-value="60" data-tui-calendar-time-server-value="1700000030"></div>"#,
                    );
                } else if authenticated {
                    // La session forcee expire aussitot : le dashboard renvoie
                    // vers la connexion, sans nouveau login.
                    respond(&mut stream, 303, "Location: /connexion\r\n", "");
                } else {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input id="username"></form>"#,
                    );
                }
            }
        });

        let mut session = CesarHttp::open(&config).expect("session");
        let today = Date::from_calendar_date(2026, time::Month::November, 16).expect("date");
        let error = session.check(today).expect_err("session expiree");
        assert_eq!(error.0, login::EXPIRED_SESSION);

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().expect("serveur");
        assert_eq!(logins.load(std::sync::atomic::Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ne_force_pas_un_login_apres_une_reconnexion_automatique() {
        let dir = directory("login-automatique");
        let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute");
        let port = listener.local_addr().expect("adresse").port();
        let config = config_for(port, &dir);
        let mut jar = CookieJar::load(&config.watcher.http_cookies_file, "127.0.0.1");
        jar.store(
            "127.0.0.1",
            "/",
            "PHPSESSID=stale; Path=/; HttpOnly; SameSite=Lax",
        );
        jar.save(&config.watcher.http_cookies_file).expect("jar");

        let logins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compteur = std::sync::Arc::clone(&logins);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arret = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("non bloquant");
            let mut authenticated = false;
            while !arret.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                stream.set_nonblocking(false).expect("flux bloquant");
                let (line, _, _) = read_request(&mut stream);
                if line.starts_with("POST /connexion") {
                    authenticated = true;
                    compteur.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    respond(
                        &mut stream,
                        303,
                        "Location: /\r\nSet-Cookie: PHPSESSID=fresh; Path=/; HttpOnly; SameSite=Lax\r\n",
                        "",
                    );
                } else if line.starts_with("GET /connexion") {
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input name="_csrf_token" value="tok"></form>"#,
                    );
                } else if authenticated {
                    // Page sans calendrier : le login a deja eu lieu.
                    respond(
                        &mut stream,
                        200,
                        "",
                        r#"<form><input id="username"></form>"#,
                    );
                } else {
                    respond(&mut stream, 303, "Location: /connexion\r\n", "");
                }
            }
        });

        let mut session = CesarHttp::open(&config).expect("session");
        let today = Date::from_calendar_date(2026, time::Month::November, 16).expect("date");
        let error = session.check(today).expect_err("page inattendue");
        assert!(error.0.contains(detection::CALENDAR_ABSENT));

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().expect("serveur");
        assert_eq!(logins.load(std::sync::atomic::Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
