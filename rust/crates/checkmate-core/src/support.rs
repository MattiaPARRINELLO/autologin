//! Regles du paquet de support : redaction et liste blanche de l'archive.
//!
//! Port de `support.py`. L'archive ne contient que trois fichiers nommes et les
//! traces de diagnostic sous `diagnostics/`. Tout mot de passe, cookie ou
//! signature est exclu avant l'ecriture. L'extrait de journal couvre le fichier
//! courant et ses cinq archives de rotation.

/// Nombre maximal de lignes de journal jointes.
///
/// La valeur couvre plus de sept jours de cycles quotidiens et plusieurs
/// confirmations multilignes : le paquet du 4 decembre s'arretait au
/// 30 novembre avec 400 lignes.
pub const MAX_LOG_LINES: usize = 3000;
/// Taille maximale de `logs.txt`, saut de ligne final compris.
///
/// Le plafond de 512 Kio borne la place des logs dans l'archive, meme quand
/// les six fichiers de rotation sont presque pleins.
pub const MAX_LOG_BYTES: usize = 512 * 1024;
/// Nombre d'archives de rotation prises en charge (`.1` a `.5`).
pub const LOG_BACKUPS: u32 = 5;
/// Taille maximale des diagnostics joints.
pub const MAX_DIAGNOSTIC_BYTES: u64 = 5_000_000;
/// Resume lisible.
pub const ARCHIVE_SUMMARY: &str = "diagnostic.txt";
/// Configuration sans secrets au format TOML.
pub const ARCHIVE_CONFIG: &str = "config-sans-secrets.toml";
/// Extrait du journal redige.
pub const ARCHIVE_LOGS: &str = "logs.txt";
/// Prefixe des traces de signature.
pub const ARCHIVE_DIAGNOSTICS: &str = "diagnostics/";
/// Marqueur de redaction.
pub const REDACTED: &str = "[ligne masquee]";

/// Vrai si la ligne contient un marqueur de secret.
#[must_use]
pub fn contains_secret(line: &str) -> bool {
    let lowered = line.to_lowercase();
    ["password", "passwd", "mot de passe"]
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Remplace une ligne sensible par un marqueur.
#[must_use]
pub fn redact_line(line: &str) -> &str {
    if contains_secret(line) {
        REDACTED
    } else {
        line
    }
}

/// Redige un texte ligne par ligne.
#[must_use]
pub fn redact(text: &str) -> String {
    text.lines().map(redact_line).collect::<Vec<_>>().join("\n")
}

/// Garde les dernieres lignes utiles avant redaction.
///
/// L'extrait est borne a la fois en nombre de lignes et en octets, en
/// conservant toujours les lignes les plus recentes.
#[must_use]
pub fn log_tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(MAX_LOG_LINES);
    let selected = lines[start..].join("\n");
    // L'archive ajoute un saut de ligne final : le reserver dans le plafond.
    bound_bytes(&redact(&selected), MAX_LOG_BYTES.saturating_sub(1))
}

/// Garde les dernieres lignes completes sous le plafond d'octets.
///
/// Le plafond s'applique au texte deja redige : une ligne courte avant
/// redaction peut devenir plus longue (`passwd` vers `[ligne masquee]`).
fn bound_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for line in text.split_inclusive('\n').rev() {
        if bytes + line.len() > limit {
            break;
        }
        bytes += line.len();
        kept.push(line);
    }
    kept.reverse();
    kept.concat()
}

/// Nom d'archive identique a Python.
#[must_use]
pub fn bundle_name(stamp: &str) -> String {
    format!("checkmate-support-{stamp}.zip")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masque_les_lignes_sensibles() {
        let text = "démarrage\npassword=secret\nmot de passe: autre\nsurveillance";
        let redacted = redact(text);
        assert!(redacted.contains("[ligne masquee]"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("autre"));
        assert!(redacted.contains("surveillance"));
    }

    #[test]
    fn garde_les_dernieres_lignes() {
        let text = (0..5000)
            .map(|index| format!("ligne {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text);
        assert_eq!(tail.lines().count(), MAX_LOG_LINES);
        assert!(tail.starts_with("ligne 2000"));
        assert!(tail.ends_with("ligne 4999"));
    }

    #[test]
    fn borne_l_extrait_en_octets() {
        let filler = "x".repeat(300);
        let text = (0..MAX_LOG_LINES)
            .map(|index| format!("ligne {index} {filler}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text);
        assert!(tail.len() < MAX_LOG_BYTES);
        assert!(tail.ends_with(&format!("ligne {} {filler}", MAX_LOG_LINES - 1)));
    }

    #[test]
    fn borne_l_extrait_apres_redaction() {
        let mut text = "a".repeat(MAX_LOG_BYTES - 7);
        text.push_str("\npasswd");
        assert_eq!(text.len(), MAX_LOG_BYTES);
        let tail = log_tail(&text);
        assert!(tail.len() <= MAX_LOG_BYTES);
        assert!(tail.contains("ligne masquee"));
    }

    #[test]
    fn nom_d_archive_stable() {
        assert_eq!(
            bundle_name("20260101-000000"),
            "checkmate-support-20260101-000000.zip"
        );
    }
}
