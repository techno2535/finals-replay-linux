//! Labelled OCR crops and how an engine's reading is scored against them.
//! Shared by the regression test and the `ocr_bench` example.

use std::path::{Path, PathBuf};

use finals_core::ocr::{Image, Ocr};
use finals_core::types::{OcrLine, OcrWord};
use serde::Deserialize;

/// One crop exactly as the pipeline hands it to the engine, with what a person
/// reads in it.
#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    /// PNG in `crops/`.
    pub file: String,
    /// Which pipeline read it: killfeed, killfeed_ink, center, top, chat, sb_rs,
    /// sb_rows, full, perf.
    pub kind: String,
    /// "exact": the whole text is known (text and order score as errors).
    /// "has": only some words are labelled; missing ones count, extra ones don't.
    /// "overlay": the performance overlay; `expected` is its FPS, frame time and
    /// game CPU time ("158 6.3 6.0"), compared as `overhead::parse_overlay` reads them.
    pub mode: String,
    pub rect: [f32; 4],
    pub scale: f32,
    pub full_w: u32,
    pub full_h: u32,
    /// Lines top to bottom, words left to right, lines joined by `\n`.
    pub expected: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub note: String,
}

/// `FR_OCR_FIXTURES` points at another set (the full local one the bake-off uses).
pub fn fixtures_dir() -> PathBuf {
    std::env::var_os("FR_OCR_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("ocr_fixtures")
        })
}

pub fn load_labels() -> Vec<Label> {
    let p = fixtures_dir().join("labels.json");
    let s = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

pub fn load_crop(l: &Label) -> Image {
    let p = fixtures_dir().join("crops").join(&l.file);
    let (width, height, bgra) = finals_core::platform::decode_image(&p)
        .unwrap_or_else(|e| panic!("{}: {e:#}", p.display()));
    Image {
        width,
        height,
        bgra,
    }
}

pub fn read(ocr: &Ocr, l: &Label, img: &Image) -> Vec<OcrLine> {
    ocr.recognize(img, l.rect, l.scale, l.full_w, l.full_h)
        .unwrap_or_default()
}

/// Reading order: words into rows by height, rows top to bottom, words left to
/// right; rows joined by `\n`.
pub fn text_of(lines: &[OcrLine]) -> String {
    let mut words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    words.sort_by(|a, b| {
        a.cy()
            .partial_cmp(&b.cy())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut rows: Vec<Vec<&OcrWord>> = Vec::new();
    for w in words {
        match rows.last_mut() {
            Some(r) if (r[0].cy() - w.cy()).abs() < 0.5 * r[0].h.max(w.h) => r.push(w),
            _ => rows.push(vec![w]),
        }
    }
    rows.iter()
        .map(|r| {
            let mut r = r.clone();
            r.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
            r.iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What an engine's lines come to for scoring this label.
pub fn reading(l: &Label, lines: &[OcrLine]) -> String {
    if l.mode != "overlay" {
        return text_of(lines);
    }
    match finals_core::overhead::parse_overlay(lines) {
        Some(r) => format!(
            "{} {} {}",
            r.fps,
            r.frame_ms.map_or("-".into(), |v| format!("{v:.1}")),
            r.cpu_ms.map_or("-".into(), |v| format!("{v:.1}"))
        ),
        None => String::new(),
    }
}

/// Upper case, one space between words, rows joined by a space. The brackets
/// and bars around club tags are drawing, not text.
///
/// The killfeed's ">" is dropped too: it is a thin chevron beside a weapon icon,
/// which a text detector does not find, and the detector falls back on the icon's
/// gap to split a row. `FR_SCORE_ARROWS=1` counts it.
pub fn norm(s: &str) -> String {
    let arrows = std::env::var_os("FR_SCORE_ARROWS").is_some();
    s.to_uppercase()
        .replace(['[', ']', '|'], " ")
        .split_whitespace()
        .filter(|t| arrows || *t != ">")
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

// The test and the bench each use some of the fields.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct Score {
    /// Normalised text equal (exact labels only).
    pub exact: bool,
    /// Edit distance over the expected length (exact labels only).
    pub cer: f32,
    pub expected_tokens: usize,
    /// Expected words found in the reading.
    pub found_tokens: usize,
    pub read_tokens: usize,
    /// Read words that are not expected words.
    pub extra_tokens: usize,
}

pub fn score(l: &Label, pred: &str) -> Score {
    let (e, p) = (norm(&l.expected), norm(pred));
    let ec: Vec<char> = e.chars().collect();
    let pc: Vec<char> = p.chars().collect();
    let mut pool: Vec<&str> = p.split(' ').filter(|t| !t.is_empty()).collect();
    let exp: Vec<&str> = e.split(' ').filter(|t| !t.is_empty()).collect();
    let read_tokens = pool.len();
    let mut found = 0;
    for t in &exp {
        if let Some(i) = pool.iter().position(|x| x == t) {
            pool.swap_remove(i);
            found += 1;
        }
    }
    Score {
        exact: e == p,
        cer: if ec.is_empty() {
            f32::from(!pc.is_empty())
        } else {
            edit_distance(&ec, &pc) as f32 / ec.len() as f32
        },
        expected_tokens: exp.len(),
        found_tokens: found,
        read_tokens,
        extra_tokens: pool.len(),
    }
}
