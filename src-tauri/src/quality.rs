//! How smooth a flight was, how much memory it took and whether the build showed more frames than the game's engine made.
//! All of it comes from files that the flight leaves anyway: PresentMon's `frames.csv`, the runner's `camera.log` with the
//! engine's own frame counter, and `load.csv`. The average, the 1% low and the percentiles stay the runner's.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use crate::flight_points::{frames_in, graphics_card, parse_frames, parse_load, peak_of, windows, Peak};

/// A frame is a stutter when it took more than twice the median of the frames around it.
const STUTTER: f64 = 2.0;
/// Frames before and after it that count as around it.
const AROUND: usize = 30;
/// Shown frames for each engine frame up to which there are no extra ones, and from which there are.
const NO_EXTRA: f64 = 1.02;
const EXTRA: f64 = 1.5;
/// Gap between consecutive presents at or above which a present stall/wedge is flagged.
const PRESENT_STALL_MS: f64 = 1000.0;

/// The frames of one zone's route.
pub(crate) struct Zone {
    pub index: usize,
    /// Second of the route at which the frame began, and its time in ms.
    pub frames: Vec<(f64, f64)>,
    /// Frames that the engine counted in the same time.
    pub engine: Option<u64>,
}

/// The zones of a round from the text of its `camera.log` and `frames.csv`.
pub(crate) fn zones(camera: &str, frames: &str) -> Vec<Zone> {
    let (ticks, windows) = windows(camera);
    zones_and_present_in(camera, frames, ticks, &windows).0
}

/// `zones` and PresentMon present metadata, with the ticks in a second and the route of each zone as `windows` read
/// them from the same `camera.log`.
fn zones_and_present_in(camera: &str, frames: &str, ticks: i64, windows: &BTreeMap<usize, (i64, i64)>) -> (Vec<Zone>, Value) {
    let Some(frames) = parse_frames(frames) else { return (Vec::new(), Value::Null) };
    let counted = engine_frames(camera);
    let mut modes: BTreeMap<String, u64> = BTreeMap::new();
    let mut dc: Vec<f64> = Vec::new();
    let mut longest_gap_ms = 0.0f64;
    let mut any_meta = false;
    let zones: Vec<Zone> = windows.iter().map(|(&index, &(from, to))| {
        let inside = |at: &&(i64, u64)| (from..=to).contains(&at.0);
        let (first, last) = (counted.iter().find(inside), counted.iter().rfind(inside));
        let engine = first.zip(last).and_then(|(first, last)| last.1.checked_sub(first.1)).filter(|made| *made > 0).map(|made| made + 1);
        let in_zone = frames_in(&frames, (from, to));
        let mut prev: Option<(i64, Option<f64>)> = None;
        for frame in &in_zone {
            if let Some(mode) = frame.present_mode {
                *modes.entry(mode.to_string()).or_insert(0) += 1;
                any_meta = true;
            }
            if let Some(val) = frame.display_change_ms {
                dc.push(val);
                any_meta = true;
            }
            if frame.time_in_ms.is_some() {
                any_meta = true;
            }
            if let Some((prev_start, prev_t)) = prev {
                let gap = match (prev_t, frame.time_in_ms) {
                    (Some(a), Some(b)) => (b - a).max(0.0),
                    _ if ticks > 0 => (frame.start - prev_start).max(0) as f64 * 1000.0 / ticks as f64,
                    _ => 0.0,
                };
                if gap > longest_gap_ms {
                    longest_gap_ms = gap;
                }
            }
            prev = Some((frame.start, frame.time_in_ms));
        }
        let frames = in_zone.into_iter().map(|frame| ((frame.start - from) as f64 / ticks as f64, frame.ms)).collect();
        Zone { index, frames, engine }
    }).filter(|zone| !zone.frames.is_empty()).collect();
    let present = if zones.is_empty() { Value::Null } else { build_present(modes, dc, longest_gap_ms, any_meta) };
    (zones, present)
}

/// Tick and engine frame of each `F <n> <thread> <tick> <engine frame> ...` line.
fn engine_frames(camera: &str) -> Vec<(i64, u64)> {
    camera.lines().filter_map(|line| {
        let mut words = line.strip_prefix("F ")?.split_ascii_whitespace();
        Some((words.nth(2)?.parse().ok()?, words.next()?.parse().ok()?))
    }).collect()
}

/// The slowest `one_in`th part of the frames as frames per second: 1000 by their mean. The runner's rule for the 1% low.
pub(crate) fn low(ordered: &[f64], one_in: usize) -> Option<f64> {
    let count = (ordered.len() / one_in).max(1);
    let slowest = ordered.get(ordered.len().checked_sub(count)?..)?;
    Some(1000.0 * count as f64 / slowest.iter().sum::<f64>())
}

/// The nearest rank, as the runner takes it.
pub(crate) fn percentile(ordered: &[f64], percent: f64) -> Option<f64> {
    ordered.get(rank_at(ordered.len(), percent)).copied()
}

/// Where the nearest rank of `percent` is among `count` values in order.
fn rank_at(count: usize, percent: f64) -> usize {
    // In tenths of a percent and whole numbers: 99.9% of 1000 frames is the 999th, which a fraction would round up.
    let rank = ((percent * 10.0).round() as usize * count).div_ceil(1000);
    rank.max(1) - 1
}

pub(crate) fn in_order(times: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut ordered: Vec<f64> = times.collect();
    ordered.sort_unstable_by(f64::total_cmp);
    ordered
}

/// Time in ms that the zone spent in stutters.
fn stutter_ms(frames: &[(f64, f64)]) -> f64 {
    // One list for all frames, and only its median put in place. Before, every frame of a flight got a new list
    // of the 61 frames around it, sorted from end to end.
    let mut around: Vec<f64> = Vec::with_capacity(2 * AROUND + 1);
    frames.iter().enumerate().filter(|(at, (_, ms))| {
        around.clear();
        around.extend(frames[at.saturating_sub(AROUND)..(at + AROUND + 1).min(frames.len())].iter().map(|(_, ms)| *ms));
        let middle = rank_at(around.len(), 50.0);
        if middle >= around.len() { return false; }
        // The value that a sort puts there: values that `total_cmp` calls equal are the same to the last bit.
        let median = *around.select_nth_unstable_by(middle, f64::total_cmp).1;
        *ms > STUTTER * median
    }).map(|(_, (_, ms))| ms).sum()
}

fn round(value: f64, digits: i32) -> f64 { (value * 10f64.powi(digits)).round() / 10f64.powi(digits) }

fn text(path: &Path) -> String { fs::read(path).map(|raw| String::from_utf8_lossy(&raw).into_owned()).unwrap_or_default() }

/// A round as its `camera.log` and `frames.csv` have it, read once. The ZIP of a flight asked for the same zones four
/// times, and each time both files were read and parsed anew.
pub(crate) struct Round {
    pub zones: Vec<Zone>,
    present: Value,
    /// The first and last tick of each zone's route, also of a zone without frames.
    windows: BTreeMap<usize, (i64, i64)>,
}

/// The round in `folder`.
pub(crate) fn read_round(folder: &Path) -> Round {
    let run = folder.join("run");
    let camera = text(&run.join("camera.log"));
    let (ticks, windows) = windows(&camera);
    let (zones, present) = zones_and_present_in(&camera, &text(&run.join("frames.csv")), ticks, &windows);
    Round { zones, present, windows }
}

/// For the flight's freecam.json. Null when the round in `folder` left no frames.
pub(crate) fn of(folder: &Path) -> Value { of_round(folder, &read_round(folder)) }

/// `of`, for a round that is read already. `folder` is still the round's: the load of the PC is in a file of its own.
pub(crate) fn of_round(folder: &Path, read: &Round) -> Value {
    let (zones, windows) = (&read.zones, &read.windows);
    if zones.is_empty() { return Value::Null; }
    let times = in_order(zones.iter().flat_map(|zone| zone.frames.iter().map(|(_, ms)| *ms)));
    let whole: f64 = times.iter().sum();
    let over = |limit: f64| times.iter().filter(|ms| **ms > limit).count();
    let mut slowest: Vec<(usize, f64, f64)> = zones.iter().flat_map(|zone| zone.frames.iter().map(|(at, ms)| (zone.index, *at, *ms))).collect();
    slowest.sort_by(|a, b| b.2.total_cmp(&a.2));
    slowest.truncate(3);
    let load = parse_load(&text(&folder.join(crate::flight_load::FILE)));
    let peak = |what: Peak| peak_of(&load, windows, what);
    json!({
        "p999_ms": percentile(&times, 99.9).map(|ms| round(ms, 2)), "low_01pct_fps": low(&times, 1000).map(|fps| round(fps, 1)),
        "over50": over(50.0), "over100": over(100.0), "over250": over(250.0),
        "stutter_pct": round(zones.iter().map(|zone| stutter_ms(&zone.frames)).sum::<f64>() / whole * 100.0, 2),
        "slowest": slowest.iter().map(|(zone, at, ms)| json!({"zone": zone, "second": round(*at, 1), "ms": round(*ms, 1)})).collect::<Vec<_>>(),
        "ram_peak_mb": peak(Peak::Ram), "vram_peak_mb": peak(Peak::Vram), "vram_total_mb": peak(Peak::VramTotal),
        "graphics_card": graphics_card(&load, windows),
        "engine": engine(zones),
        "present": read.present.clone(),
    })
}

/// PresentMode counts, MsBetweenDisplayChange percentiles, and present-stall/wedge detection across zones.
/// Returns Null for minimal legacy CSVs without optional PresentMon columns and without a stall.
fn build_present(modes: BTreeMap<String, u64>, dc: Vec<f64>, longest_gap_ms: f64, any_meta: bool) -> Value {
    let stall_detected = longest_gap_ms >= PRESENT_STALL_MS;
    if !any_meta && !stall_detected {
        return Value::Null;
    }
    let display_change = if dc.is_empty() {
        Value::Null
    } else {
        let ordered = in_order(dc.into_iter());
        let mean = ordered.iter().sum::<f64>() / ordered.len() as f64;
        json!({
            "count": ordered.len(),
            "mean_ms": round(mean, 2),
            "p50_ms": percentile(&ordered, 50.0).map(|ms| round(ms, 2)),
            "p95_ms": percentile(&ordered, 95.0).map(|ms| round(ms, 2)),
            "p99_ms": percentile(&ordered, 99.0).map(|ms| round(ms, 2)),
        })
    };
    json!({
        "present_modes": modes,
        "display_change": display_change,
        "longest_gap_ms": round(longest_gap_ms, 1),
        "stall_detected": stall_detected,
        "stall_threshold_ms": PRESENT_STALL_MS,
    })
}

/// Shown frames against the engine's own. The zone that differs most speaks for the flight. Null without the counter.
pub(crate) fn engine(zones: &[Zone]) -> Value {
    let counted: Vec<(&Zone, u64)> = zones.iter().filter_map(|zone| Some((zone, zone.engine?))).collect();
    if zones.is_empty() || counted.len() != zones.len() { return Value::Null; }
    let most = counted.iter().map(|(zone, made)| zone.frames.len() as f64 / *made as f64).fold(0.0, f64::max);
    json!({"shown": zones.iter().map(|zone| zone.frames.len()).sum::<usize>(), "made": counted.iter().map(|(_, made)| made).sum::<u64>(), "shown_per_made": round(most, 3)})
}

/// Whether frame generation was off, as far as the frames tell. None when they do not.
/// Frames that a graphics driver adds after the build has shown its own are not among them.
pub(crate) fn frame_generation_off(quality: &Value) -> Option<bool> {
    let ratio = quality["engine"]["shown_per_made"].as_f64()?;
    if ratio <= NO_EXTRA { Some(true) } else if ratio >= EXTRA { Some(false) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One zone of `made` engine frames of 10 ms, each shown `times` times.
    fn round_with(made: usize, times: usize) -> (String, String) {
        let (mut camera, mut frames) = ("H 2 1000 20 1 10\nU 1 21 2 6 1\nP 4 10000\n".to_string(), "Application,ProcessID,SwapChainAddress,MsBetweenPresents,CPUStartQPC\n".to_string());
        for at in 0..made {
            let tick = 10_000 + at * 10;
            camera.push_str(&format!("F {at} 7 {tick} {} 0 0\n", 500 + at));
            for shown in 0..times { frames.push_str(&format!("demo.exe,42,0xA,{},{}\n", 10.0 / times as f64, tick + shown * 10 / times)); }
        }
        (camera + &format!("P 5 {}\n", 10_000 + made * 10), frames)
    }

    #[test]
    fn extra_frames_are_seen() {
        for (times, off) in [(1, Some(true)), (2, Some(false)), (3, Some(false))] {
            let (camera, frames) = round_with(200, times);
            let engine = engine(&zones(&camera, &frames));
            assert_eq!((&engine["made"], &engine["shown"]), (&json!(200), &json!(200 * times)));
            assert_eq!(frame_generation_off(&json!({"engine": engine})), off, "{times}");
        }
        let (_, frames) = round_with(200, 1);
        let silent = zones("H 2 1000 20 1 10\nP 4 10000\nP 5 12000\n", &frames);
        assert!(engine(&silent).is_null(), "no counter, no claim");
        assert_eq!(frame_generation_off(&json!({"engine": null})), None);
        assert_eq!(frame_generation_off(&json!({"engine": {"shown_per_made": 1.2}})), None);
    }

    #[test]
    fn slow_frames_are_counted_where_they_were() {
        let dir = crate::build_repairs::ScratchFolder::new("quality").unwrap();
        let run = dir.0.join("run");
        fs::create_dir_all(&run).unwrap();
        assert!(of(&dir.0).is_null());
        let mut frames = "Application,ProcessID,SwapChainAddress,MsBetweenPresents,CPUStartQPC\n".to_string();
        for at in 0..1000 { frames.push_str(&format!("demo.exe,42,0xA,{},{}\n", if at == 500 { 300 } else { 10 }, 10_000 + at)); }
        fs::write(run.join("frames.csv"), frames).unwrap();
        fs::write(run.join("camera.log"), "H 2 1000 20 1 10\nU 3 21 2 6 1\nP 4 10000\nP 5 11000\n").unwrap();
        assert!(of(&dir.0)["graphics_card"].is_null());
        let row = |qpc: u32, core: u32, watts: u32| format!("{qpc},1,,,,,,90,,,{core},14001,{watts},60,,\n");
        fs::write(dir.0.join(crate::flight_load::FILE), format!("{}\n{}{}{}", crate::flight_load::HEADER, row(10_100, 2700, 240), row(10_900, 2800, 250), row(12_000, 300, 20))).unwrap();
        assert_eq!(of(&dir.0)["graphics_card"], json!({"core_mhz": 2750, "core_peak_mhz": 2800, "memory_mhz": 14001, "power_w": 245, "power_peak_w": 250, "temp_peak_c": 60}));
        fs::remove_file(dir.0.join(crate::flight_load::FILE)).unwrap();
        let found = of(&dir.0);
        assert_eq!((&found["over50"], &found["over100"], &found["over250"]), (&json!(1), &json!(1), &json!(1)));
        assert_eq!(found["slowest"][0], json!({"zone": 3, "second": 0.5, "ms": 300.0}));
        assert_eq!((&found["p999_ms"], &found["low_01pct_fps"], &found["stutter_pct"]), (&json!(10.0), &json!(3.3), &json!(2.92)));
        assert!(found["engine"].is_null() && found["vram_peak_mb"].is_null() && found["present"].is_null());
    }

    #[test]
    fn present_metadata_and_stalls_are_reported_when_available() {
        let dir = crate::build_repairs::ScratchFolder::new("qualitypresent").unwrap();
        let run = dir.0.join("run");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("camera.log"), "H 2 1000 20 1 10\nU 1 21 2 6 1\nP 4 10000\nP 5 15000\n").unwrap();

        // Normal PresentMon 2.6.1 capture with PresentMode, MsBetweenDisplayChange, TimeInMs.
        let mut csv = "Application,ProcessID,SwapChainAddress,PresentMode,TimeInMs,MsBetweenPresents,MsBetweenDisplayChange,CPUStartQPC\n".to_string();
        for i in 0..100 {
            let mode = if i < 80 { "Hardware: Independent Flip" } else { "Composed: Flip" };
            let dc = if i == 99 { "25.0" } else if i == 0 { "NA" } else { "10.0" };
            let t = 100.0 + i as f64 * 10.0;
            csv.push_str(&format!("demo.exe,42,0xA,{mode},{t:.1},10.0,{dc},{}\n", 10_000 + i * 10));
        }
        fs::write(run.join("frames.csv"), &csv).unwrap();
        let p = of(&dir.0)["present"].clone();
        assert_eq!(p["present_modes"]["Hardware: Independent Flip"], json!(80));
        assert_eq!(p["present_modes"]["Composed: Flip"], json!(20));
        assert_eq!(p["display_change"]["count"], json!(99));
        assert_eq!(p["display_change"]["p50_ms"], json!(10.0));
        assert_eq!(p["display_change"]["p99_ms"], json!(25.0));
        assert_eq!(p["longest_gap_ms"], json!(10.0));
        assert_eq!(p["stall_detected"], json!(false));

        // TimeInMs jump >= 1000 ms triggers stall_detected.
        let stall_csv = "\
Application,ProcessID,SwapChainAddress,PresentMode,TimeInMs,MsBetweenPresents,MsBetweenDisplayChange,CPUStartQPC
demo.exe,42,0xA,Hardware: Independent Flip,100.0,10.0,10.0,10000
demo.exe,42,0xA,Hardware: Independent Flip,1350.0,1250.0,1250.0,11250
";
        fs::write(run.join("frames.csv"), stall_csv).unwrap();
        let stall = of(&dir.0)["present"].clone();
        assert_eq!(stall["longest_gap_ms"], json!(1250.0));
        assert_eq!(stall["stall_detected"], json!(true));

        // QPC-only jump >= 1000 ms without optional columns also detects stall.
        let qpc_stall = "\
Application,ProcessID,SwapChainAddress,MsBetweenPresents,CPUStartQPC
demo.exe,42,0xA,10.0,10000
demo.exe,42,0xA,1100.0,11100
";
        fs::write(run.join("frames.csv"), qpc_stall).unwrap();
        let qpc = of(&dir.0)["present"].clone();
        assert_eq!(qpc["longest_gap_ms"], json!(1100.0));
        assert_eq!(qpc["stall_detected"], json!(true));
        assert!(qpc["display_change"].is_null());
    }

    #[test]
    fn a_slow_part_is_no_stutter() {
        let steady: Vec<(f64, f64)> = (0..200).map(|at| (0.0, if at < 100 { 10.0 } else { 40.0 })).collect();
        assert!(stutter_ms(&steady[..100]) == 0.0 && stutter_ms(&steady[100..]) == 0.0);
    }

    /// The rule as it was written first: the frames around each frame in a list of their own, sorted, and its median.
    fn stutter_ms_by_sorting(frames: &[(f64, f64)]) -> f64 {
        frames.iter().enumerate().filter(|(at, (_, ms))| {
            let around = in_order(frames[at.saturating_sub(AROUND)..(at + AROUND + 1).min(frames.len())].iter().map(|(_, ms)| *ms));
            percentile(&around, 50.0).is_some_and(|median| *ms > STUTTER * median)
        }).map(|(_, (_, ms))| ms).sum()
    }

    #[test]
    fn the_stutter_time_is_to_the_last_bit_that_of_sorted_lists() {
        // Frame times that repeat, with spikes at no fixed distance. The same every time.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        let all: Vec<(f64, f64)> = (0..4000).map(|at| {
            let draw = next();
            let ms = match draw % 23 { 0 => 40.0 + (draw % 977) as f64 / 7.0, 1 | 2 => 16.7, _ => 8.0 + (draw % 613) as f64 / 97.0 };
            (at as f64, ms)
        }).collect();
        for length in [0, 1, 2, 3, AROUND, AROUND + 1, 2 * AROUND, 2 * AROUND + 1, 2 * AROUND + 2, 500, 4000] {
            for start in [0, 7, 1000] {
                let frames = &all[start.min(all.len() - length)..][..length];
                assert_eq!(stutter_ms(frames).to_bits(), stutter_ms_by_sorting(frames).to_bits(), "{length} frames from {start}");
            }
        }
        assert!(stutter_ms(&all) > 0.0, "the frames have stutters to find");
        // Zeros of both signs and frames that are all the same are no reason to differ either.
        let flat: Vec<(f64, f64)> = (0..200).map(|at| (0.0, if at % 3 == 0 { -0.0 } else { 0.0 })).chain((0..200).map(|_| (0.0, 5.0))).chain([(0.0, 11.0)]).collect();
        assert_eq!(stutter_ms(&flat).to_bits(), stutter_ms_by_sorting(&flat).to_bits());
    }

    #[test]
    fn the_rules_are_those_of_the_runner() {
        let times = in_order((1..=200).map(f64::from));
        assert_eq!((percentile(&times, 50.0), percentile(&times, 95.0), percentile(&times, 99.0)), (Some(100.0), Some(190.0), Some(198.0)));
        assert_eq!(low(&times, 100), Some(2000.0 / 399.0));
        assert_eq!((low(&[], 100), percentile(&[], 50.0)), (None, None));
    }
}
