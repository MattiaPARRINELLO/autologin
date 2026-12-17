//! Apercu PNG de la signature enregistree pour le paquet de support.
//!
//! L'image est produite avec le meme ajustement que le rejeu : `signature::fit`
//! et le `padding_ratio` de la configuration. La toile de reference a une taille
//! fixe, donc l'apercu ne depend ni du canvas du site ni de la fenetre. Seuls
//! des pixels sont ecrits : aucun point brut ni valeur du fichier de signature
//! n'entre dans l'archive.

use std::path::Path;

use checkmate_core::setup::SignaturePoint;
use checkmate_core::signature;

/// Nom de l'apercu dans l'archive de support.
pub const ARCHIVE_NAME: &str = "signature-preview.png";
/// Largeur de la toile de reference.
pub const PREVIEW_WIDTH: u32 = 640;
/// Hauteur de la toile de reference.
pub const PREVIEW_HEIGHT: u32 = 300;

const BACKGROUND: u8 = 0xFF;
const INK: u8 = 0x00;
const INK_WIDTH: i64 = 2;

/// Rend l'apercu d'un fichier de signature, ou `None` s'il est illisible.
#[must_use]
pub fn render(signature_file: &Path, padding_ratio: f64) -> Option<Vec<u8>> {
    let points = signature::load(signature_file).ok()?;
    render_points(&points, padding_ratio)
}

/// Rend l'apercu de points deja charges.
#[must_use]
pub fn render_points(points: &[SignaturePoint], padding_ratio: f64) -> Option<Vec<u8>> {
    let fitted = signature::fit_strokes(
        points,
        f64::from(PREVIEW_WIDTH),
        f64::from(PREVIEW_HEIGHT),
        padding_ratio,
    );
    if fitted.iter().map(Vec::len).sum::<usize>() < 2 {
        return None;
    }
    let mut pixels = vec![BACKGROUND; (PREVIEW_WIDTH * PREVIEW_HEIGHT * 3) as usize];
    for stroke in &fitted {
        for pair in stroke.windows(2) {
            draw_line(
                &mut pixels,
                (rounded_coordinate(pair[0].0), rounded_coordinate(pair[0].1)),
                (rounded_coordinate(pair[1].0), rounded_coordinate(pair[1].1)),
            );
        }
    }
    encode(&pixels)
}

/// Arrondit une coordonnee deja bornee a la toile.
#[allow(clippy::cast_possible_truncation)]
fn rounded_coordinate(value: f64) -> i64 {
    value.round() as i64
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn set_pixel(pixels: &mut [u8], x: i64, y: i64) {
    if x < 0 || y < 0 || x >= i64::from(PREVIEW_WIDTH) || y >= i64::from(PREVIEW_HEIGHT) {
        return;
    }
    let index = ((y as u32 * PREVIEW_WIDTH + x as u32) * 3) as usize;
    pixels[index] = INK;
    pixels[index + 1] = INK;
    pixels[index + 2] = INK;
}

fn draw_disc(pixels: &mut [u8], x: i64, y: i64) {
    for offset_y in -INK_WIDTH..=INK_WIDTH {
        for offset_x in -INK_WIDTH..=INK_WIDTH {
            if offset_x * offset_x + offset_y * offset_y <= INK_WIDTH * INK_WIDTH {
                set_pixel(pixels, x + offset_x, y + offset_y);
            }
        }
    }
}

/// Trace un segment par l'algorithme de Bresenham.
fn draw_line(pixels: &mut [u8], from: (i64, i64), to: (i64, i64)) {
    let (mut x, mut y) = from;
    let (target_x, target_y) = to;
    let delta_x = (target_x - x).abs();
    let step_x = if x < target_x { 1 } else { -1 };
    let delta_y = -(target_y - y).abs();
    let step_y = if y < target_y { 1 } else { -1 };
    let mut error = delta_x + delta_y;
    loop {
        draw_disc(pixels, x, y);
        if x == target_x && y == target_y {
            break;
        }
        let doubled = 2 * error;
        if doubled >= delta_y {
            error += delta_y;
            x += step_x;
        }
        if doubled <= delta_x {
            error += delta_x;
            y += step_y;
        }
    }
}

fn encode(pixels: &[u8]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut output, PREVIEW_WIDTH, PREVIEW_HEIGHT);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(pixels).ok()?;
        writer.finish().ok()?;
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REFERENCE: &str = r#"[
        {"x": 10, "y": 90, "type": "start"},
        {"x": 60, "y": 20, "type": "move"},
        {"x": 110, "y": 95, "type": "move"},
        {"x": 160, "y": 25, "type": "end"}
    ]"#;

    fn reference_points() -> Vec<SignaturePoint> {
        signature::parse(&serde_json::from_str(REFERENCE).expect("json")).expect("points")
    }

    #[test]
    fn rend_une_signature_de_reference() {
        let points = reference_points();
        let bytes = render_points(&points, 0.9).expect("apercu");
        let decoder = png::Decoder::new(bytes.as_slice());
        let mut reader = decoder.read_info().expect("png");
        let mut buffer = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buffer).expect("image");
        assert_eq!(info.width, PREVIEW_WIDTH);
        assert_eq!(info.height, PREVIEW_HEIGHT);
        let ink = buffer
            .chunks(3)
            .filter(|pixel| pixel.iter().all(|value| *value == INK))
            .count();
        assert!(ink > 100, "le trace doit laisser de l'encre");
        assert!(ink < usize::try_from(PREVIEW_WIDTH * PREVIEW_HEIGHT / 4).expect("surface"));
        let fitted = signature::fit(
            &points,
            f64::from(PREVIEW_WIDTH),
            f64::from(PREVIEW_HEIGHT),
            0.9,
        );
        let expected_min_x = fitted.iter().map(|(x, _)| *x).fold(f64::MAX, f64::min);
        let expected_max_x = fitted.iter().map(|(x, _)| *x).fold(f64::MIN, f64::max);
        let mut min_x = u32::MAX;
        let mut max_x = 0_u32;
        for (index, pixel) in buffer.chunks(3).enumerate() {
            if pixel.iter().all(|value| *value == INK) {
                let width = usize::try_from(PREVIEW_WIDTH).expect("largeur");
                let x = u32::try_from(index % width).expect("colonne");
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
        let tolerance = 3.0;
        assert!((f64::from(min_x) - expected_min_x).abs() <= tolerance);
        assert!((f64::from(max_x) - expected_max_x).abs() <= tolerance);
    }

    #[test]
    fn ne_relie_pas_deux_traits() {
        let points = signature::parse(&json!([
            {"x": 0, "y": 0, "type": "start"},
            {"x": 10, "y": 0, "type": "end"},
            {"x": 90, "y": 100, "type": "start"},
            {"x": 100, "y": 100, "type": "end"}
        ]))
        .expect("points");
        let bytes = render_points(&points, 0.9).expect("apercu");
        let decoder = png::Decoder::new(bytes.as_slice());
        let mut reader = decoder.read_info().expect("png");
        let mut buffer = vec![0; reader.output_buffer_size()];
        reader.next_frame(&mut buffer).expect("image");
        let middle = (PREVIEW_HEIGHT / 2 * PREVIEW_WIDTH + PREVIEW_WIDTH / 2) as usize * 3;
        assert_eq!(&buffer[middle..middle + 3], &[BACKGROUND; 3]);
    }

    #[test]
    fn ajuste_comme_le_rejeu() {
        let points = reference_points();
        let fitted = signature::fit(
            &points,
            f64::from(PREVIEW_WIDTH),
            f64::from(PREVIEW_HEIGHT),
            0.9,
        );
        assert!(fitted.iter().all(|(x, y)| {
            (0.0..=f64::from(PREVIEW_WIDTH)).contains(x)
                && (0.0..=f64::from(PREVIEW_HEIGHT)).contains(y)
        }));
        assert!(fitted.iter().any(|(x, _)| *x > 0.0));
    }

    #[test]
    fn absent_si_la_signature_est_illisible() {
        let directory =
            std::env::temp_dir().join(format!("checkmate-preview-vide-{}", std::process::id()));
        let path = directory.join("signature.json");
        assert!(render(&path, 0.9).is_none());
        std::fs::create_dir_all(&directory).expect("dossier");
        std::fs::write(&path, b"pas du json").expect("ecriture");
        assert!(render(&path, 0.9).is_none());
        std::fs::write(&path, json!([]).to_string()).expect("ecriture");
        assert!(render(&path, 0.9).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }
}
