//! Appels Win32 isoles pour l'interface native.
//!
//! Windows n'a pas d'API sure pour poser une fenetre au-dessus des autres sans
//! l'activer. Le crate confine ces appels hors de `checkmate-ui`, qui reste
//! sous la regle `unsafe_code = "forbid"` du workspace.

#![cfg(windows)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{GetLastError, HWND};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
};

/// Rectangle en pixels physiques, coin superieur gauche inclus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Handle natif Win32 de la fenetre, quand il est disponible.
///
/// # Errors
///
/// Renvoie une erreur si le handle natif manque ou n'est pas Win32.
pub fn native_handle(window: &impl HasWindowHandle) -> Result<isize, String> {
    let handle = window
        .window_handle()
        .map_err(|error| format!("handle natif indisponible : {error}"))?;
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return Err("handle natif non Win32".to_owned());
    };
    Ok(raw.hwnd.get() as isize)
}

/// Pose une fenetre deja creee au-dessus des autres, a ce rectangle.
///
/// A appeler hors d'un emprunt mutable de l'interface : GPUI recoit alors le
/// changement de taille et met son viewport a jour.
///
/// # Errors
///
/// Renvoie une erreur si `SetWindowPos` echoue, avec le code Win32.
#[allow(
    unsafe_code,
    reason = "SetWindowPos n'a pas de wrapper sure ; l'appel Win32 est encapsule ici"
)]
pub fn place_topmost(hwnd: isize, rect: Rect) -> Result<(), String> {
    let hwnd: HWND = hwnd as HWND;
    // SAFETY: `hwnd` vient du handle de la fenetre deja creee par GPUI sur ce
    // thread. `SWP_NOACTIVATE` interdit la prise de focus clavier, et les
    // coordonnees sont celles demandees a la creation.
    let placed = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
    if placed == 0 {
        // SAFETY: `GetLastError` ne prend aucun argument et lit l'etat du
        // thread appelant.
        return Err(format!("SetWindowPos a echoue (code {})", unsafe {
            GetLastError()
        }));
    }
    Ok(())
}
