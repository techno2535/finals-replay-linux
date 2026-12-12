//! OCR bake-off tool.
//!
//!   FR_DUMP_OCR=<scratch dir> ocr_bench dump <frame> <out dir> <tag>
//!       Run every region of a frame through the pipeline (killfeed twice: as is
//!       and from its team colours) and keep each image the engine was given as
//!       `<tag>__<region>__<n>.png` + `.json` in the out dir.
//!   ocr_bench layout <EmbarkOptionSaveGame.sav> <layout.json>
//!       Write the game layout the way diagnostics does, beside the frames.
//!   ocr_bench bench [--reps N] [--out results.json] [--show]
//!       Read every labelled crop in tests/ocr_fixtures with the engine in
//!       FINALS_OCR: accuracy per kind, time per crop, CPU use at the app's pace.
//!
//!   ocr_bench replay <frames dir> [--fps 3] [--layout layout.json] [--board]
//!       The app's OCR loop over frames recorded at --fps: each region is read
//!       when its profile `every_ms` (`boost_ms` with --board) is due, and the
//!       process CPU time is divided by the footage's duration.
//!
//! Engine variants come from the FINALS_* environment variables (see `linux/ocr.rs`).
#![cfg(target_os = "linux")]

#[path = "../tests/ocr_fixtures/score.rs"]
mod score;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use finals_core::hud::HudProfile;
use finals_core::ocr::{Image, Ocr};

/// Where the game's performance overlay sits (as the app crops it).
const PERF_STRIP: [f32; 4] = [0.66, 0.0, 1.0, 0.014];

fn load_frame(path: &Path) -> Result<Image> {
    let (w, h, bytes) = finals_core::platform::decode_image(path)?;
    let layout = [path.parent(), path.parent().and_then(|p| p.parent())]
        .into_iter()
        .flatten()
        .find_map(|d| std::fs::read_to_string(d.join("layout.json")).ok())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let raw = std::sync::Arc::new(Image {
        width: w,
        height: h,
        bgra: bytes,
    });
    let img = finals_core::ocr::prepare(&raw, &layout);
    Ok(std::sync::Arc::try_unwrap(img).unwrap_or_else(|a| (*a).clone()))
}

fn dump(args: &[String]) -> Result<()> {
    let (frame, out, tag) = (
        args.get(2).context("frame")?,
        args.get(3).context("out dir")?,
        args.get(4).context("tag")?,
    );
    let scratch = std::env::var("FR_DUMP_OCR").context("set FR_DUMP_OCR to a scratch directory")?;
    std::fs::create_dir_all(out)?;
    let prof = HudProfile::default_profile();
    let ocr = Ocr::new()?;
    let img = load_frame(Path::new(frame))?;
    let take = |region: &str, round: usize| -> Result<()> {
        let mut files: Vec<_> = std::fs::read_dir(&scratch)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        files.sort();
        for (k, f) in files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "png"))
            .enumerate()
        {
            let name = format!("{tag}__{region}{round}__{k}");
            std::fs::rename(f, Path::new(out).join(format!("{name}.png")))?;
            std::fs::rename(
                f.with_extension("json"),
                Path::new(out).join(format!("{name}.json")),
            )?;
        }
        Ok(())
    };
    for (name, r) in finals_core::ocr::region_order(&prof) {
        let rounds = if name == "killfeed" { 2 } else { 1 };
        for round in 0..rounds {
            let lines = finals_core::ocr::recognize_region(&ocr, &prof, &name, &r, &img)?;
            println!("{name}{round}: {} lines", lines.len());
            take(&name, round)?;
        }
    }
    // The game's performance overlay: its strip of the frame as captured, read at 4x.
    let (w, h, bgra) = finals_core::platform::decode_image(Path::new(frame))?;
    let raw = Image {
        width: w,
        height: h,
        bgra,
    };
    let [x0, y0, x1, y1] = PERF_STRIP;
    let strip = raw.crop_scaled([x0, y0, x1 - x0, y1 - y0], 1.0);
    let r = finals_core::hud::RegionDef {
        rect: [0.0, 0.0, 1.0, 1.0],
        scale: 4.0,
        every_ms: 1000,
        boost_ms: None,
    };
    finals_core::ocr::clear_prepared();
    let lines = finals_core::ocr::recognize_region(&ocr, &prof, "perf", &r, &strip)?;
    println!("perf: {} lines", lines.len());
    take("perf", 0)?;
    Ok(())
}

/// The app's real pace: reads per second of each kind while playing (HUD only)
/// and with the scoreboard up (profile `every_ms`/`boost_ms`).
fn pace(kind: &str, board: bool) -> f32 {
    match (kind, board) {
        ("killfeed" | "killfeed_ink", _) => 1000.0 / 340.0 / 2.0,
        ("center", _) => 1000.0 / 340.0,
        ("top" | "chat" | "perf", _) => 1.0,
        ("full", false) => 1.0,
        ("full", true) => 1000.0 / 340.0,
        ("sb_rs" | "sb_rows", true) => 1000.0 / 500.0,
        _ => 0.0,
    }
}

#[derive(Default)]
struct Agg {
    n: usize,
    exact_n: usize,
    exact_hit: usize,
    cer_sum: f32,
    tok: usize,
    found: usize,
    read: usize,
    extra: usize,
    wall_ms: f64,
    cpu_ms: f64,
}

fn bench(args: &[String]) -> Result<()> {
    let reps: usize = args
        .iter()
        .position(|a| a == "--reps")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let show = args.iter().any(|a| a == "--show");
    let ocr = Ocr::new()?;
    let labels = score::load_labels();
    let mut agg: BTreeMap<String, Agg> = BTreeMap::new();
    let mut results = Vec::new();
    for l in &labels {
        let img = score::load_crop(l);
        let mut pred = String::new();
        let (mut wall, mut cpu, mut counted) = (0f64, 0f64, 0);
        for r in 0..reps.max(1) {
            let c0 = finals_core::platform::process_cpu_100ns();
            let t0 = Instant::now();
            let lines = score::read(&ocr, l, &img);
            let (w, c) = (
                t0.elapsed().as_secs_f64() * 1000.0,
                (finals_core::platform::process_cpu_100ns() - c0) as f64 / 10_000.0,
            );
            if r == 0 {
                pred = score::reading(l, &lines);
                // The first read warms caches; it only counts when it's the only one.
                if reps > 1 {
                    continue;
                }
            }
            wall += w;
            cpu += c;
            counted += 1;
        }
        let (wall, cpu) = (wall / counted.max(1) as f64, cpu / counted.max(1) as f64);
        let s = score::score(l, &pred);
        let a = agg.entry(l.kind.clone()).or_default();
        a.n += 1;
        if l.mode == "exact" {
            a.exact_n += 1;
            a.exact_hit += usize::from(s.exact);
            a.cer_sum += s.cer;
        }
        a.tok += s.expected_tokens;
        a.found += s.found_tokens;
        a.read += s.read_tokens;
        a.extra += s.extra_tokens;
        a.wall_ms += wall;
        a.cpu_ms += cpu;
        if show && !(l.mode == "exact" && s.exact) {
            println!(
                "--- {} [{}] cer {:.2} found {}/{}\n  want: {}\n  got : {}",
                l.file,
                l.kind,
                s.cer,
                s.found_tokens,
                s.expected_tokens,
                score::norm(&l.expected),
                score::norm(&pred)
            );
        }
        results.push(serde_json::json!({ "file": l.file, "kind": l.kind, "pred": pred, "exact": s.exact, "cer": s.cer, "found": s.found_tokens, "expected": s.expected_tokens, "extra": s.extra_tokens, "wall_ms": wall, "cpu_ms": cpu }));
    }
    println!(
        "engine {}",
        std::env::var("FINALS_OCR").unwrap_or_else(|_| "default".into())
    );
    println!(
        "{:13} {:>4} {:>9} {:>6} {:>13} {:>6} {:>9} {:>9}",
        "kind", "n", "exact", "cer", "word recall", "extra", "wall ms", "cpu ms"
    );
    let (mut play_cpu, mut board_cpu) = (0f64, 0f64);
    let mut tot = Agg::default();
    for (k, a) in &agg {
        println!(
            "{k:13} {:>4} {:>4}/{:<4} {:>6.3} {:>6.1}% {:>5} {:>9.0} {:>9.0}",
            a.n,
            a.exact_hit,
            a.exact_n,
            a.cer_sum / a.exact_n.max(1) as f32,
            100.0 * a.found as f32 / a.tok.max(1) as f32,
            a.extra,
            a.wall_ms / a.n as f64,
            a.cpu_ms / a.n as f64
        );
        play_cpu += a.cpu_ms / a.n as f64 * pace(k, false) as f64;
        board_cpu += a.cpu_ms / a.n as f64 * pace(k, true) as f64;
        tot.n += a.n;
        tot.exact_n += a.exact_n;
        tot.exact_hit += a.exact_hit;
        tot.cer_sum += a.cer_sum;
        tot.tok += a.tok;
        tot.found += a.found;
        tot.extra += a.extra;
        tot.wall_ms += a.wall_ms;
        tot.cpu_ms += a.cpu_ms;
    }
    println!(
        "{:13} {:>4} {:>4}/{:<4} {:>6.3} {:>6.1}% {:>5} {:>9.0} {:>9.0}",
        "ALL",
        tot.n,
        tot.exact_hit,
        tot.exact_n,
        tot.cer_sum / tot.exact_n.max(1) as f32,
        100.0 * tot.found as f32 / tot.tok.max(1) as f32,
        tot.extra,
        tot.wall_ms / tot.n as f64,
        tot.cpu_ms / tot.n as f64
    );
    // ms of CPU per second of wall time / 10 = percent of one core.
    println!(
        "CPU at the app's pace (percent of one core): playing {:.1}%, scoreboard up {:.1}%",
        play_cpu / 10.0,
        board_cpu / 10.0
    );
    if let Some(p) = args
        .iter()
        .position(|a| a == "--out")
        .and_then(|i| args.get(i + 1))
    {
        std::fs::write(p, serde_json::to_string_pretty(&results)?)?;
    }
    Ok(())
}

/// The engine's loop (`spawn_ocr_thread`) over a directory of frames (JPEG/PNG,
/// sorted by name) taken at `fps`: process CPU per region and in all.
fn replay(args: &[String]) -> Result<()> {
    let dir = args.get(2).context("frames dir")?;
    let opt = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
    };
    let fps: f32 = opt("--fps").and_then(|v| v.parse().ok()).unwrap_or(3.0);
    let board = args.iter().any(|a| a == "--board");
    let layout: finals_core::layout::HudLayout = opt("--layout")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let max: usize = opt("--max")
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jpg" || e == "png"))
        .collect();
    files.sort();
    files.truncate(max);
    let prof = HudProfile::default_profile();
    let ocr = Ocr::new()?;
    let regions = finals_core::ocr::region_order(&prof);
    let cpu = || finals_core::platform::process_cpu_100ns() as f64 / 10_000.0;
    let mut last: std::collections::HashMap<String, i64> = Default::default();
    let mut per: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let (mut prep_ms, mut total_ms) = (0f64, 0f64);
    let mut feed: Vec<String> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let (w, h, bgra) = finals_core::platform::decode_image(f)?;
        let t = (i as f32 * 1000.0 / fps) as i64;
        let c0 = cpu();
        let raw = std::sync::Arc::new(Image {
            width: w,
            height: h,
            bgra,
        });
        let frame = finals_core::ocr::prepare(&raw, &layout);
        let c1 = cpu();
        prep_ms += c1 - c0;
        for (name, r) in &regions {
            let every = if board {
                r.boost_ms.unwrap_or(r.every_ms)
            } else {
                r.every_ms
            } as i64;
            if t - last.get(name).copied().unwrap_or(0) < every - 60 {
                continue;
            }
            last.insert(name.clone(), t);
            let a = cpu();
            let lines = finals_core::ocr::recognize_region(&ocr, &prof, name, r, &frame)?;
            let e = per.entry(name.clone()).or_default();
            e.0 += 1;
            e.1 += cpu() - a;
            if name == "killfeed" {
                feed.push(format!(
                    "{:6.1}s {}",
                    t as f32 / 1000.0,
                    score::text_of(&lines).replace('\n', " / ")
                ));
            }
        }
        total_ms += cpu() - c0;
    }
    let secs = files.len() as f64 / fps as f64;
    println!("{} frames, {secs:.0} s of footage", files.len());
    println!(
        "{:10} {:>6} {:>10} {:>8}",
        "region", "reads", "ms/read", "core %"
    );
    for (k, (n, ms)) in &per {
        println!(
            "{k:10} {n:>6} {:>10.1} {:>8.1}",
            ms / *n as f64,
            ms / secs / 10.0
        );
    }
    println!(
        "{:10} {:>6} {:>10} {:>8.1}",
        "prepare",
        files.len(),
        "",
        prep_ms / secs / 10.0
    );
    println!(
        "TOTAL OCR thread CPU: {:.1}% of one core",
        total_ms / secs / 10.0
    );
    if let Some(p) = opt("--feed") {
        std::fs::write(p, feed.join("\n"))?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("dump") => dump(&args),
        Some("bench") => bench(&args),
        Some("replay") => replay(&args),
        Some("read") => {
            // read <crop.png>...: what the engine reads in dumped crops (their .json beside them).
            let ocr = Ocr::new()?;
            for f in &args[2..] {
                let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
                    Path::new(f).with_extension("json"),
                )?)?;
                let (w, h, bgra) = finals_core::platform::decode_image(Path::new(f))?;
                let r: Vec<f32> = serde_json::from_value(meta["rect"].clone())?;
                let t0 = Instant::now();
                let lines = ocr.recognize(
                    &Image {
                        width: w,
                        height: h,
                        bgra,
                    },
                    [r[0], r[1], r[2], r[3]],
                    meta["scale"].as_f64().unwrap_or(1.0) as f32,
                    meta["full_w"].as_u64().unwrap_or(1) as u32,
                    meta["full_h"].as_u64().unwrap_or(1) as u32,
                )?;
                println!(
                    "{}\t{:.0}ms\t{}",
                    f,
                    t0.elapsed().as_secs_f32() * 1000.0,
                    score::text_of(&lines).replace('\n', " / ")
                );
            }
            Ok(())
        }
        Some("layout") => {
            // layout <EmbarkOptionSaveGame.sav> <out layout.json>: as diagnostics saves it.
            let l = finals_core::layout::parse_save(&std::fs::read(args.get(2).context("sav")?)?);
            std::fs::write(
                args.get(3).context("out")?,
                serde_json::to_string_pretty(&l)?,
            )?;
            println!("{l:?}");
            Ok(())
        }
        _ => Err(anyhow!(
            "usage: ocr_bench dump <frame> <out dir> <tag> | bench [--reps N] [--out FILE] [--show]"
        )),
    }
}
