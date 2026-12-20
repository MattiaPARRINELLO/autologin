//! Etat temporaire de vacances : la surveillance reprend a une date choisie.
//!
//! Les regles sont pures : l'instant courant est fourni par l'appelant. La date
//! est stockee en heure locale murale (`meta.vacation_until`), comme les
//! creneaux du planning.

use time::macros::format_description;
use time::{Duration, PrimitiveDateTime, Time};

/// Cle de metadonnee dans `state.json`.
pub const META_KEY: &str = "vacation_until";
/// Duree maximale acceptee pour une pause de vacances.
pub const MAX_DAYS: u32 = 365;

/// Instant de reprise stocke dans l'etat, `None` si absent ou illisible.
#[must_use]
pub fn parse_until(value: &str) -> Option<PrimitiveDateTime> {
    let pattern = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
    PrimitiveDateTime::parse(value.trim(), &pattern).ok()
}

/// Format canonique de `meta.vacation_until`.
#[must_use]
pub fn format_until(moment: PrimitiveDateTime) -> String {
    let pattern = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
    moment.format(&pattern).unwrap_or_default()
}

/// Date de reprise si les vacances sont encore actives a cet instant.
///
/// Une valeur absente, illisible ou deja passee vaut une surveillance normale.
#[must_use]
pub fn active_until(value: Option<&str>, now: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
    value.and_then(parse_until).filter(|until| *until > now)
}

/// Fin de vacances pour une duree en jours : minuit du jour de reprise.
///
/// Clair comme un redemarrage a 00:00 : une pause de 14 jours prise lundi
/// reprend le lundi d'apres, jamais au milieu d'un creneau.
#[must_use]
pub fn until_after_days(now: PrimitiveDateTime, days: u32) -> PrimitiveDateTime {
    let date = now.date() + Duration::days(i64::from(days));
    PrimitiveDateTime::new(date, Time::MIDNIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn detecte_une_fin_active_et_ignore_les_valeurs_perimees() {
        let now = datetime!(2026-12-21 10:00:00);
        let future = format_until(datetime!(2026-12-28 00:00:00));
        assert_eq!(
            active_until(Some(&future), now),
            Some(datetime!(2026-12-28 00:00:00))
        );
        assert_eq!(active_until(Some("2026-12-20T00:00:00"), now), None);
        assert_eq!(active_until(Some("illisible"), now), None);
        assert_eq!(active_until(None, now), None);
    }

    #[test]
    fn calcule_la_reprise_a_minuit() {
        let now = datetime!(2026-12-21 15:30:00);
        assert_eq!(until_after_days(now, 14), datetime!(2027-01-04 00:00:00));
    }
}
