//! Appels Win32 isoles pour l'interface native.
//!
//! Windows n'a pas d'API sure pour poser une fenetre au-dessus des autres sans
//! l'activer. Le crate confine ces appels hors de `checkmate-ui`, qui reste
//! sous la regle `unsafe_code = "forbid"` du workspace.

#![cfg(windows)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetClientRect, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_NOACTIVATE,
    WS_EX_TOPMOST,
};

/// Rectangle de la zone cliente en pixels physiques, coin superieur gauche inclus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Rectangle exterieur a partir du rectangle client demande.
///
/// GPUI raisonne en taille de client ; `SetWindowPos` attend le rectangle de
/// la fenetre complete. Sans cette conversion, une bordure ou une barre de
/// titre decale et retaille le contenu.
#[allow(
    unsafe_code,
    reason = "GetWindowRect, GetClientRect et ClientToScreen n'ont pas de wrapper sure"
)]
fn outer_rect(hwnd: HWND, client: Rect) -> Rect {
    let mut window_rect = RECT::default();
    let mut client_rect = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: `hwnd` est une fenetre valide et les structures de sortie sont
    // initialisees sur la pile du thread appelant.
    if unsafe {
        GetWindowRect(hwnd, &mut window_rect) == 0
            || GetClientRect(hwnd, &mut client_rect) == 0
            || ClientToScreen(hwnd, &mut origin) == 0
    } {
        return client;
    }
    let left = origin.x - window_rect.left;
    let top = origin.y - window_rect.top;
    let right = window_rect.right - (origin.x + client_rect.right);
    let bottom = window_rect.bottom - (origin.y + client_rect.bottom);
    Rect {
        x: client.x - left,
        y: client.y - top,
        width: client.width + left + right,
        height: client.height + top + bottom,
    }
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
    Ok(raw.hwnd.get())
}

/// Pose une fenetre deja creee au-dessus des autres, a ce rectangle.
///
/// A appeler hors d'un emprunt mutable de l'interface : GPUI recoit alors le
/// changement de taille et met son viewport a jour.
///
/// # Errors
///
/// Renvoie une erreur si `SetWindowPos` echoue, avec le code Win32.
pub fn place_topmost(hwnd: isize, rect: Rect) -> Result<(), String> {
    place_topmost_with(hwnd, rect, false)
}

/// Pose une fenetre deja creee au-dessus des autres, activable au clic.
///
/// Contrairement a [`place_topmost`], ne pose pas `WS_EX_NOACTIVATE` : la
/// fenetre de confirmation doit recevoir le clavier quand l'utilisateur clique
/// dedans. L'affichage se fait toujours sans voler le focus au demarrage.
///
/// # Errors
///
/// Renvoie une erreur si `SetWindowPos` echoue, avec le code Win32.
pub fn place_topmost_interactive(hwnd: isize, rect: Rect) -> Result<(), String> {
    place_topmost_with(hwnd, rect, true)
}

#[allow(
    unsafe_code,
    reason = "SetWindowPos n'a pas de wrapper sure ; l'appel Win32 est encapsule ici"
)]
fn place_topmost_with(hwnd: isize, rect: Rect, interactive: bool) -> Result<(), String> {
    let hwnd: HWND = hwnd as HWND;
    // SAFETY: `hwnd` vient du handle de la fenetre deja creee par GPUI sur ce
    // thread. Les styles etendus sont lus puis completes sur ce meme handle.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let desired = if interactive {
        (ex_style | WS_EX_TOPMOST) & !WS_EX_NOACTIVATE
    } else {
        ex_style | WS_EX_NOACTIVATE | WS_EX_TOPMOST
    };
    if desired != ex_style {
        // SAFETY: `hwnd` est valide sur ce thread ; `desired` ne fait qu'ajouter
        // deux styles documentes.
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired as isize) };
    }
    let outer = outer_rect(hwnd, rect);
    // SAFETY: `hwnd` vient du handle de la fenetre deja creee par GPUI sur ce
    // thread. `SWP_NOACTIVATE` interdit la prise de focus clavier, et les
    // coordonnees sont celles du client demande converties en fenetre complete.
    let placed = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            outer.x,
            outer.y,
            outer.width,
            outer.height,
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
    // SAFETY: `hwnd` est une fenetre valide du thread appelant. `ShowWindow`
    // sans activation force l'affichage d'une fenetre creee cachee meme si
    // `SWP_SHOWWINDOW` n'a pas suffi.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    Ok(())
}
