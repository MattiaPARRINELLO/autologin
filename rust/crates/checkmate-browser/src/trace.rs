//! Trace du canvas : evenements pointeur puis verification de l'encre.
//!
//! Port de `EVENT_DRAW_JS`, `INK_SNAPSHOT_JS`, `INK_DIFF_JS` et
//! `CANVAS_HITTABLE_JS`. Le trace est d'abord envoye en une passe DOM
//! instantanee (pointer + souris), puis mesure. Si la librairie du site ignore
//! ces evenements, un vrai curseur CDP rejoue les points.

use std::time::{Duration, Instant};

use chromiumoxide::cdp::browser_protocol::input::{
    DispatchMouseEventParams, DispatchMouseEventType, MouseButton,
};
use chromiumoxide::element::Element;
use chromiumoxide::page::Page;
use serde_json::{Value, json};

use crate::error::BrowserError;

/// Seuil d'encre sous lequel le trace est un point ou une ligne.
pub const MIN_INK_RATIO: f64 = 0.05;

const SNAPSHOT_JS: &str = "function() {
  const canvas = this;
  const context = canvas.getContext('2d');
  if (!context) return false;
  const width = canvas.width;
  const height = canvas.height;
  if (!width || !height) return false;
  try {
    const data = context.getImageData(0, 0, width, height).data;
    window.__checkmateInk = {
      data: new Uint8ClampedArray(data),
      width,
      height
    };
    return true;
  } catch (error) {
    return false;
  }
}";

const DIFF_JS: &str = "function() {
  const canvas = this;
  const snapshot = window.__checkmateInk;
  const context = canvas.getContext('2d');
  if (!snapshot || !context) return null;
  if (canvas.width !== snapshot.width || canvas.height !== snapshot.height) {
    return null;
  }
  let data;
  try {
    data = context.getImageData(0, 0, snapshot.width, snapshot.height).data;
  } catch (error) {
    return null;
  }
  let minX = snapshot.width;
  let minY = snapshot.height;
  let maxX = -1;
  let maxY = -1;
  let count = 0;
  const step = 2;
  for (let y = 0; y < snapshot.height; y += step) {
    for (let x = 0; x < snapshot.width; x += step) {
      const index = (y * snapshot.width + x) * 4;
      if (
        data[index] !== snapshot.data[index] ||
        data[index + 1] !== snapshot.data[index + 1] ||
        data[index + 2] !== snapshot.data[index + 2] ||
        data[index + 3] !== snapshot.data[index + 3]
      ) {
        count += 1;
        if (x < minX) minX = x;
        if (x > maxX) maxX = x;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
      }
    }
  }
  return JSON.stringify({
    count, minX, minY, maxX, maxY,
    width: snapshot.width, height: snapshot.height
  });
}";

const HITTABLE_JS: &str = "function() {
  const canvas = this;
  const rect = canvas.getBoundingClientRect();
  const hit = document.elementFromPoint(
    rect.left + rect.width / 2,
    rect.top + rect.height / 2
  );
  return hit !== null && (hit === canvas || canvas.contains(hit));
}";

const DRAW_JS: &str = "async function() {
  const canvas = this;
  const strokes = __COORDINATES__;
  const step = __SAMPLE_STEP__;
  const moves = strokes.reduce((sum, stroke) => sum + Math.max(stroke.length - 1, 0), 0);
  const hasPoints = strokes.some((stroke) => stroke.length > 0);
  const total = hasPoints ? moves + 1 : 0;
  const samples = [];
  window.__checkmateSamples = samples;
  const started = performance.now();
  let samplingMs = 0;
  const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const rect = canvas.getBoundingClientRect();
  const withOffsets = (event, x, y) => {
    // Marqueur lu par `input_events` : un evenement DOM rejoue n'est pas
    // `isTrusted`, ce marqueur leve toute ambiguite sur sa provenance.
    try { event.__checkmateReplay = true; } catch (error) {}
    const values = {
      offsetX: x,
      offsetY: y,
      layerX: x,
      layerY: y,
      pageX: window.scrollX + rect.left + x,
      pageY: window.scrollY + rect.top + y,
      x: rect.left + x,
      y: rect.top + y
    };
    for (const [key, value] of Object.entries(values)) {
      try {
        Object.defineProperty(event, key, { configurable: true, get: () => value });
      } catch (error) {}
    }
    return event;
  };
  const fire = (kind, x, y, buttons) => {
    const clientX = rect.left + x;
    const clientY = rect.top + y;
    const options = {
      bubbles: true,
      cancelable: true,
      composed: true,
      clientX,
      clientY,
      screenX: window.screenX + clientX,
      screenY: window.screenY + clientY,
      button: 0,
      buttons
    };
    const names = { down: 'mousedown', move: 'mousemove', up: 'mouseup' };
    canvas.dispatchEvent(withOffsets(new MouseEvent(names[kind], options), x, y));
    try {
      canvas.dispatchEvent(withOffsets(new PointerEvent('pointer' + kind, {
        ...options,
        pointerId: 1,
        pointerType: 'mouse',
        isPrimary: true,
        pressure: buttons ? 0.5 : 0
      }), x, y));
    } catch (error) {}
  };
  const probe = (point) => {
    const snapshot = window.__checkmateInk;
    const context = canvas.getContext('2d');
    const input = document.querySelector(
      \"input[data-written-signature-target='input']\"
    );
    const base = {
      point,
      total,
      progress: total ? point / total : 0,
      siteLength: input ? String(input.value).length : 0
    };
    if (!snapshot || !context) return base;
    if (canvas.width !== snapshot.width || canvas.height !== snapshot.height) {
      return base;
    }
    let data;
    try {
      data = context.getImageData(0, 0, snapshot.width, snapshot.height).data;
    } catch (error) {
      return base;
    }
    let minX = snapshot.width;
    let minY = snapshot.height;
    let maxX = -1;
    let maxY = -1;
    let count = 0;
    const pixelStep = 2;
    for (let y = 0; y < snapshot.height; y += pixelStep) {
      for (let x = 0; x < snapshot.width; x += pixelStep) {
        const index = (y * snapshot.width + x) * 4;
        if (
          data[index] !== snapshot.data[index] ||
          data[index + 1] !== snapshot.data[index + 1] ||
          data[index + 2] !== snapshot.data[index + 2] ||
          data[index + 3] !== snapshot.data[index + 3]
        ) {
          count += 1;
          if (x < minX) minX = x;
          if (x > maxX) maxX = x;
          if (y < minY) minY = y;
          if (y > maxY) maxY = y;
        }
      }
    }
    return {
      ...base, count, minX, minY, maxX, maxY,
      width: snapshot.width, height: snapshot.height
    };
  };
  const takeSample = (point) => {
    const before = performance.now();
    samples.push(probe(point));
    samplingMs += performance.now() - before;
  };
  let processed = 0;
  for (const stroke of strokes) {
    if (!stroke.length) continue;
    const first = stroke[0];
    fire('down', first[0], first[1], 1);
    for (let index = 1; index < stroke.length; index += 1) {
      await delay(8);
      fire('move', stroke[index][0], stroke[index][1], 1);
      processed += 1;
      if (processed % step === 0) takeSample(processed);
    }
    await delay(8);
    const last = stroke[stroke.length - 1];
    fire('up', last[0], last[1], 0);
  }
  takeSample(total);
  window.__checkmateSampling = {
    points: total,
    samples: samples.length,
    drawMs: performance.now() - started,
    samplingMs
  };
  return true;
}";

const SAMPLES_JS: &str = "function() {
  return JSON.stringify(window.__checkmateSamples || []);
}";

const SAMPLING_JS: &str = "function() {
  return JSON.stringify(window.__checkmateSampling || null);
}";

const PROBE_JS: &str = "function() {
  const canvas = this;
  const point = __POINT__;
  const total = __TOTAL__;
  const snapshot = window.__checkmateInk;
  const context = canvas.getContext('2d');
  const input = document.querySelector(
    \"input[data-written-signature-target='input']\"
  );
  const base = {
    point,
    total,
    progress: total ? point / total : 0,
    siteLength: input ? String(input.value).length : 0
  };
  if (!snapshot || !context) return JSON.stringify(base);
  if (canvas.width !== snapshot.width || canvas.height !== snapshot.height) {
    return JSON.stringify(base);
  }
  let data;
  try {
    data = context.getImageData(0, 0, snapshot.width, snapshot.height).data;
  } catch (error) {
    return JSON.stringify(base);
  }
  let minX = snapshot.width;
  let minY = snapshot.height;
  let maxX = -1;
  let maxY = -1;
  let count = 0;
  const step = 2;
  for (let y = 0; y < snapshot.height; y += step) {
    for (let x = 0; x < snapshot.width; x += step) {
      const index = (y * snapshot.width + x) * 4;
      if (
        data[index] !== snapshot.data[index] ||
        data[index + 1] !== snapshot.data[index + 1] ||
        data[index + 2] !== snapshot.data[index + 2] ||
        data[index + 3] !== snapshot.data[index + 3]
      ) {
        count += 1;
        if (x < minX) minX = x;
        if (x > maxX) maxX = x;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
      }
    }
  }
  return JSON.stringify({
    ...base, count, minX, minY, maxX, maxY,
    width: snapshot.width, height: snapshot.height
  });
}";

/// Mesure d'encre apres le trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ink {
    pub count: u64,
    pub min_x: i64,
    pub min_y: i64,
    pub max_x: i64,
    pub max_y: i64,
    pub width: u64,
    pub height: u64,
}

impl Ink {
    /// Vrai si l'encre ne ressemble pas a une signature.
    #[must_use]
    pub fn incomplete(&self) -> bool {
        if self.count < 3 {
            return true;
        }
        let x = ratio(self.min_x, self.max_x, self.width);
        let y = ratio(self.min_y, self.max_y, self.height);
        x.min(y) < MIN_INK_RATIO
    }

    /// Part du trace de reference reellement couverte, entre 0 et 1.
    ///
    /// Les deux emprises sont ramenees en fraction du canvas : le facteur
    /// d'echelle (densite de pixels) s'annule. On garde la plus petite des
    /// deux dimensions, donc un arc qui ne couvre que 20 % de la largeur vaut
    /// 0.2 meme s'il tient toute la hauteur.
    #[must_use]
    pub fn coverage(&self, reference: Extent) -> f64 {
        let x = coverage_axis(ratio(self.min_x, self.max_x, self.width), reference.width);
        let y = coverage_axis(ratio(self.min_y, self.max_y, self.height), reference.height);
        x.min(y)
    }
}

/// Emprise d'un trace en fraction d'un cadre, pour comparer deux mesures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extent {
    pub width: f64,
    pub height: f64,
}

/// Emprise d'une liste de points dans un cadre de `width` par `height`.
#[must_use]
pub fn extent(coordinates: &[(f64, f64)], width: f64, height: f64) -> Extent {
    let mut min_x = f64::MAX;
    let mut max_x = f64::MIN;
    let mut min_y = f64::MAX;
    let mut max_y = f64::MIN;
    for (x, y) in coordinates {
        min_x = min_x.min(*x);
        max_x = max_x.max(*x);
        min_y = min_y.min(*y);
        max_y = max_y.max(*y);
    }
    if coordinates.is_empty() || width <= 0.0 || height <= 0.0 {
        return Extent {
            width: 0.0,
            height: 0.0,
        };
    }
    Extent {
        width: ((max_x - min_x) / width).max(0.0),
        height: ((max_y - min_y) / height).max(0.0),
    }
}

/// Rapport borne d'une dimension mesuree a la dimension de reference.
fn coverage_axis(measured: f64, reference: f64) -> f64 {
    if reference <= 0.0 {
        return 1.0;
    }
    (measured / reference).clamp(0.0, 1.0)
}

#[allow(clippy::cast_precision_loss)]
fn ratio(low: i64, high: i64, size: u64) -> f64 {
    (high - low).max(0) as f64 / size.max(1) as f64
}

fn ink_value(value: &Value) -> Option<Ink> {
    Some(Ink {
        count: value.get("count")?.as_u64()?,
        min_x: value.get("minX")?.as_i64()?,
        min_y: value.get("minY")?.as_i64()?,
        max_x: value.get("maxX")?.as_i64()?,
        max_y: value.get("maxY")?.as_i64()?,
        width: value.get("width")?.as_u64()?,
        height: value.get("height")?.as_u64()?,
    })
}

async fn call(element: &Element, function: &str) -> Result<Value, BrowserError> {
    let result = element
        .call_js_fn(function, true)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    if let Some(details) = result.exception_details {
        return Err(BrowserError::new(format!(
            "trace JavaScript refuse : {}",
            details.text
        )));
    }
    Ok(result.result.value.unwrap_or(Value::Null))
}

/// Capture l'encre avant le trace.
pub async fn snapshot(element: &Element) -> Result<(), BrowserError> {
    let _ = call(element, SNAPSHOT_JS).await?;
    Ok(())
}

/// Compare l'encre courante a la capture.
pub async fn diff(element: &Element) -> Result<Option<Ink>, BrowserError> {
    let value = call(element, DIFF_JS).await?;
    let Some(text) = value.as_str() else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_str(text)
        .map_err(|error| BrowserError::new(format!("mesure d'encre illisible : {error}")))?;
    Ok(ink_value(&parsed))
}

/// Rejoue les points en evenements DOM pointeur puis souris.
///
/// L'encre est echantillonnee pendant le rejeu ; `samples` et `sampling`
/// relisent ensuite ce que le script a consigne.
pub async fn draw_dom(element: &Element, strokes: &[Vec<(f64, f64)>]) -> Result<(), BrowserError> {
    let list: Vec<Vec<[f64; 2]>> = strokes
        .iter()
        .map(|stroke| stroke.iter().map(|(x, y)| [*x, *y]).collect())
        .collect();
    let moves: usize = strokes
        .iter()
        .map(|stroke| stroke.len().saturating_sub(1))
        .sum();
    let total = if strokes.iter().any(|stroke| !stroke.is_empty()) {
        moves + 1
    } else {
        0
    };
    let function = DRAW_JS
        .replace("__COORDINATES__", &json!(list).to_string())
        .replace(
            "__SAMPLE_STEP__",
            &crate::sampling::chunk_size(total).to_string(),
        );
    let _ = call(element, &function).await?;
    Ok(())
}

/// Lit les echantillons d'encre pris pendant le dernier trace DOM.
pub async fn samples(element: &Element) -> Result<Vec<Value>, BrowserError> {
    let value = call(element, SAMPLES_JS).await?;
    let Some(text) = value.as_str() else {
        return Ok(Vec::new());
    };
    let parsed: Value = serde_json::from_str(text)
        .map_err(|error| BrowserError::new(format!("echantillons illisibles : {error}")))?;
    Ok(parsed.as_array().cloned().unwrap_or_default())
}

/// Lit les statistiques du dernier trace DOM, notamment le temps passe a
/// echantillonner.
pub async fn sampling(element: &Element) -> Result<Option<Value>, BrowserError> {
    let value = call(element, SAMPLING_JS).await?;
    let Some(text) = value.as_str() else {
        return Ok(None);
    };
    Ok(serde_json::from_str(text).ok())
}

/// Echantillonne l'encre courante pendant un rejeu a la souris.
pub async fn probe(
    element: &Element,
    point: usize,
    total: usize,
) -> Result<Option<Value>, BrowserError> {
    let function = PROBE_JS
        .replace("__POINT__", &point.to_string())
        .replace("__TOTAL__", &total.to_string());
    let value = call(element, &function).await?;
    let Some(text) = value.as_str() else {
        return Ok(None);
    };
    Ok(serde_json::from_str(text).ok())
}

/// Attend que le canvas cesse de bouger, comme `_stable_box`.
pub async fn stable_box(
    element: &Element,
    timeout: Duration,
) -> Result<Option<chromiumoxide::layout::BoundingBox>, BrowserError> {
    let deadline = Instant::now() + timeout;
    let mut previous = element.bounding_box().await.ok();
    let mut stable = 0;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let current = element.bounding_box().await.ok();
        let same = match (&previous, &current) {
            (Some(previous), Some(current)) => {
                (previous.x - current.x).abs() < 0.5
                    && (previous.y - current.y).abs() < 0.5
                    && (previous.width - current.width).abs() < 0.5
                    && (previous.height - current.height).abs() < 0.5
            }
            _ => false,
        };
        if same {
            stable += 1;
            if stable >= 3 {
                return Ok(current);
            }
        } else {
            stable = 0;
        }
        previous = current;
    }
    Ok(previous)
}

/// Vrai si aucun element ne recouvre le canvas.
pub async fn hittable(element: &Element) -> bool {
    call(element, HITTABLE_JS)
        .await
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// Attend que l'animation de la popup decouvre le canvas.
pub async fn wait_hittable(element: &Element, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if hittable(element).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Rejoue les points a la souris via le protocole CDP.
pub async fn draw_mouse(
    page: &Page,
    frame: &chromiumoxide::layout::BoundingBox,
    strokes: &[Vec<(f64, f64)>],
) -> Result<(), BrowserError> {
    for stroke in strokes {
        let Some(first) = stroke.first() else {
            continue;
        };
        dispatch(page, DispatchMouseEventType::MouseMoved, first, frame, 0).await?;
        dispatch(page, DispatchMouseEventType::MousePressed, first, frame, 1).await?;
        for (index, point) in stroke.iter().enumerate().skip(1) {
            let previous = stroke[index - 1];
            let middle = (
                f64::midpoint(previous.0, point.0),
                f64::midpoint(previous.1, point.1),
            );
            dispatch(page, DispatchMouseEventType::MouseMoved, &middle, frame, 1).await?;
            dispatch(page, DispatchMouseEventType::MouseMoved, point, frame, 1).await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        if let Some(last) = stroke.last() {
            dispatch(page, DispatchMouseEventType::MouseMoved, last, frame, 0).await?;
            dispatch(page, DispatchMouseEventType::MouseReleased, last, frame, 0).await?;
        }
    }
    Ok(())
}

/// Rejoue les points a la souris en echantillonnant l'encre en cours de route.
///
/// Renvoie les echantillons et les statistiques du rejeu. L'echantillonnage
/// n'ajoute aucun evenement : seuls des releves d'encre s'intercalent entre les
/// paquets de points, et leur duree est mesuree pour verifier la marge.
pub async fn draw_mouse_sampled(
    page: &Page,
    element: &Element,
    frame: &chromiumoxide::layout::BoundingBox,
    strokes: &[Vec<(f64, f64)>],
) -> Result<(Vec<Value>, Value), BrowserError> {
    let moves: usize = strokes
        .iter()
        .map(|stroke| stroke.len().saturating_sub(1))
        .sum();
    let has_points = strokes.iter().any(|stroke| !stroke.is_empty());
    let total = if has_points { moves + 1 } else { 0 };
    let started = Instant::now();
    let mut sampling = Duration::ZERO;
    let mut samples: Vec<Value> = Vec::new();
    if total == 0 {
        return Ok((
            samples,
            json!({"points": 0, "samples": 0, "drawMs": 0, "samplingMs": 0}),
        ));
    }
    let mut processed = 0;
    for stroke in strokes {
        let Some(first) = stroke.first() else {
            continue;
        };
        dispatch(page, DispatchMouseEventType::MouseMoved, first, frame, 0).await?;
        dispatch(page, DispatchMouseEventType::MousePressed, first, frame, 1).await?;
        for (index, point) in stroke.iter().enumerate().skip(1) {
            let previous = stroke[index - 1];
            let middle = (
                f64::midpoint(previous.0, point.0),
                f64::midpoint(previous.1, point.1),
            );
            dispatch(page, DispatchMouseEventType::MouseMoved, &middle, frame, 1).await?;
            dispatch(page, DispatchMouseEventType::MouseMoved, point, frame, 1).await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
            processed += 1;
            if crate::sampling::is_sample_point(processed, total) {
                let before = Instant::now();
                if let Some(sample) = probe(element, processed, total).await? {
                    samples.push(sample);
                }
                sampling += before.elapsed();
            }
        }
        if let Some(last) = stroke.last() {
            dispatch(page, DispatchMouseEventType::MouseMoved, last, frame, 0).await?;
            dispatch(page, DispatchMouseEventType::MouseReleased, last, frame, 0).await?;
        }
    }
    let before = Instant::now();
    if let Some(sample) = probe(element, total, total).await? {
        samples.push(sample);
    }
    sampling += before.elapsed();
    let stats = json!({
        "points": total,
        "samples": samples.len(),
        "drawMs": started.elapsed().as_millis(),
        "samplingMs": sampling.as_millis()
    });
    Ok((samples, stats))
}

async fn dispatch(
    page: &Page,
    kind: DispatchMouseEventType,
    point: &(f64, f64),
    frame: &chromiumoxide::layout::BoundingBox,
    buttons: i64,
) -> Result<(), BrowserError> {
    let params = DispatchMouseEventParams::builder()
        .r#type(kind)
        .x(frame.x + point.0)
        .y(frame.y + point.1)
        .button(MouseButton::Left)
        .buttons(buttons)
        .click_count(i64::from(buttons == 1))
        .build()
        .map_err(|error| BrowserError::new(format!("evenement souris invalide : {error}")))?;
    page.execute(params)
        .await
        .map_err(|error| BrowserError::new(error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ink(count: u64, min_x: i64, max_x: i64, min_y: i64, max_y: i64) -> Ink {
        Ink {
            count,
            min_x,
            min_y,
            max_x,
            max_y,
            width: 320,
            height: 150,
        }
    }

    #[test]
    fn refuse_un_point_ou_une_ligne() {
        assert!(ink(1, 0, 0, 0, 0).incomplete());
        assert!(ink(80, 10, 14, 10, 140).incomplete());
        assert!(!ink(80, 10, 300, 10, 140).incomplete());
    }

    #[test]
    fn mesure_la_couverture_du_trace_complet() {
        let reference = extent(&[(10.0, 10.0), (300.0, 140.0)], 320.0, 150.0);
        assert!((reference.width - 0.90625).abs() < 1e-9);
        assert!((reference.height - 0.866_666_7).abs() < 1e-6);
        let full = ink(900, 10, 300, 10, 140);
        assert!((full.coverage(reference) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn refuse_un_arc_partiel_malgre_sa_hauteur() {
        let reference = extent(&[(10.0, 10.0), (300.0, 140.0)], 320.0, 150.0);
        // Arc de 20 % en largeur et 50 % en hauteur sur le canvas.
        let arc = ink(400, 10, 74, 10, 85);
        let coverage = arc.coverage(reference);
        assert!(coverage < 0.3, "couverture inattendue : {coverage}");
        assert!(!arc.incomplete(), "l'arc passe encore le garde-fou de base");
    }

    #[test]
    fn un_point_reste_incomplet() {
        let reference = extent(&[(10.0, 10.0), (300.0, 140.0)], 320.0, 150.0);
        let point = ink(1, 40, 40, 60, 60);
        assert!(point.incomplete());
        assert_eq!(point.coverage(reference), 0.0);
    }

    #[test]
    fn lit_une_mesure_json() {
        let value = json!({
            "count": 42, "minX": 1, "minY": 2, "maxX": 30, "maxY": 40,
            "width": 320, "height": 150
        });
        let ink = ink_value(&value).expect("encre");
        assert_eq!(ink.count, 42);
        assert!(!ink.incomplete());
    }
}
