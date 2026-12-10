//! Provenance et horodatage des evenements d'entree du canvas.
//!
//! Le rejeu envoie deux familles d'evenements : les evenements DOM construits
//! par `trace::draw_dom` et les evenements CDP de `trace::draw_mouse`. Les
//! premiers portent le marqueur interne `__checkmateReplay`, les seconds sont
//! `isTrusted` : chaque entree enregistree indique donc sans ambiguite si elle
//! vient du rejeu ou d'un pointeur physique (ou d'une source inconnue).
//!
//! Le journal est borne : au plus [`MAX_EVENTS`] evenements detailles, puis un
//! resume par type et les [`MAX_GAPS`] plus grands ecarts entre deux entrees.
//! Le tout est ecrit sous `inputEvents` dans `diagnostic.json`.

use chromiumoxide::element::Element;
use serde_json::{Value, json};

/// Nombre maximal d'evenements detailles conserves dans le diagnostic.
pub const MAX_EVENTS: usize = 2_000;
/// Nombre d'ecarts temporels conserves dans le resume.
pub const MAX_GAPS: usize = 20;

/// Installe l'enregistreur d'entrees, separe de celui de `diagnostics.rs`.
pub const INSTALL_JS: &str = "function() {
  const canvas = this;
  const state = {
    startedAt: performance.now(),
    total: 0,
    dropped: 0,
    events: []
  };
  window.__checkmateInput = state;
  const kinds = [
    'pointerdown', 'pointermove', 'pointerup', 'pointercancel',
    'mousedown', 'mousemove', 'mouseup'
  ];
  const describe = (kind, event) => {
    let coalesced = null;
    try {
      if (typeof event.getCoalescedEvents === 'function') {
        coalesced = event.getCoalescedEvents().length;
      }
    } catch (error) {}
    let firesTouchEvents = null;
    try {
      if (
        event.sourceCapabilities &&
        typeof event.sourceCapabilities.firesTouchEvents === 'boolean'
      ) {
        firesTouchEvents = event.sourceCapabilities.firesTouchEvents;
      }
    } catch (error) {}
    const trusted = event.isTrusted === true;
    const replay = event.__checkmateReplay === true;
    return {
      kind,
      at: Math.round((performance.now() - state.startedAt) * 10) / 10,
      x: Math.round(event.clientX),
      y: Math.round(event.clientY),
      buttons: event.buttons,
      trusted,
      pointerType: typeof event.pointerType === 'string' ? event.pointerType : null,
      pointerId: typeof event.pointerId === 'number' ? event.pointerId : null,
      isPrimary: typeof event.isPrimary === 'boolean' ? event.isPrimary : null,
      firesTouchEvents,
      coalesced,
      compat: (
        typeof window.PointerEvent === 'function' &&
        event instanceof window.PointerEvent
      ) ? 'pointer' : 'mouse',
      source: replay ? 'replay' : (trusted ? 'physical' : 'unknown')
    };
  };
  for (const kind of kinds) {
    canvas.addEventListener(kind, (event) => {
      state.total += 1;
      state.events.push(describe(kind, event));
      if (state.events.length > __MAX_EVENTS__) {
        state.events.shift();
        state.dropped += 1;
      }
    }, true);
  }
  return true;
}";

const COLLECT_JS: &str = "function() {
  return JSON.stringify(window.__checkmateInput || null);
}";

/// Installe l'enregistreur sur le canvas, sans interrompre la signature.
pub async fn install(canvas: &Element) {
    let function = INSTALL_JS.replace("__MAX_EVENTS__", &MAX_EVENTS.to_string());
    let _ = canvas.call_js_fn(&function, true).await;
}

/// Relit le journal et rend le resume borne, ou `null` sans enregistreur.
pub async fn collect(canvas: &Element) -> Value {
    let state = canvas
        .call_js_fn(COLLECT_JS, true)
        .await
        .ok()
        .and_then(|returns| returns.result.value)
        .and_then(|value| value.as_str().map(str::to_owned))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    state.map_or(Value::Null, |state| summarize(&state))
}

#[derive(Default)]
struct TypeSummary {
    total: u64,
    replay: u64,
    physical: u64,
    unknown: u64,
    pointer_events: u64,
    mouse_events: u64,
    touch_capable: u64,
    coalesced_events: u64,
}

fn summarize(state: &Value) -> Value {
    let all = state
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = state
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(all.len() as u64);
    let dropped = state.get("dropped").and_then(Value::as_u64).unwrap_or(0);
    let kept = all.len().min(MAX_EVENTS);
    let events = &all[..kept];
    let by_type = summarize_types(events);
    json!({
        "limit": MAX_EVENTS,
        "total": total,
        "kept": kept,
        "dropped": dropped,
        "byType": by_type,
        "largestGaps": largest_gaps(events),
        "events": events
    })
}

fn summarize_types(events: &[Value]) -> Vec<Value> {
    let mut summaries: std::collections::BTreeMap<String, TypeSummary> =
        std::collections::BTreeMap::new();
    for event in events {
        let Some(kind) = event.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let summary = summaries.entry(kind.to_owned()).or_default();
        summary.total += 1;
        match event.get("source").and_then(Value::as_str) {
            Some("replay") => summary.replay += 1,
            Some("physical") => summary.physical += 1,
            _ => summary.unknown += 1,
        }
        match event.get("compat").and_then(Value::as_str) {
            Some("pointer") => summary.pointer_events += 1,
            Some("mouse") => summary.mouse_events += 1,
            _ => {}
        }
        if event.get("firesTouchEvents").and_then(Value::as_bool) == Some(true) {
            summary.touch_capable += 1;
        }
        summary.coalesced_events += event.get("coalesced").and_then(Value::as_u64).unwrap_or(0);
    }
    summaries
        .into_iter()
        .map(|(kind, summary)| {
            json!({
                "type": kind,
                "total": summary.total,
                "replay": summary.replay,
                "physical": summary.physical,
                "unknown": summary.unknown,
                "pointerEvents": summary.pointer_events,
                "mouseEvents": summary.mouse_events,
                "touchCapable": summary.touch_capable,
                "coalescedEvents": summary.coalesced_events
            })
        })
        .collect()
}

fn largest_gaps(events: &[Value]) -> Vec<Value> {
    let mut gaps: Vec<(f64, Value)> = Vec::new();
    for pair in events.windows(2) {
        let (Some(previous), Some(current)) = (pair[0].as_object(), pair[1].as_object()) else {
            continue;
        };
        let (Some(from), Some(to)) = (
            previous.get("at").and_then(Value::as_f64),
            current.get("at").and_then(Value::as_f64),
        ) else {
            continue;
        };
        let millis = ((to - from) * 10.0).round() / 10.0;
        if millis < 0.0 {
            continue;
        }
        gaps.push((
            millis,
            json!({
                "ms": millis,
                "from": previous.get("kind").cloned().unwrap_or(Value::Null),
                "to": current.get("kind").cloned().unwrap_or(Value::Null),
                "fromAt": from,
                "toAt": to,
                "fromSource": previous.get("source").cloned().unwrap_or(Value::Null),
                "toSource": current.get("source").cloned().unwrap_or(Value::Null)
            }),
        ));
    }
    gaps.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    gaps.truncate(MAX_GAPS);
    gaps.into_iter().map(|(_, gap)| gap).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, at: f64, source: &str, compat: &str) -> Value {
        json!({
            "kind": kind,
            "at": at,
            "x": 4,
            "y": 5,
            "buttons": 1,
            "trusted": source == "physical",
            "pointerType": if compat == "pointer" { json!("mouse") } else { Value::Null },
            "pointerId": if compat == "pointer" { json!(1) } else { Value::Null },
            "isPrimary": if compat == "pointer" { json!(true) } else { Value::Null },
            "firesTouchEvents": false,
            "coalesced": if compat == "pointer" { json!(2) } else { Value::Null },
            "compat": compat,
            "source": source
        })
    }

    fn state(events: &[Value]) -> Value {
        json!({ "total": events.len(), "dropped": 0, "events": events })
    }

    #[test]
    fn resume_par_type_et_provenance() {
        let summary = summarize(&state(&[
            event("pointerdown", 0.0, "replay", "pointer"),
            event("mousedown", 0.2, "replay", "mouse"),
            event("pointermove", 8.0, "physical", "pointer"),
            event("mousemove", 8.1, "physical", "mouse"),
        ]));
        let types = summary["byType"].as_array().expect("types");
        let pointer_move = types
            .iter()
            .find(|entry| entry["type"] == "pointermove")
            .expect("pointermove");
        assert_eq!(pointer_move["physical"], 1);
        assert_eq!(pointer_move["replay"], 0);
        assert_eq!(pointer_move["coalescedEvents"], 2);
        let mouse_move = types
            .iter()
            .find(|entry| entry["type"] == "mousemove")
            .expect("mousemove");
        assert_eq!(mouse_move["mouseEvents"], 1);
        assert_eq!(mouse_move["pointerEvents"], 0);
    }

    #[test]
    fn garde_les_ecarts_les_plus_grands() {
        let events: Vec<Value> = (0..30)
            .map(|index| {
                let at = f64::from(index);
                event(
                    "pointermove",
                    if index == 7 { 60.0 } else { at },
                    "replay",
                    "pointer",
                )
            })
            .collect();
        let summary = summarize(&state(&events));
        let gaps = summary["largestGaps"].as_array().expect("ecarts");
        assert_eq!(gaps.len(), MAX_GAPS);
        assert!((gaps[0]["ms"].as_f64().expect("ms") - 54.0).abs() < 0.01);
        assert_eq!(gaps[0]["from"], "pointermove");
    }

    #[test]
    fn borne_le_volume_et_compte_les_abandons() {
        let events: Vec<Value> = (0..MAX_EVENTS + 12)
            .map(|index| {
                event(
                    "pointermove",
                    f64::from(u32::try_from(index).unwrap_or(u32::MAX)),
                    "replay",
                    "pointer",
                )
            })
            .collect();
        let state = json!({
            "total": events.len(),
            "dropped": 12,
            "events": events
        });
        let summary = summarize(&state);
        assert_eq!(summary["kept"], MAX_EVENTS);
        assert_eq!(summary["dropped"], 12);
        assert_eq!(
            summary["events"].as_array().expect("evenements").len(),
            MAX_EVENTS
        );
        let text = serde_json::to_string(&summary).expect("json");
        assert!(text.len() < 1_000_000, "volume : {}", text.len());
    }

    #[test]
    fn chaque_entree_porte_la_provenance_et_la_coalescence() {
        for line in [
            "pointerType",
            "pointerId",
            "isPrimary",
            "sourceCapabilities.firesTouchEvents",
            "getCoalescedEvents().length",
            "performance.now()",
            "__checkmateReplay",
        ] {
            assert!(INSTALL_JS.contains(line), "champ absent : {line}");
        }
        assert!(INSTALL_JS.contains("source: replay ? 'replay'"));
    }
}
