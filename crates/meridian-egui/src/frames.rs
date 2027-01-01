//! Native frame-time graph: one flight or an A/B overlay aligned zone by zone,
//! plus the CPU/GPU-limited share bars. Drawn with egui_plot.
use crate::data::zone_label;
use crate::theme::{with_alpha, Palette};
use crate::widgets::{heading, mini_toggle, muted, section_label, share_bar};
use eframe::egui::{self, Label, RichText, Stroke, Ui};
use egui_plot::{HLine, Line, Plot, PlotPoint, PlotPoints, Polygon, Text, VLine};
use meridian_lib::egui_bridge as bridge;
use serde_json::Value;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Debug, Default)]
pub struct Limited {
    pub gpu_pct: f64,
    pub cap_pct: f64,
    pub cpu_pct: f64,
    pub unmeasured: u64,
}

#[derive(Clone, Debug, Default)]
pub struct FrameZone {
    pub index: i64,
    pub seconds: f64,
    pub at: Vec<f64>,
    pub ms: Vec<f64>,
    pub limited: Option<Limited>,
}

#[derive(Clone, Debug, Default)]
pub struct FramePayload {
    pub ok: bool,
    pub message: String,
    pub zones: Vec<FrameZone>,
    pub gpu_limited_from_pct: f64,
}

fn num(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite()).or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

fn parse_payload(value: &Value) -> FramePayload {
    let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("No frame times were recorded for this flight.")
            .to_string();
        return FramePayload { ok: false, message, zones: Vec::new(), gpu_limited_from_pct: 85.0 };
    }
    let mut zones = Vec::new();
    for zone in value.get("zones").and_then(Value::as_array).into_iter().flatten() {
        let seconds = num(&zone["seconds"]).unwrap_or(0.0);
        if seconds <= 0.0 {
            continue;
        }
        let at: Vec<f64> = zone["at"].as_array().into_iter().flatten().filter_map(num).collect();
        let ms: Vec<f64> = zone["ms"].as_array().into_iter().flatten().filter_map(num).collect();
        let count = at.len().min(ms.len());
        if count == 0 {
            continue;
        }
        let limited = if zone["limited"].is_object() {
            let l = &zone["limited"];
            Some(Limited {
                gpu_pct: num(&l["gpu_pct"]).unwrap_or(0.0),
                cap_pct: num(&l["cap_pct"]).unwrap_or(0.0),
                cpu_pct: num(&l["cpu_pct"]).unwrap_or(0.0),
                unmeasured: num(&l["unmeasured"]).unwrap_or(0.0).max(0.0) as u64,
            })
        } else {
            None
        };
        zones.push(FrameZone {
            index: zone["index"].as_i64().or_else(|| zone["index"].as_f64().map(|v| v.round() as i64)).unwrap_or(0),
            seconds,
            at: at[..count].to_vec(),
            ms: ms[..count].to_vec(),
            limited,
        });
    }
    FramePayload {
        ok: true,
        message: String::new(),
        zones,
        gpu_limited_from_pct: num(&value["gpu_limited_from_pct"]).unwrap_or(85.0),
    }
}

/// The frame rate of each second of a flight as `[second, fps]`, its zones one after the other. Without frames it is empty.
pub fn fps_by_second(value: &Value) -> Value {
    let mut points: Vec<[f64; 2]> = Vec::new();
    let mut start = 0.0;
    for zone in parse_payload(value).zones {
        // The last part of a zone counts when it is long enough to say something.
        let parts = (zone.seconds + 0.5).floor().max(1.0) as usize;
        let mut frames = vec![0u32; parts];
        for at in &zone.at {
            if let Some(count) = frames.get_mut(at.max(0.0) as usize) { *count += 1; }
        }
        for (part, count) in frames.into_iter().enumerate() {
            let long = (zone.seconds - part as f64).clamp(0.5, 1.0);
            let fps = count as f64 / long;
            points.push([((start + part as f64 + long * 0.5) * 100.0).round() / 100.0, (fps * 10.0).round() / 10.0]);
        }
        start += zone.seconds;
    }
    serde_json::json!(points)
}

/// Small per-session cache keyed by the flight folder. A failed read only stays while its graph is on the page:
/// `failed` has the pass that last asked for it, so the next opening reads the file again.
#[derive(Default)]
pub struct FrameStore {
    entries: HashMap<String, FramePayload>,
    pending: HashMap<String, std::sync::mpsc::Receiver<FramePayload>>,
    failed: HashMap<String, u64>,
    /// What each open chart draws, and for which flights. The window is drawn many times a second.
    models: HashMap<String, (Vec<ChartRequest>, Rc<PlotModel>)>,
}

/// State of a non-blocking frame-time load.
pub enum FrameLoad<'a> {
    Ready(&'a FramePayload),
    Loading,
}

impl FrameStore {
    /// `pass` is `Context::cumulative_pass_nr`: an open graph asks in every pass.
    #[allow(dead_code)]
    pub fn get(&mut self, dir: &str, pass: u64) -> &FramePayload {
        self.get_with(dir, pass, bridge::flight_frames)
    }

    fn get_with(&mut self, dir: &str, pass: u64, read: impl FnOnce(&str) -> Value) -> &FramePayload {
        let opened_again = self.failed.get(dir).is_some_and(|last| pass > last + 1);
        if opened_again || !self.entries.contains_key(dir) {
            self.entries.insert(dir.to_string(), parse_payload(&read(dir)));
        }
        let payload = self.entries.get(dir).expect("inserted above");
        if payload.ok {
            self.failed.remove(dir);
        } else {
            self.failed.insert(dir.to_string(), pass);
        }
        payload
    }

    /// Non-blocking load keyed by `dir`. Spawns a background worker on miss or retry and
    /// calls `ctx.request_repaint()` when it finishes.
    pub fn poll_or_spawn(&mut self, dir: &str, pass: u64, ctx: &egui::Context) -> FrameLoad<'_> {
        let ctx = ctx.clone();
        self.poll_or_spawn_with(
            dir,
            pass,
            move |dir_owned| bridge::flight_frames(&dir_owned),
            move || ctx.request_repaint(),
        )
    }

    fn poll_or_spawn_with(
        &mut self,
        dir: &str,
        pass: u64,
        read: impl FnOnce(String) -> Value + Send + 'static,
        notify: impl FnOnce() + Send + 'static,
    ) -> FrameLoad<'_> {
        if let Some(result) = self.pending.get(dir).map(|rx| rx.try_recv()) {
            match result {
                Ok(payload) => {
                    self.pending.remove(dir);
                    if payload.ok {
                        self.failed.remove(dir);
                    } else {
                        self.failed.insert(dir.to_string(), pass);
                    }
                    self.entries.insert(dir.to_string(), payload);
                    return FrameLoad::Ready(&self.entries[dir]);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return FrameLoad::Loading,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending.remove(dir);
                    self.entries.insert(
                        dir.to_string(),
                        FramePayload {
                            ok: false,
                            message: "Could not read frame times (worker stopped).".to_string(),
                            zones: Vec::new(),
                            gpu_limited_from_pct: 85.0,
                        },
                    );
                    self.failed.insert(dir.to_string(), pass);
                    return FrameLoad::Ready(&self.entries[dir]);
                }
            }
        }

        let opened_again = self.failed.get(dir).is_some_and(|last| pass > last + 1);
        if !opened_again && self.entries.contains_key(dir) {
            if !self.entries[dir].ok {
                self.failed.insert(dir.to_string(), pass);
            }
            return FrameLoad::Ready(&self.entries[dir]);
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let dir_owned = dir.to_string();
        std::thread::spawn(move || {
            let payload = parse_payload(&read(dir_owned));
            let _ = tx.send(payload);
            notify();
        });
        self.pending.insert(dir.to_string(), rx);
        FrameLoad::Loading
    }

    /// The model of the chart `key`. All its flights were read (`get` or `poll_or_spawn`), and what was read stays for the session.
    fn model(&mut self, key: &str, requests: &[ChartRequest]) -> Result<Rc<PlotModel>, String> {
        if let Some((_, model)) = self.models.get(key).filter(|(of, _)| of == requests) {
            return Ok(model.clone());
        }
        let payloads: Vec<&FramePayload> = requests.iter().map(|r| &self.entries[&r.dir]).collect();
        let model = Rc::new(align_model(requests, &payloads)?);
        self.models.insert(key.to_string(), (requests.to_vec(), model.clone()));
        Ok(model)
    }
}

/// One flight to draw in the chart.
#[derive(Clone, PartialEq)]
pub struct ChartRequest {
    pub name: String,
    pub letter: &'static str,
    pub dir: String,
    pub passes: Vec<(i64, String)>,
}

#[derive(Clone, Debug)]
struct PlotRun {
    letter: &'static str,
    name: String,
}

#[derive(Clone, Debug)]
struct PlotSeries {
    seconds: f64,
    raw_at: Vec<f64>,
    raw_ms: Vec<f64>,
    points: Vec<[f64; 2]>,
    limited: Option<Limited>,
}

#[derive(Clone, Debug)]
struct PlotZone {
    label: String,
    index: i64,
    from: f64,
    to: f64,
    series: Vec<PlotSeries>,
}

struct PlotModel {
    zones: Vec<PlotZone>,
    total: f64,
    y_top: f64,
    paired: bool,
    runs: Vec<PlotRun>,
    omitted_zones: usize,
}

fn decimate(x: &[f64], y: &[f64], max_points: usize) -> Vec<[f64; 2]> {
    let n = x.len().min(y.len());
    if n == 0 {
        return Vec::new();
    }
    if n <= max_points || n <= 2 {
        return (0..n).map(|i| [x[i], y[i]]).collect();
    }
    let buckets = (max_points / 2).max(1);
    let inner = n - 2;
    let mut out = Vec::with_capacity(max_points + 4);
    out.push([x[0], y[0]]);
    for bucket in 0..buckets {
        let start = 1 + bucket * inner / buckets;
        let end = 1 + (bucket + 1) * inner / buckets;
        if start >= end {
            continue;
        }
        let mut lo = start;
        let mut hi = start;
        for i in start + 1..end {
            if y[i] < y[lo] {
                lo = i;
            }
            if y[i] > y[hi] {
                hi = i;
            }
        }
        if lo == hi {
            out.push([x[lo], y[lo]]);
        } else if lo < hi {
            out.push([x[lo], y[lo]]);
            out.push([x[hi], y[hi]]);
        } else {
            out.push([x[hi], y[hi]]);
            out.push([x[lo], y[lo]]);
        }
    }
    out.push([x[n - 1], y[n - 1]]);
    out
}

fn pass_name(passes: &[(i64, String)], index: i64) -> Option<&str> {
    passes.iter().find(|(idx, _)| *idx == index).map(|(_, name)| name.as_str())
}

fn align_model(requests: &[ChartRequest], payloads: &[&FramePayload]) -> Result<PlotModel, String> {
    let paired = requests.len() > 1;
    let mut selected: Vec<(usize, &FrameZone, Vec<&FrameZone>)> = Vec::new();
    let omitted_zones;
    if paired {
        let first = &payloads[0];
        let second = &payloads[1];
        let mut omitted = 0usize;
        for zone in &first.zones {
            let first_name = pass_name(&requests[0].passes, zone.index);
            let other = second.zones.iter().find(|other| {
                other.index == zone.index && pass_name(&requests[1].passes, other.index) == first_name
            });
            if let Some(other) = other {
                selected.push((zone.index as usize, zone, vec![zone, other]));
            } else {
                omitted += 1;
            }
        }
        if selected.is_empty() {
            return Err("The two flights have no zone in common.".to_string());
        }
        omitted_zones = omitted;
    } else {
        for zone in &payloads[0].zones {
            selected.push((zone.index as usize, zone, vec![zone]));
        }
        omitted_zones = 0;
    }

    let mut zones = Vec::new();
    let mut offset = 0.0;
    let mut all_ms: Vec<f64> = Vec::new();
    for (_ordinal, zone, run_zones) in &selected {
        let width = run_zones.iter().map(|z| z.seconds).fold(0.0_f64, f64::max);
        let index = zone.index;
        let label = zone_label(index, pass_name(&requests[0].passes, index).unwrap_or(""));
        let mut series = Vec::new();
        for run_zone in run_zones {
            let mut xs = Vec::with_capacity(run_zone.at.len());
            for at in &run_zone.at {
                let fraction = (at / run_zone.seconds).clamp(0.0, 1.0);
                xs.push(offset + fraction * width);
            }
            all_ms.extend(run_zone.ms.iter().copied().filter(|v| v.is_finite()));
            let points = decimate(&xs, &run_zone.ms, 900);
            series.push(PlotSeries {
                seconds: run_zone.seconds,
                raw_at: run_zone.at.clone(),
                raw_ms: run_zone.ms.clone(),
                points,
                limited: run_zone.limited.clone(),
            });
        }
        zones.push(PlotZone { label, index, from: offset, to: offset + width, series });
        offset += width;
    }
    if offset <= 0.0 {
        return Err("The flights have no usable frame times.".to_string());
    }
    let y_top = if all_ms.is_empty() {
        33.3
    } else {
        all_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p99_index = ((all_ms.len() as f64 * 0.99).ceil() as usize).saturating_sub(1).min(all_ms.len() - 1);
        let p99 = all_ms[p99_index].max(1.0);
        let slowest = *all_ms.last().unwrap_or(&p99);
        let top = if slowest <= p99 * 2.3 { slowest * 1.05 } else { p99 * 2.05 };
        top.max(16.7).min(4000.0)
    };
    Ok(PlotModel {
        zones,
        total: offset,
        y_top,
        paired,
        runs: requests.iter().map(|r| PlotRun { letter: r.letter, name: r.name.clone() }).collect(),
        omitted_zones,
    })
}

fn nearest_index(values: &[f64], target: f64) -> Option<usize> {
    if values.is_empty() {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = values.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if values[mid] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let candidates = [lo.saturating_sub(1), lo.min(values.len() - 1)];
    candidates.into_iter().min_by(|a, b| {
        (values[*a] - target).abs().partial_cmp(&(values[*b] - target).abs()).unwrap_or(std::cmp::Ordering::Equal)
    })
}

fn tooltip_text(model: &PlotModel, point: &PlotPoint) -> String {
    let Some(zone) = model
        .zones
        .iter()
        .find(|zone| point.x <= zone.to)
        .or_else(|| model.zones.last())
    else {
        return String::new();
    };
    let span = (zone.to - zone.from).max(1e-9);
    let fraction = ((point.x - zone.from) / span).clamp(0.0, 1.0);
    let mut lines = vec![zone.label.clone()];
    if model.paired {
        lines.push(format!("{:.1}% of zone", fraction * 100.0));
    } else if let Some(series) = zone.series.first() {
        lines.push(format!("{:.2} s · {:.1}% of zone", fraction * series.seconds, fraction * 100.0));
    }
    let mut times = Vec::new();
    for (run, series) in model.runs.iter().zip(zone.series.iter()) {
        let local_at = fraction * series.seconds;
        let Some(idx) = nearest_index(&series.raw_at, local_at) else { continue; };
        let ms = series.raw_ms.get(idx).copied().unwrap_or(0.0);
        times.push(ms);
        let fps = if ms > 0.001 { 1000.0 / ms } else { 0.0 };
        if model.paired {
            lines.push(format!("{}: {:.2} ms · {:.1} FPS", run.letter, ms, fps));
        } else {
            lines.push(format!("{:.2} ms · {:.1} FPS", ms, fps));
        }
    }
    if model.paired && times.len() == 2 {
        let a = times[0];
        let b = times[1];
        let apart = b - a;
        let sign = if apart > 0.0 { "+" } else { "" };
        let pct = if a > 0.001 { apart / a * 100.0 } else { 0.0 };
        lines.push(format!("B vs A: {sign}{apart:.2} ms ({sign}{pct:.1}%)"));
    }
    lines.join("\n")
}

fn truncate_label(label: &str, max_chars: usize) -> String {
    if label.chars().count() <= max_chars {
        label.to_string()
    } else {
        let take = max_chars.saturating_sub(1);
        format!("{}…", label.chars().take(take).collect::<String>())
    }
}

/// Draws the title, zone pills, overlay legend, interactive plot and limited-share panel.
pub fn frame_chart_panel(
    ui: &mut Ui,
    p: &Palette,
    store: &mut FrameStore,
    key: &str,
    requests: &[ChartRequest],
    zoom_zone: &mut Option<i64>,
) {
    ui.horizontal(|ui| {
        heading(ui, p, "Frame times", 14.0);
        ui.add_space(6.0);
        muted(
            ui,
            p,
            if requests.len() > 1 {
                "Zone-aligned A/B overlay. Lower is better."
            } else {
                "Every frame of the measured flight, zone by zone. Lower is better."
            },
            12.0,
        );
    });
    ui.add_space(2.0);

    let pass = ui.ctx().cumulative_pass_nr();
    let mut loading = false;
    let mut failed = None;
    let mut gpu_limited_from_pct = None;
    for (idx, request) in requests.iter().enumerate() {
        match store.poll_or_spawn(&request.dir, pass, ui.ctx()) {
            FrameLoad::Loading => loading = true,
            FrameLoad::Ready(payload) => {
                if !payload.ok && failed.is_none() {
                    let prefix = if requests.len() > 1 { format!("{}: ", request.letter) } else { String::new() };
                    failed = Some(format!("{prefix}{}", payload.message));
                }
                if idx == 0 {
                    gpu_limited_from_pct = Some(payload.gpu_limited_from_pct);
                }
            }
        }
    }
    if loading {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        ui.horizontal(|ui| {
            ui.spinner();
            muted(ui, p, "Loading frame times...", 12.5);
        });
        return;
    }
    if let Some(message) = failed {
        muted(ui, p, &message, 12.5);
        return;
    }
    let Some(gpu_limited_from_pct) = gpu_limited_from_pct else { return };
    let model = match store.model(key, requests) {
        Ok(model) => model,
        Err(message) => {
            muted(ui, p, &message, 12.5);
            return;
        }
    };
    if model.omitted_zones > 0 {
        muted(
            ui,
            p,
            &format!("Only the zones both flights recorded are shown ({} omitted). Lower is better.", model.omitted_zones),
            12.0,
        );
        ui.add_space(2.0);
    }

    // Zone pills. `None` means the whole flight.
    if *zoom_zone == Some(i64::MIN) {
        *zoom_zone = None;
    }
    if let Some(zone) = *zoom_zone {
        if !model.zones.iter().any(|item| item.index == zone) {
            *zoom_zone = None;
        }
    }
    ui.horizontal_wrapped(|ui| {
        if mini_toggle(ui, p, "Whole flight", zoom_zone.is_none(), true).clicked() {
            *zoom_zone = None;
        }
        for zone in &model.zones {
            let active = *zoom_zone == Some(zone.index);
            if mini_toggle(ui, p, &truncate_label(&zone.label, 30), active, true).clicked() {
                *zoom_zone = if active { None } else { Some(zone.index) };
            }
        }
    });

    if model.paired {
        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            for (run, color) in model.runs.iter().zip([p.frames_a, p.frames_b]) {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 10.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, egui::CornerRadius::same(3), color);
                ui.add(
                    Label::new(RichText::new(format!("{} · {}", run.letter, run.name)).size(12.0).color(p.muted))
                        .selectable(false),
                );
                ui.add_space(8.0);
            }
        });
    }
    ui.add_space(5.0);

    let (x_min, x_max) = match *zoom_zone {
        Some(index) => model
            .zones
            .iter()
            .find(|zone| zone.index == index)
            .map(|zone| (zone.from, zone.to))
            .unwrap_or((0.0, model.total)),
        None => (0.0, model.total),
    };
    let zoom_key = zoom_zone.unwrap_or(i64::MIN);
    let plot_source = (key.to_string(), "frame_plot", zoom_key);
    let model: &PlotModel = &model;
    let tooltip_model = model;
    let y_top = model.y_top;
    let mut add_limited = None;

    ui.scope(|ui| {
        ui.visuals_mut().extreme_bg_color = p.plot_bg;
        ui.visuals_mut().override_text_color = Some(p.muted);
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        Plot::new(plot_source)
            .height(255.0)
            .allow_zoom(true)
            .allow_drag(true)
            .allow_scroll(true)
            .allow_boxed_zoom(true)
            .allow_double_click_reset(true)
            .show_background(true)
            .show_x(true)
            .show_y(true)
            .show_grid([true, true])
            .grid_spacing(egui::Rangef::new(36.0, 170.0))
            .cursor_color(with_alpha(p.text, 128))
            .default_x_bounds(x_min, x_max)
            .default_y_bounds(0.0, y_top)
            .y_axis_min_width(48.0)
            .x_axis_formatter(|mark, _range| {
                let step = mark.step_size.abs();
                if step >= 1.0 {
                    format!("{:.0}", mark.value)
                } else if step >= 0.1 {
                    format!("{:.1}", mark.value)
                } else {
                    format!("{:.2}", mark.value)
                }
            })
            .y_axis_formatter(|mark, _range| {
                if mark.value >= 100.0 {
                    format!("{:.0}", mark.value)
                } else {
                    format!("{:.1}", mark.value)
                }
            })
            .label_formatter(move |_name, point| tooltip_text(tooltip_model, point))
            .show(ui, |plot_ui| {
                for (ordinal, zone) in model.zones.iter().enumerate() {
                    if ordinal % 2 == 0 {
                        let band = vec![
                            [zone.from, 0.0],
                            [zone.to, 0.0],
                            [zone.to, y_top],
                            [zone.from, y_top],
                        ];
                        plot_ui.polygon(
                            Polygon::new(format!("band-{}-{}", zone.index, ordinal), PlotPoints::new(band))
                                .fill_color(p.frames_band)
                                .stroke(Stroke::NONE)
                                .allow_hover(false),
                        );
                    }
                    let label_zone = truncate_label(&zone.label, 34);
                    plot_ui.text(
                        Text::new(
                            format!("zone-label-{}", zone.index),
                            PlotPoint::new(zone.from + (zone.to - zone.from) * 0.012, y_top * 0.965),
                            RichText::new(label_zone).size(11.0).color(p.muted),
                        )
                        .anchor(egui::Align2::LEFT_TOP)
                        .allow_hover(false),
                    );
                }
                // Zone boundaries.
                for (ordinal, zone) in model.zones.iter().enumerate() {
                    let edges: Vec<f64> = if ordinal + 1 == model.zones.len() {
                        vec![zone.from, zone.to]
                    } else {
                        vec![zone.from]
                    };
                    for edge in edges {
                        plot_ui.vline(
                            VLine::new(format!("edge-{}-{ordinal}", edge), edge)
                                .color(with_alpha(p.muted, 70))
                                .width(1.0_f32)
                                .allow_hover(false),
                        );
                    }
                }
                // A couple of quiet frame-rate guide lines when they fit the scale.
                for fps in [60.0_f64, 30.0_f64] {
                    let ms = 1000.0 / fps;
                    if ms < y_top * 0.92 && ms > y_top * 0.06 {
                        plot_ui.hline(
                            HLine::new(format!("fps-{fps:.0}"), ms)
                                .color(with_alpha(p.frames_grid, 110))
                                .width(1.0_f32)
                                .allow_hover(false),
                        );
                    }
                }
                for (run_index, run) in model.runs.iter().enumerate() {
                    let color = if run_index == 0 { p.frames_a } else { p.frames_b };
                    for zone in &model.zones {
                        let Some(series) = zone.series.get(run_index) else { continue; };
                        if series.points.is_empty() {
                            continue;
                        }
                        let name = format!("{}-zone-{}-run-{}", run.letter, zone.index, run_index);
                        plot_ui.line(
                            Line::new(name, PlotPoints::new(series.points.clone()))
                                .color(color)
                                .width(1.15_f32)
                                .allow_hover(true),
                        );
                    }
                }
                add_limited = Some(model);
            });
    });

    if let Some(model) = add_limited {
        ui.add_space(8.0);
        limited_panel(ui, p, model, gpu_limited_from_pct);
    }
}

fn limited_panel(ui: &mut Ui, p: &Palette, model: &PlotModel, gpu_from_pct: f64) {
    let all: Vec<Option<Limited>> = model.zones.iter().flat_map(|zone| zone.series.iter().map(|s| s.limited.clone())).collect();
    let any = all.iter().any(|item| item.is_some());
    let capped = all.iter().flatten().any(|item| item.cap_pct > 0.0);
    section_label(ui, p, "WHAT LIMITED THE FRAME RATE");
    if !any {
        muted(
            ui,
            p,
            if model.paired {
                "GPU timing unavailable: these flights did not record how long the GPU worked on each frame."
            } else {
                "GPU timing unavailable: this flight did not record how long the GPU worked on each frame."
            },
            12.0,
        );
        return;
    }
    let gpu_color = p.frames_a;
    let cap_color = p.amber;
    let cpu_color = p.violet;
    ui.horizontal_wrapped(|ui| {
        let key = |ui: &mut Ui, color: egui::Color32, text: &str| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 3.5, color);
            ui.add(Label::new(RichText::new(text).size(11.0).color(p.muted)).selectable(false));
            ui.add_space(4.0);
        };
        key(ui, gpu_color, "GPU-limited");
        if capped {
            key(ui, cap_color, "Frame rate cap");
        }
        key(ui, cpu_color, "CPU-limited");
    });
    ui.add_space(4.0);

    for zone in &model.zones {
        ui.add(Label::new(RichText::new(&zone.label).size(12.5).color(p.text)).selectable(false));
        for (run, series) in model.runs.iter().zip(zone.series.iter()) {
            let Some(limited) = &series.limited else {
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    muted(ui, p, "GPU timing unavailable", 11.5);
                });
                continue;
            };
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                if model.paired {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    let color = if run.letter == "A" { p.frames_a } else { p.frames_b };
                    ui.painter().rect_filled(rect, egui::CornerRadius::same(4), with_alpha(color, 46));
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, run.letter, egui::FontId::proportional(10.5), color);
                }
                let bar_width = (ui.available_width() - 255.0).clamp(130.0, 460.0);
                let mut shares = vec![
                    (limited.gpu_pct as f32, gpu_color),
                    (limited.cap_pct as f32, cap_color),
                    (limited.cpu_pct as f32, cpu_color),
                ];
                shares.retain(|(pct, _)| *pct > 0.0);
                share_bar(ui, p, bar_width, 10.0, &shares);
                let mut parts = vec![format!("GPU {:.1}%", limited.gpu_pct)];
                if limited.cap_pct > 0.0 {
                    parts.push(format!("Cap {:.1}%", limited.cap_pct));
                }
                parts.push(format!("CPU {:.1}%", limited.cpu_pct));
                ui.add(
                    Label::new(RichText::new(parts.join(" · ")).size(11.5).monospace().color(p.muted))
                        .selectable(false),
                )
                .on_hover_text(if limited.unmeasured > 0 {
                    format!("{} frames without GPU time are left out.", limited.unmeasured)
                } else {
                    "Share of the zone's time.".to_string()
                });
            });
        }
        ui.add_space(4.0);
    }
    let mut hint = format!(
        "Share of each zone's time. GPU-limited: the GPU was busy for at least {:.0}% of the time around a frame. CPU-limited: it waited for the game, the driver or the processor.",
        gpu_from_pct
    );
    if capped {
        hint.push_str(" Frame rate cap: neither was slow; the flight's cap held the frame rate.");
    }
    hint.push_str(" For information only, it changes no score.");
    muted(ui, p, &hint, 11.5);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_frame_rate_of_each_second_goes_on_over_the_zones() {
        let zone = |seconds: f64, at: &[f64]| json!({"index": 1, "seconds": seconds, "at": at, "ms": vec![10.0; at.len()]});
        // Nothing in the second second: the picture stood still.
        let flight = json!({"ok": true, "zones": [zone(3.0, &[0.0, 0.5, 2.0, 2.2, 2.9]), zone(1.6, &[0.1, 1.0, 1.1, 1.5])]});
        assert_eq!(fps_by_second(&flight), json!([[0.5, 2.0], [1.5, 0.0], [2.5, 3.0], [3.5, 1.0], [4.3, 5.0]]));
        assert_eq!(fps_by_second(&json!({"ok": false})), json!([]));
    }

    #[test]
    fn a_chart_is_made_once_for_the_same_flights() {
        let mut store = FrameStore::default();
        let zones = json!({"ok": true, "zones": [{"index": 0, "seconds": 1.0, "at": [0.0, 0.5], "ms": [500.0, 500.0]}]});
        for dir in ["a", "b"] {
            assert!(store.get_with(dir, 1, |_| zones.clone()).ok);
        }
        let of = |dir: &str| [ChartRequest { name: dir.into(), letter: "A", dir: dir.into(), passes: vec![] }];
        let first = store.model("chart", &of("a")).unwrap();
        assert!(Rc::ptr_eq(&first, &store.model("chart", &of("a")).unwrap()));
        let other = store.model("chart", &of("b")).unwrap();
        assert!(!Rc::ptr_eq(&first, &other) && other.runs[0].name == "b");
        assert!(!Rc::ptr_eq(&first, &store.model("chart", &of("a")).unwrap()));
    }

    #[test]
    fn a_failed_read_is_tried_again_when_the_graph_is_opened_again() {
        let reads = std::cell::Cell::new(0);
        let mut store = FrameStore::default();
        let mut ok_at = |pass: u64, answer: Value| {
            store.get_with("flight", pass, |_| {
                reads.set(reads.get() + 1);
                answer
            }).ok
        };
        let failed = || json!({"ok": false, "message": "locked"});
        let read = || json!({"ok": true, "zones": []});
        // Open for three passes, twice in one of them: one read, although the file could be read by now.
        assert!(!ok_at(7, failed()));
        assert!(!ok_at(8, read()));
        assert!(!ok_at(8, read()));
        assert!(!ok_at(9, read()));
        assert_eq!(reads.get(), 1);
        // Closed in pass 10. The next opening fails too, the one after it does not.
        assert!(!ok_at(11, failed()));
        assert!(!ok_at(12, read()));
        assert_eq!(reads.get(), 2);
        assert!(ok_at(20, read()));
        assert_eq!(reads.get(), 3);
        // A graph that was read stays for the session.
        assert!(ok_at(21, failed()));
        assert!(ok_at(90, failed()));
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn poll_or_spawn_loads_once_without_blocking_and_transitions_to_ready() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::{Duration, Instant};

        let mut store = FrameStore::default();
        let reads = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let reads_worker = Arc::clone(&reads);
        assert!(matches!(
            store.poll_or_spawn_with(
                "flight",
                1,
                move |_| {
                    reads_worker.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    json!({"ok": true, "zones": [{"index": 0, "seconds": 1.0, "at": [0.0], "ms": [16.6]}]})
                },
                move || {
                    let _ = done_tx.send(());
                }
            ),
            FrameLoad::Loading
        ));
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Polling again while the worker is in flight must not spawn a second thread.
        let reads_second = Arc::clone(&reads);
        assert!(matches!(
            store.poll_or_spawn_with(
                "flight",
                2,
                move |_| {
                    reads_second.fetch_add(1, Ordering::SeqCst);
                    json!({"ok": true, "zones": []})
                },
                || {}
            ),
            FrameLoad::Loading
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let ready = loop {
            match store.poll_or_spawn_with("flight", 3, |_| panic!("must not respawn"), || {}) {
                FrameLoad::Ready(payload) => break payload.clone(),
                FrameLoad::Loading if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                FrameLoad::Loading => panic!("timed out waiting for FrameLoad::Ready"),
            }
        };
        assert!(ready.ok);
        assert_eq!(ready.zones.len(), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn poll_or_spawn_retries_failed_load_only_when_reopened() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::{Duration, Instant};

        fn wait_ready(
            store: &mut FrameStore,
            dir: &str,
            pass: u64,
            answer: Value,
            reads: &Arc<AtomicUsize>,
        ) -> FramePayload {
            let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
            let reads_worker = Arc::clone(reads);
            match store.poll_or_spawn_with(
                dir,
                pass,
                move |_| {
                    reads_worker.fetch_add(1, Ordering::SeqCst);
                    answer
                },
                move || {
                    let _ = done_tx.send(());
                },
            ) {
                FrameLoad::Ready(payload) => return payload.clone(),
                FrameLoad::Loading => {}
            }
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match store.poll_or_spawn_with(dir, pass, |_| panic!("must not respawn"), || {}) {
                    FrameLoad::Ready(payload) => return payload.clone(),
                    FrameLoad::Loading if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    FrameLoad::Loading => panic!("timed out waiting for FrameLoad::Ready"),
                }
            }
        }

        let mut store = FrameStore::default();
        let reads = Arc::new(AtomicUsize::new(0));
        let failed = json!({"ok": false, "message": "locked"});
        let ok = json!({"ok": true, "zones": []});

        let first = wait_ready(&mut store, "flight", 7, failed, &reads);
        assert!(!first.ok && first.message == "locked");
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Consecutive pass stays cached as failed.
        let cached = wait_ready(&mut store, "flight", 8, ok.clone(), &reads);
        assert!(!cached.ok);
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Gap of more than one pass triggers a fresh async retry.
        let retried = wait_ready(&mut store, "flight", 10, ok, &reads);
        assert!(retried.ok);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn poll_or_spawn_handles_disconnected_worker() {
        let mut store = FrameStore::default();
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        store.pending.insert("flight".to_string(), rx);
        match store.poll_or_spawn_with("flight", 5, |_| panic!("must not spawn"), || {}) {
            FrameLoad::Ready(payload) => assert!(!payload.ok),
            FrameLoad::Loading => panic!("disconnected worker should finish as failed payload"),
        }
        assert!(!store.pending.contains_key("flight"));
        assert_eq!(store.failed.get("flight"), Some(&5));
    }
}
