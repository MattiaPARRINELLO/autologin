//! Coeur metier de CheckMate.
//!
//! Cette crate ne fait aucune entree/sortie : pas de fichier, pas de reseau,
//! pas d'horloge systeme, pas de dependance a une plateforme. Le temps, les
//! sockets, le trousseau et le systeme de fichiers sont fournis par les autres
//! crates. Les regles de frontiere sont verifiees par
//! `scripts/check-boundaries.py`.

/// Identite de marque, surchargeable a la compilation.
///
/// La release officielle ne definit aucune variable : le produit reste
/// CheckMate. Le workflow `jerkmate.yml` compile la meme source avec
/// `CHECKMATE_BRAND_NAME` et `CHECKMATE_BRAND_DISTRIBUTION` pour produire la
/// variante prank sans toucher au tir de release normal.
pub mod brand {
    /// Nom affiche du produit.
    pub const NAME: &str = match option_env!("CHECKMATE_BRAND_NAME") {
        Some(name) => name,
        None => "CheckMate",
    };

    /// Prefixe des archives et installeurs de cette distribution.
    ///
    /// Sert aussi de prefixe d'asset pour les mises a jour : une installation
    /// JerkMate ne telecharge que les paquets JerkMate.
    pub const DISTRIBUTION: &str = match option_env!("CHECKMATE_BRAND_DISTRIBUTION") {
        Some(name) => name,
        None => "CheckMate",
    };

    /// Vrai pour la variante prank (logo et palette MLG).
    pub const ALTERNATE: bool = option_env!("CHECKMATE_BRAND_ALTERNATE").is_some();
}

/// Nom affiche du produit.
pub const NAME: &str = brand::NAME;

/// Version du workspace Rust.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Delai avant d'annoncer que CESAR met du temps a repondre.
pub const SLOW_RESPONSE_SECONDS: u64 = 8;

/// Delai avant d'annoncer que CESAR est tres lent.
pub const VERY_SLOW_RESPONSE_SECONDS: u64 = 20;

pub mod actions;
pub mod analytics;
pub mod broadcast;
pub mod capture;
pub mod config;
pub mod detection;
pub mod engine;
pub mod html;
pub mod login;
pub mod policy;
pub mod release_notes;
pub mod remote_selectors;
pub mod schedule;
pub mod setup;
pub mod signal;
pub mod signature;
pub mod state;
pub mod status;
pub mod support;
pub mod timefmt;
pub mod updates;
pub mod vacation;

#[cfg(test)]
mod tests {
    use super::{NAME, VERSION};

    #[test]
    fn le_nom_est_renseigne() {
        assert_ne!(NAME, "");
    }

    #[test]
    fn la_version_suit_le_workspace() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
    }
}
