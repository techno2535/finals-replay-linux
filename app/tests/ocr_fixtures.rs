//! OCR regression test: the crops the pipeline feeds the engine (see
//! `tests/ocr_fixtures/`), read and compared with what a person reads in them.
//! The floor is set under what the engine scores, to catch breakage
//! (`cargo run --example ocr_bench` has the per-kind numbers).
#![cfg(target_os = "linux")]

#[path = "ocr_fixtures/score.rs"]
mod score;

use std::collections::BTreeMap;

#[test]
fn crops_are_read_as_labelled() {
    // The models ship with the app package; a checkout without them skips.
    let ocr = match finals_core::ocr::Ocr::new() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("skipping: OCR models unavailable: {e:#}");
            return;
        }
    };
    let labels = score::load_labels();
    assert!(!labels.is_empty());
    // kind -> (exact crops, exact hits, tokens expected, tokens found)
    let mut by_kind: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    for l in &labels {
        let img = score::load_crop(l);
        let pred = score::reading(l, &score::read(&ocr, l, &img));
        let s = score::score(l, &pred);
        let e = by_kind.entry(l.kind.clone()).or_default();
        if l.mode == "exact" {
            e.0 += 1;
            e.1 += usize::from(s.exact);
        }
        e.2 += s.expected_tokens;
        e.3 += s.found_tokens;
    }
    let (mut tok, mut found) = (0, 0);
    for (k, (n, hit, t, f)) in &by_kind {
        eprintln!("{k:14} exact {hit}/{n}  words {f}/{t}");
        tok += t;
        found += f;
    }
    let recall = found as f32 / tok.max(1) as f32;
    // About 0.85 on these crops.
    let floor = 0.78;
    assert!(recall >= floor, "word recall {recall:.2} is below {floor}");
}

/// Real case (ranked, 2026-12-10): killed at the buzzer, the screen shows only
/// the bottom bar ("ELIMINATED BY: <name>") and "TEAM WIPED!", and the
/// killfeed row is drawn tilted. The death was missed because the bar's text
/// measured 1.9% tall here against the 2.2% the detector asks for (it is 2.9%
/// in the Windows engine's boxes), and the row's two halves never grouped.
#[test]
#[ignore = "fixtures are private: the screenshots show other players' gamertags and were removed from the public repo"]
fn death_at_the_buzzer_reaches_the_detector() {
    use finals_core::detector::Detector;
    use finals_core::hud::HudProfile;
    use finals_core::types::{Observation, Signal};

    let ocr = match finals_core::ocr::Ocr::new() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("skipping: OCR models unavailable: {e:#}");
            return;
        }
    };
    let labels = score::load_labels();
    let mut det = Detector::new(HudProfile::default_profile(), "PlayerOne");
    let mut sigs = Vec::new();
    for (t, file, region) in [(1_000, "b_tilted__killfeed0__0.png", "killfeed"), (1_100, "b_teamwipe_bar__full0__0.jpg", "full")] {
        let l = labels.iter().find(|l| l.file == file).expect("fixture label");
        let lines = score::read(&ocr, l, &score::load_crop(l));
        if region == "full" {
            let bar = lines.iter().find(|l| l.text.to_uppercase().contains("ELIMINATED BY")).expect("the bar is read");
            let h = bar.words.iter().map(|w| w.h).fold(0.0f32, f32::max);
            assert!(h >= 0.022, "bar text is {h:.3} tall");
        }
        sigs.extend(det.feed(&Observation { t_ms: t, region: region.into(), lines }));
    }
    sigs.extend(det.flush(i64::MAX));
    let killers: Vec<_> = sigs.iter().filter_map(|s| if let Signal::Death { killer, .. } = s { Some(killer.clone()) } else { None }).collect();
    assert_eq!(killers.len(), 1, "{sigs:?}");
    let killer = killers[0].as_deref().unwrap_or("");
    assert!(killer.to_uppercase().contains("PLAYERTHREE"), "killer read as {killer:?}");
}
