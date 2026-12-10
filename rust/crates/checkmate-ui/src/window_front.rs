//! Mise au premier plan de la fenetre d'animation de signature.
//!
//! Windows refuse `SetForegroundWindow` a un processus en arriere-plan, et
//! forcer l'activation volerait le focus clavier a la saisie en cours. On pose
//! donc la fenetre au-dessus des autres (`HWND_TOPMOST`) sans l'activer : elle
//! reste visible devant le navigateur CESAR pendant toute la signature puis
//! disparait avec la fenetre. Linux et macOS gardent l'activation classique de
//! GPUI, sans changement de comportement.
//!
//! Le clignotement dans la barre des taches n'est pas utilise : la fenetre est
//! creee en `WindowKind::PopUp`, donc avec `WS_EX_TOOLWINDOW`, et n'a aucune
//! entree dans la barre des taches a faire clignoter.

/// Titre de la fenetre d'animation de signature.
///
/// Il porte le nom de la marque compilee : la fenetre Win32 est retrouvee par
/// ce titre exact, il ne doit donc jamais etre code en dur.
#[must_use]
pub fn signature_popup_title() -> String {
    format!("{} - signature", checkmate_core::NAME)
}

/// Facon de faire apparaitre la fenetre d'animation au-dessus des autres.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Raise {
    /// Windows : toujours au-dessus, sans voler le focus clavier.
    Topmost,
    /// Linux et macOS : activation de la fenetre par GPUI.
    Activate,
}

/// Strategie de mise au premier plan pour la plateforme courante.
#[must_use]
pub fn raise_plan() -> Raise {
    if cfg!(windows) {
        Raise::Topmost
    } else {
        Raise::Activate
    }
}

/// Pose la fenetre au-dessus des autres sans l'activer ni deplacer son contenu.
///
/// A appeler juste apres la creation de la fenetre, titre connu.
#[cfg(windows)]
pub fn raise_topmost_window(title: &str) {
    if let Err(error) = place_topmost(title) {
        checkmate_platform::log::warn(&format!("fenetre d'animation hors premier plan : {error}"));
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Win32 n'a pas d'API sure ; le bloc est le seul unsafe de la crate"
)]
fn place_topmost(title: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{GetLastError, HWND};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetWindowPos,
    };

    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` est une chaine UTF-16 terminee par un zero, valide le
    // temps de l'appel. Les autres arguments sont des constantes Win32.
    let hwnd: HWND = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
    if hwnd.is_null() {
        return Err(format!("fenetre introuvable : {title}"));
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
    // SAFETY: `hwnd` vient de `FindWindowW`, le reste est constant. Sans
    // `SWP_NOACTIVATE`, Windows activerait la fenetre et prendrait le clavier.
    let placed = unsafe { SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags) };
    if placed == 0 {
        return Err(format!("SetWindowPos a echoue (code {})", unsafe {
            GetLastError()
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_plan_suit_la_plateforme() {
        let attendu = if cfg!(windows) {
            Raise::Topmost
        } else {
            Raise::Activate
        };
        assert_eq!(
            raise_plan(),
            attendu,
            "Linux et macOS gardent l'activation GPUI, Windows passe en topmost"
        );
    }

    #[test]
    fn le_titre_suit_la_marque_compilee() {
        assert_eq!(
            signature_popup_title(),
            format!("{} - signature", checkmate_core::NAME),
            "le titre sert a retrouver la fenetre Win32 a poser au-dessus"
        );
    }
}
