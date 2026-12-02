//! Parcours de mise a jour contre un serveur HTTP local.
//!
//! Le test ne joint pas GitHub : un serveur sert une reponse de releases, un
//! fichier `SHA256SUMS.txt` et une archive `tar.gz`. Il couvre la selection du
//! canal, le telechargement verifie, le refus d'une somme fausse, l'echec
//! reseau et l'installation detachee.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::thread;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use checkmate_core::policy::update_policy;
use checkmate_platform::http::Http;
use checkmate_platform::releases_io::fetch_releases_from;
#[cfg(target_os = "linux")]
use checkmate_platform::update_io::install;
use checkmate_platform::update_io::{download_update, sha256_file};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("checkmate-update-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("dossier temporaire");
    path
}

/// Sert chaque route une fois, puis garde l'ecoute ouverte jusqu'a la fin du
/// processus de test.
fn serve(build: impl FnOnce(&str) -> Vec<(String, Vec<u8>)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ecoute locale");
    let address = listener.local_addr().expect("adresse locale");
    let base = format!("http://{address}");
    let routes: BTreeMap<String, Vec<u8>> = build(&base).into_iter().collect();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = match routes.get(path) {
                Some(body) => ("200 OK", body.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    base
}

fn release_payload(tag: &str, base: &str) -> serde_json::Value {
    let version = tag.trim_start_matches("watcher-v");
    let archive = format!("CheckMate-linux-{version}.tar.gz");
    json!({
        "tag_name": tag,
        "name": tag,
        "prerelease": version.contains("-beta"),
        "html_url": format!("{base}/release/{version}"),
        "body": "CHECKMATE-MIGRATION: 0\nCHECKMATE-REQUIRED: 0",
        "assets": [
            {
                "name": archive,
                "browser_download_url": format!("{base}/{archive}"),
                "size": 0,
                "download_count": 0
            },
            {
                "name": "SHA256SUMS.txt",
                "browser_download_url": format!("{base}/SHA256SUMS.txt"),
                "size": 0,
                "download_count": 0
            }
        ]
    })
}

fn digest_of(path: &std::path::Path) -> String {
    sha256_file(path).expect("somme du fichier")
}

#[test]
fn selectionne_la_beta_et_telecharge_l_archive() {
    let directory = temp_dir("beta");
    let archive_name = "CheckMate-linux-1.0.0-beta.17.tar.gz";
    let payload = b"archive de test beta".to_vec();
    let source = directory.join(archive_name);
    fs::write(&source, &payload).expect("ecriture de la source");
    let checksums = format!("{}  {archive_name}\n", digest_of(&source));
    let _ = fs::remove_file(&source);

    let base = serve(|base| {
        let releases = json!([
            release_payload("watcher-v1.0.0-beta.16", base),
            release_payload("watcher-v1.0.0-beta.17", base),
        ]);
        vec![
            (
                "/releases".to_owned(),
                serde_json::to_vec(&releases).expect("releases"),
            ),
            ("/SHA256SUMS.txt".to_owned(), checksums.clone().into_bytes()),
            (format!("/{archive_name}"), payload.clone()),
        ]
    });

    let client = Http::default_client();
    let cache = directory.join("releases-cache.json");
    let releases = fetch_releases_from(&format!("{base}/releases"), &client, &cache)
        .expect("lecture des releases");
    let policy = update_policy("1.0.0-beta.16", "beta", &releases);
    let target = policy.install_target().expect("une cible beta");
    assert_eq!(target.tag, "watcher-v1.0.0-beta.17");

    let download = directory.join("telechargement");
    let downloaded =
        download_update(&client, target, &download, "linux").expect("telechargement verifie");
    assert_eq!(fs::read(&downloaded).expect("archive"), payload);
    assert!(download.join("SHA256SUMS.txt").is_file());

    let stable = update_policy("1.0.0-beta.16", "stable", &releases);
    assert!(stable.install_target().is_none());

    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn refuse_une_somme_sha256_fausse() {
    let directory = temp_dir("somme");
    let archive_name = "CheckMate-linux-1.0.0-beta.17.tar.gz";
    let payload = b"archive corrompue".to_vec();
    let checksums = format!("{}  {archive_name}\n", "0".repeat(64));

    let base = serve(|base| {
        let releases = json!([release_payload("watcher-v1.0.0-beta.17", base)]);
        vec![
            (
                "/releases".to_owned(),
                serde_json::to_vec(&releases).expect("releases"),
            ),
            ("/SHA256SUMS.txt".to_owned(), checksums.clone().into_bytes()),
            (format!("/{archive_name}"), payload.clone()),
        ]
    });

    let client = Http::default_client();
    let cache = directory.join("releases-cache.json");
    let releases = fetch_releases_from(&format!("{base}/releases"), &client, &cache)
        .expect("lecture des releases");
    let target = update_policy("1.0.0-beta.16", "beta", &releases)
        .install_target()
        .cloned()
        .expect("une cible beta");
    let download = directory.join("telechargement");
    let error = download_update(&client, &target, &download, "linux")
        .expect_err("une somme fausse doit etre refusee");
    assert!(error.0.contains("SHA256"), "erreur inattendue : {error}");

    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn reseau_injoignable_laisse_le_demarrage_ouvert() {
    let directory = temp_dir("reseau");
    let client = Http::new(Duration::from_millis(500));
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("port libre");
        listener.local_addr().expect("adresse").port()
    };
    let cache = directory.join("releases-cache.json");
    let error = fetch_releases_from(
        &format!("http://127.0.0.1:{port}/releases"),
        &client,
        &cache,
    )
    .expect_err("un serveur absent doit echouer");
    assert!(error.0.contains("reseau"), "erreur inattendue : {error}");

    // `required_release` ignore cette erreur (`.ok()?`) : sans releases, aucune
    // version minimale n'est connue et le demarrage reste autorise.
    let policy = update_policy("1.0.0-beta.17", "beta", &[]);
    assert!(!policy.blocks_startup());
    assert!(policy.install_target().is_none());

    let _ = fs::remove_dir_all(&directory);
}

#[cfg(target_os = "linux")]
fn checkmate_service_present() -> bool {
    Command::new("systemctl")
        .args(["--user", "cat", "checkmate-watcher.service"])
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(target_os = "linux")]
fn tar_available() -> bool {
    Command::new("tar")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(target_os = "linux")]
#[test]
fn installe_l_archive_et_nettoie_le_dossier() {
    use std::os::unix::fs::PermissionsExt;

    if !tar_available() {
        eprintln!("tar absent, test d'installation ignore");
        return;
    }
    if checkmate_service_present() {
        eprintln!("service checkmate-watcher present, test d'installation ignore");
        return;
    }

    let root = temp_dir("install");
    let stage = root.join("stage");
    let package = stage.join("CheckMate-linux-test");
    fs::create_dir_all(&package).expect("dossier du paquet");
    let marker = root.join("installe.txt");
    let script = format!(
        "#!/usr/bin/env bash\nset -eu\nprintf 'installe' > '{}'\n",
        marker.display()
    );
    let installer = package.join("install.sh");
    fs::write(&installer, script).expect("script d'installation");
    fs::set_permissions(&installer, fs::Permissions::from_mode(0o755))
        .expect("permissions du script");

    let archive = root.join("CheckMate-linux-test.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&stage)
        .arg("CheckMate-linux-test")
        .status()
        .expect("archivage");
    assert!(status.success(), "tar a echoue");

    let cleanup = root.join("telechargement");
    fs::create_dir_all(&cleanup).expect("dossier de nettoyage");
    install(&archive, Some(&cleanup)).expect("lancement de l'installation");

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && !marker.is_file() {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(marker.is_file(), "install.sh n'a pas ete execute");

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && cleanup.exists() {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(!cleanup.exists(), "dossier de telechargement non nettoye");

    let _ = fs::remove_dir_all(&root);
}
