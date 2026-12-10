//! Vie du canvas pendant le trace : effacement, remplacement, redimensionnement.
//!
//! Le site CESAR peut vider son canvas, le remplacer ou changer ses dimensions
//! entre deux points du trace : la signature envoyee est alors correcte mais
//! l'encre mesuree ne l'est plus. Ce module instrumente la page avant le trace
//! et releve, sans modifier le comportement de la signature :
//!
//! - le nombre d'appels `clearRect`, `fillRect` et `drawImage` du contexte 2D ;
//! - les mutations du parent du canvas, dont son remplacement ou son retrait ;
//! - `canvas.width`, `canvas.height` et son rectangle au debut, pendant et a la
//!   fin du trace.
//!
//! Le releve est ensuite fusionne dans `diagnostic.json` par `sign.rs`. Aucune
//! valeur du formulaire n'est lue : seules la geometrie et les compteurs le sont.

use std::time::Duration;

use chromiumoxide::element::Element;
use chromiumoxide::page::Page;
use serde_json::{Value, json};

/// Intervalle du releve automatique, en millisecondes.
pub const SAMPLE_INTERVAL_MS: u64 = 250;

const INSTALL_JS: &str = r"function() {
  const canvas = this;
  if (window.__checkmateCanvasLife) return true;
  const selector = __CANVAS_SELECTOR__;
  const box = () => {
    if (!canvas.isConnected) return null;
    const rect = canvas.getBoundingClientRect();
    return {
      x: Math.round(rect.left),
      y: Math.round(rect.top),
      width: Math.round(rect.width),
      height: Math.round(rect.height)
    };
  };
  const life = {
    startedAt: Date.now(),
    endedAt: null,
    width: canvas.width,
    height: canvas.height,
    counts: { clearRect: 0, fillRect: 0, drawImage: 0 },
    fullClears: 0,
    calls: [],
    samples: [],
    mutations: [],
    replacements: 0,
    replacementSeen: false,
    removed: false,
    replaced: false,
    ended: false
  };
  window.__checkmateCanvasLife = life;
  window.__checkmateCanvasRef = canvas;
  life.sample = (reason) => {
    if (life.samples.length >= 60) life.samples.shift();
    life.samples.push({
      at: Date.now(),
      reason,
      width: canvas.width,
      height: canvas.height,
      box: box(),
      clearRect: life.counts.clearRect,
      fillRect: life.counts.fillRect,
      drawImage: life.counts.drawImage,
      live: document.querySelector(selector) === canvas
    });
  };
  life.noteReplacement = () => {
    life.replaced = true;
    if (!life.replacementSeen) {
      life.replacementSeen = true;
      life.replacements += 1;
    }
  };
  window.__checkmateCanvasSnapshot = () => JSON.stringify({
    startedAt: life.startedAt,
    endedAt: life.endedAt,
    width: life.width,
    height: life.height,
    currentWidth: canvas.isConnected ? canvas.width : null,
    currentHeight: canvas.isConnected ? canvas.height : null,
    counts: life.counts,
    fullClears: life.fullClears,
    calls: life.calls,
    samples: life.samples,
    mutations: life.mutations,
    replacements: life.replacements,
    replaced: life.replaced,
    removed: life.removed,
    ended: life.ended
  });
  life.sample('debut');
  const proto = CanvasRenderingContext2D.prototype;
  const wrap = (name) => {
    const original = proto[name];
    if (typeof original !== 'function' || original.__checkmateWrapped) return;
    const wrapped = function() {
      const state = window.__checkmateCanvasLife;
      const target = window.__checkmateCanvasRef;
      if (state && target && this.canvas === target) {
        state.counts[name] += 1;
        const args = Array.prototype.slice.call(arguments, 0, 4).map((value) =>
          typeof value === 'number' && Number.isFinite(value) ? Math.round(value) : null
        );
        if (state.calls.length < 80) {
          state.calls.push({ at: Date.now(), name, args });
        }
        if (name === 'clearRect') {
          const x = Number(arguments[0]);
          const y = Number(arguments[1]);
          const w = Number(arguments[2]);
          const h = Number(arguments[3]);
          if (x <= 0 && y <= 0 && w >= canvas.width && h >= canvas.height) {
            state.fullClears += 1;
          }
        }
      }
      return original.apply(this, arguments);
    };
    wrapped.__checkmateWrapped = true;
    proto[name] = wrapped;
  };
  wrap('clearRect');
  wrap('fillRect');
  wrap('drawImage');
  const parent = canvas.parentNode;
  if (parent) {
    const observer = new MutationObserver((records) => {
      for (const record of records) {
        const removed = Array.prototype.slice.call(record.removedNodes || []);
        // Seul l'historique est borne : le retrait et le remplacement doivent
        // rester detectes meme apres 40 mutations enregistrees.
        if (life.mutations.length < 40) {
          life.mutations.push({
            at: Date.now(),
            type: record.type,
            target: record.target === canvas ? 'canvas' : 'parent',
            added: record.addedNodes ? record.addedNodes.length : 0,
            removed: removed.length,
            canvasRemoved: removed.indexOf(canvas) >= 0,
            attribute: record.attributeName || null
          });
        }
        if (removed.indexOf(canvas) >= 0) {
          life.removed = true;
          life.noteReplacement();
        }
      }
    });
    observer.observe(parent, {
      childList: true,
      attributes: true,
      attributeFilter: ['width', 'height', 'style', 'class']
    });
    observer.observe(canvas, {
      attributes: true,
      attributeFilter: ['width', 'height', 'style', 'class']
    });
  }
  life.timer = window.setInterval(() => {
    life.sample('periodique');
    const live = document.querySelector(selector);
    if (live && live !== canvas) life.noteReplacement();
  }, __SAMPLE_INTERVAL_MS__);
  return true;
}";

const SAMPLE_JS: &str = "function(reason) {
  const life = window.__checkmateCanvasLife;
  if (life && life.sample) life.sample(reason);
  return true;
}";

const FINISH_JS: &str = "function() {
  const life = window.__checkmateCanvasLife;
  if (!life) return JSON.stringify(null);
  life.sample('fin');
  life.ended = true;
  life.endedAt = Date.now();
  if (life.timer) window.clearInterval(life.timer);
  life.timer = null;
  return window.__checkmateCanvasSnapshot();
}";

const SNAPSHOT_JS: &str = "function() {
  if (!window.__checkmateCanvasSnapshot) return JSON.stringify(null);
  return window.__checkmateCanvasSnapshot();
}";

/// Installe les compteurs, le `MutationObserver` et le releve periodique.
///
/// Echec silencieux : un diagnostic ne doit jamais faire echouer une signature.
pub async fn begin(canvas: &Element, selector: &str) {
    let function = INSTALL_JS
        .replace("__CANVAS_SELECTOR__", &json!(selector).to_string())
        .replace("__SAMPLE_INTERVAL_MS__", &SAMPLE_INTERVAL_MS.to_string());
    let _ = canvas.call_js_fn(&function, true).await;
}

/// Releve la geometrie et les compteurs avec un motif lisible.
pub async fn sample(page: &Page, reason: &str) {
    let _ = crate::session::evaluate(page, SAMPLE_JS, vec![json!(reason)]).await;
}

/// Arrete le releve et rend l'etat complet du canvas.
pub async fn finish(page: &Page) -> Value {
    let result = crate::session::evaluate(page, FINISH_JS, Vec::new()).await;
    result
        .ok()
        .and_then(|value| parse(&value))
        .unwrap_or(Value::Null)
}

/// Relit l'etat sans arreter le releve, pour un diagnostic intermediaire.
pub async fn snapshot(page: &Page) -> Value {
    let result = crate::session::evaluate(page, SNAPSHOT_JS, Vec::new()).await;
    result
        .ok()
        .and_then(|value| parse(&value))
        .unwrap_or(Value::Null)
}

fn parse(value: &Value) -> Option<Value> {
    serde_json::from_str(value.as_str()?).ok()
}

/// Delai du releve automatique, en duree.
#[must_use]
pub const fn interval() -> Duration {
    Duration::from_millis(SAMPLE_INTERVAL_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install() -> String {
        INSTALL_JS
            .replace("__CANVAS_SELECTOR__", "\"#signature-pad\"")
            .replace("__SAMPLE_INTERVAL_MS__", &SAMPLE_INTERVAL_MS.to_string())
    }

    #[test]
    fn compte_les_trois_appels_du_contexte() {
        let script = install();
        for name in ["clearRect", "fillRect", "drawImage"] {
            assert!(script.contains(&format!("wrap('{name}')")));
        }
    }

    #[test]
    fn observe_le_parent_et_le_canvas() {
        let script = install();
        assert!(script.contains("new MutationObserver"));
        assert!(script.contains("observer.observe(parent"));
        assert!(script.contains("observer.observe(canvas"));
        assert!(script.contains("childList: true"));
    }

    #[test]
    fn injecte_le_selecteur_sans_le_reprendre_du_document() {
        let script = install();
        assert!(script.contains("\"#signature-pad\""));
        assert!(!script.contains("__CANVAS_SELECTOR__"));
        assert!(!script.contains("__SAMPLE_INTERVAL_MS__"));
    }

    #[test]
    fn ne_lit_aucune_valeur_de_formulaire() {
        let script = install().to_lowercase();
        assert!(!script.contains("queryselector('input"));
        assert!(!script.contains(".value"));
        assert!(!script.contains("cookie"));
        assert!(!script.contains("password"));
    }

    #[test]
    fn expose_un_intervalle_borne() {
        assert_eq!(interval(), Duration::from_millis(SAMPLE_INTERVAL_MS));
    }
}
