//! Echantillonnage de l'encre pendant le rejeu.
//!
//! Mesurer l'encre seulement a la fin ne dit pas ce qui s'est passe en cours
//! de trace. Un echantillon regulierment pris permet de distinguer un canvas
//! efface (l'encre monte puis redescend), un canvas qui a cesse d'accepter les
//! evenements (l'encre plafonne tot) et un point de depart qui a bouge (l'encre
//! saute d'un coup).
//!
//! Le rejeu garde son rythme : l'echantillonnage ne depose aucun evenement et
//! reste sous dix pour cent du temps de trace. Le nombre d'echantillons est
//! borne pour que `diagnostic.json` garde une taille raisonnable.

use serde_json::{Map, Value, json};

/// Nombre maximal d'echantillons conserves dans `diagnostic.json`.
pub const MAX_SAMPLES: usize = 20;
/// Ecart maximal entre deux echantillons, en points.
pub const SAMPLE_EVERY: usize = 10;

/// Nombre de points entre deux echantillons.
///
/// Dix points tant que la borne de vingt echantillons le permet. Au dela de
/// deux cents points, l'ecart grandit pour ne jamais depasser la borne.
#[must_use]
pub fn chunk_size(total: usize) -> usize {
    if total <= SAMPLE_EVERY * MAX_SAMPLES {
        SAMPLE_EVERY
    } else {
        total.div_ceil(MAX_SAMPLES)
    }
}

/// Vrai si un point de ce rang doit etre echantillonne.
///
/// Le point de depart n'est pas utile : un seul pixel n'apprend rien sur
/// l'evolution de l'encre. Le dernier point l'est toujours, pour relire l'encre
/// finale au terme du rejeu.
#[must_use]
pub fn is_sample_point(index: usize, total: usize) -> bool {
    index == total || (index != 0 && index.is_multiple_of(chunk_size(total)))
}

/// Filtre un echantillon brut : seuls des nombres bornes sont conserves.
///
/// Le JSON vient du script injecte dans la page, jamais d'un site. Le filtre
/// écarte quand meme toute cle inconnue pour qu'une evolution du script ne
/// laisse pas fuiter une valeur du site dans le diagnostic.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn sanitize(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let point = object.get("point")?.as_u64()?;
    let total = object.get("total")?.as_u64()?;
    let progress = if total == 0 {
        0.0
    } else {
        (point as f64 / total as f64).clamp(0.0, 1.0)
    };
    let mut clean = Map::new();
    clean.insert("point".to_owned(), json!(point));
    clean.insert("total".to_owned(), json!(total));
    clean.insert(
        "progress".to_owned(),
        json!((progress * 1000.0).round() / 1000.0),
    );
    clean.insert(
        "siteLength".to_owned(),
        json!(
            object
                .get("siteLength")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        ),
    );
    let Some(count) = object.get("count").and_then(Value::as_u64) else {
        return Some(Value::Object(clean));
    };
    clean.insert("count".to_owned(), json!(count));
    for key in ["minX", "minY", "maxX", "maxY", "width", "height"] {
        if let Some(number) = object.get(key).and_then(Value::as_i64) {
            clean.insert(key.to_owned(), json!(number));
        }
    }
    Some(Value::Object(clean))
}

/// Filtre puis borne une liste d'echantillons.
#[must_use]
pub fn sanitize_all(values: &[Value]) -> Vec<Value> {
    values
        .iter()
        .filter_map(sanitize)
        .take(MAX_SAMPLES)
        .collect()
}

/// Filtre les statistiques d'echantillonnage du rejeu.
///
/// Quatre entiers suffisent : nombre de points rejoues, d'echantillons pris,
/// duree du trace et temps passe a echantillonner. Le rapport des deux durees
/// prouve que l'echantillonnage reste sous la marge de dix pour cent.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn sanitize_stats(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut clean = Map::new();
    for (key, float) in [
        ("points", false),
        ("samples", false),
        ("drawMs", true),
        ("samplingMs", true),
    ] {
        let number = if float {
            object
                .get(key)
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .round() as u64
        } else {
            object.get(key).and_then(Value::as_u64).unwrap_or(0)
        };
        clean.insert(key.to_owned(), json!(number));
    }
    Some(Value::Object(clean))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echantillonne_au_moins_tous_les_dix_points() {
        let total = 110;
        let step = chunk_size(total);
        let points: Vec<usize> = (1..=total)
            .filter(|index| is_sample_point(*index, total))
            .collect();
        assert_eq!(step, 10);
        assert_eq!(points.len(), 11);
        for pair in points.windows(2) {
            assert!(
                pair[1] - pair[0] <= SAMPLE_EVERY,
                "ecart trop grand : {pair:?}"
            );
        }
        assert_eq!(*points.last().expect("fin"), total);
    }

    #[test]
    fn borne_le_nombre_d_echantillons() {
        for total in [1, 60, 110, 200, 300, 1000] {
            let count = (1..=total)
                .filter(|index| is_sample_point(*index, total))
                .count();
            assert!(
                count <= MAX_SAMPLES,
                "{total} points : {count} echantillons"
            );
        }
        assert!(chunk_size(300) > SAMPLE_EVERY);
    }

    #[test]
    fn filtre_les_cles_inconnues() {
        let raw = json!({
            "point": 20, "total": 60, "progress": 0.33, "count": 42,
            "minX": 1, "minY": 2, "maxX": 30, "maxY": 40,
            "width": 320, "height": 150, "siteLength": 7,
            "inputValue": "secret"
        });
        let clean = sanitize(&raw).expect("echantillon");
        assert_eq!(clean["point"], 20);
        assert_eq!(clean["siteLength"], 7);
        assert!(clean.get("inputValue").is_none());
        assert!((clean["progress"].as_f64().expect("progress") - 0.333).abs() < 0.001);
    }

    #[test]
    fn borne_une_liste_brute() {
        let values: Vec<Value> = (0..40)
            .map(|point| json!({"point": point, "total": 40}))
            .collect();
        assert_eq!(sanitize_all(&values).len(), MAX_SAMPLES);
    }
}
