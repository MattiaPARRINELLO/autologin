//! Mise au premier plan de la fenetre d'animation de signature.
//!
//! Windows refuse `SetForegroundWindow` a un processus en arriere-plan, et
//! forcer l'activation volerait le focus clavier a la saisie en cours. La
//! fenetre est donc creee non visible, puis montree au-dessus des autres
//! (`HWND_TOPMOST`) sans activation : elle reste visible devant le navigateur
//! CESAR pendant toute la signature puis disparait avec la fenetre. Linux et
//! macOS gardent l'activation classique de GPUI, sans changement de
//! comportement.
//!
//! Le clignotement dans la barre des taches n'est pas utilise : la fenetre est
//! creee en `WindowKind::PopUp`, donc avec `WS_EX_TOOLWINDOW`, et n'a aucune
//! entree dans la barre des taches a faire clignoter.
//!
//! Le seul appel Win32 vit dans `checkmate-win`, pour que cette crate reste
//! sous la regle `unsafe_code = "forbid"` du workspace.

/// Titre de la fenetre d'animation de signature.
///
/// Il porte le nom de la marque compilee : il est affiche par la fenetre et
/// n'est jamais code en dur.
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

/// Rectangle de fenetre en pixels physiques, coin superieur gauche inclus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Convertit des coordonnees logiques GPUI en pixels physiques Win32.
///
/// GPUI expose `Bounds<Pixels>` en coordonnees logiques ; `SetWindowPos`
/// attend des pixels physiques. L'arrondi evite une fenetre decalee d'un pixel
/// sur les affichages a facteur d'echelle non entier (125 %, 150 %).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "coordonnees ecran bornees ; `round` puis conversion saturante de Rust"
)]
pub fn physical_rect(x: f32, y: f32, width: f32, height: f32, scale_factor: f32) -> PhysicalRect {
    PhysicalRect {
        x: (x * scale_factor).round() as i32,
        y: (y * scale_factor).round() as i32,
        width: (width * scale_factor).round() as i32,
        height: (height * scale_factor).round() as i32,
    }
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
            "le titre affiche suit la marque compilee"
        );
    }

    #[test]
    fn le_rectangle_suit_le_facteur_d_echelle() {
        assert_eq!(
            physical_rect(100.0, 50.0, 470.0, 340.0, 1.0),
            PhysicalRect {
                x: 100,
                y: 50,
                width: 470,
                height: 340,
            }
        );
        assert_eq!(
            physical_rect(100.0, 50.0, 470.0, 340.0, 1.5),
            PhysicalRect {
                x: 150,
                y: 75,
                width: 705,
                height: 510,
            }
        );
        assert_eq!(
            physical_rect(10.0, 10.0, 3.0, 3.0, 1.25),
            PhysicalRect {
                x: 13,
                y: 13,
                width: 4,
                height: 4,
            },
            "un arrondi entier evite un decalage d'un pixel"
        );
    }
}
