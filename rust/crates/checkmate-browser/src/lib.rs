//! Navigateur CDP de CheckMate.
//!
//! Tranche T5 : Chrome for Testing est telecharge au premier lancement, lance
//! avec les arguments de `browser.py`, pilote par le protocole CDP via
//! `chromiumoxide`, puis utilise pour rejouer la signature CESAR. Aucun appel a
//! Playwright ni a Python.
//!
//! Le crate ne connait ni les chemins de l'application ni le trousseau : le
//! moteur lui passe la configuration, le dossier d'installation, le dossier de
//! diagnostic et, si elle existe, la valeur du cookie `PHPSESSID`. Cette valeur
//! n'apparait jamais dans un message d'erreur ou dans un journal.

pub mod canvas_lifecycle;
pub mod confirm;
pub mod console_capture;
pub mod diagnostics;
pub mod download;
pub mod error;
pub mod input_events;
pub mod launch;
pub mod lifecycle;
pub mod overlay;
pub mod sampling;
pub mod session;
pub mod sign;
pub mod trace;

pub use error::{BrowserError, SignError};
