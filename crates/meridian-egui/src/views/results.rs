//! Results view: spacious run rows, native frame-time chart, zone-aligned A/B overlay
//! and CPU/GPU-limited share bars.
use crate::app::{MeridianApp, ResultsState, ResultsTab};
use crate::data::{
    arr, badge_tone, bool_at, compare_blockers, first_text, flight_id, flight_name, fps_text,
    is_finished_flight, num, obj, outcome_label, outcome_info, outcome_tone, s, short_date, zone_label,
};
use crate::frames::{frame_chart_panel, ChartRequest, FrameStore};
use crate::theme::{mix, with_alpha, Palette, Tone};
use crate::widgets::{self, cell, mini_toggle, ButtonKind};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Label, Layout, Margin, RichText, Sense,
    TextEdit, Ui, Vec2,
};
use meridian_lib::egui_bridge as bridge;
use serde_json::Value;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The worker that takes in a ZIP. egui keeps it, so leaving the page does not lose its answer.
type ImportJob = Arc<Mutex<Receiver<Result<(Value, String), String>>>>;

fn import_job_id() -> egui::Id {
    egui::Id::new("results_import_job")
}

struct ResultsUi {
    tab: ResultsTab,
    open_flight: Option<String>,
    open_run: Option<String>,
    failed_open: Option<String>,
    compare_a: Option<String>,
    compare_b: Option<String>,
    search: String,
    show_incomplete: bool,
    zoom_zone: Option<i64>,
}

impl MeridianApp {
    pub(crate) fn view_results(&mut self, ui: &mut Ui) {
        let importing = self.poll_results_import(ui.ctx());
        let (mut import, mut export) = (false, false);
        let p = self.palette.clone();
        // Taken for as long as the page is drawn, not copied in each frame: there can be hundreds.
        let taken = self.snapshot["freecam"]["history"].as_array_mut().map(std::mem::take);
        let had_history = taken.is_some();
        let flights: Vec<(String, Value)> = taken
            .unwrap_or_default()
            .into_iter()
            .map(|flight| (flight_id(&flight), flight))
            .collect();
        let runs = sorted_runs(arr(obj(&self.snapshot, "results"), "runs"));
        let failed = arr(&self.snapshot, "failedRuns").to_vec();
        let mut frames = std::mem::take(&mut self.frames);
        let mut st = ResultsUi {
            tab: self.results.tab,
            open_flight: self.results.open_flight.clone(),
            open_run: self.results.open_run.clone(),
            failed_open: self.results.failed_open.clone(),
            compare_a: self.results.compare_a.clone(),
            compare_b: self.results.compare_b.clone(),
            search: self.results.search.clone(),
            show_incomplete: self.results.show_incomplete,
            zoom_zone: self.results.zoom_zone,
        };

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if widgets::segment_button(ui, &p, "Freecam", Some(flights.len()), st.tab == ResultsTab::Freecam, true).clicked() && st.tab != ResultsTab::Freecam {
                st.tab = ResultsTab::Freecam;
                st.zoom_zone = None;
                st.search.clear();
            }
            if widgets::segment_button(ui, &p, "Activity Kit", Some(runs.len() + failed.len()), st.tab == ResultsTab::Activity, true).clicked() && st.tab != ResultsTab::Activity {
                st.tab = ResultsTab::Activity;
                st.zoom_zone = None;
                st.search.clear();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let any = !(flights.is_empty() && runs.is_empty() && failed.is_empty());
                export = widgets::small_button(ui, &p, "Export CSV", ButtonKind::Secondary, any)
                    .on_hover_text("Save all flights and runs as a table for a spreadsheet")
                    .on_disabled_hover_text("There are no results to export.")
                    .clicked();
                import = widgets::small_button(ui, &p, if importing { "Importing..." } else { "Import ZIP" }, ButtonKind::Secondary, !importing)
                    .on_hover_text("Add the results ZIP of somebody else. It is checked first and marked as imported")
                    .clicked();
            });
        });
        ui.add_space(4.0);

        match st.tab {
            ResultsTab::Freecam => self.freecam_results(ui, &p, &flights, &mut st, &mut frames),
            ResultsTab::Activity => activity_results(ui, &p, &runs, &failed, &mut st),
        }

        self.results = ResultsState {
            tab: st.tab,
            open_flight: st.open_flight,
            open_run: st.open_run,
            failed_open: st.failed_open,
            compare_a: st.compare_a,
            compare_b: st.compare_b,
            search: st.search,
            show_incomplete: st.show_incomplete,
            zoom_zone: st.zoom_zone,
        };
        self.frames = frames;
        if had_history {
            self.snapshot["freecam"]["history"] = flights.into_iter().map(|(_, flight)| flight).collect();
        }
        if export {
            self.export_results_csv();
        }
        if import {
            self.start_results_import(ui.ctx());
        }
    }

    fn export_results_csv(&mut self) {
        let Some(file) = rfd::FileDialog::new().set_title("Export results").set_file_name("results.csv").add_filter("CSV", &["csv"]).save_file() else {
            return;
        };
        match bridge::save_results_csv(&self.snapshot, &file) {
            Ok(message) => self.set_notice(message, Tone::Green),
            Err(message) => self.set_notice(message, Tone::Red),
        }
    }

    fn start_results_import(&mut self, ctx: &egui::Context) {
        let Some(file) = rfd::FileDialog::new().set_title("Import results ZIP").add_filter("Results ZIP", &["zip"]).pick_file() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(bridge::import_results(&file.to_string_lossy()));
        });
        let job: ImportJob = Arc::new(Mutex::new(rx));
        ctx.data_mut(|data| data.insert_temp(import_job_id(), job));
        ctx.request_repaint_after(Duration::from_millis(150));
    }

    /// Takes the answer of the worker. Returns whether it still works.
    fn poll_results_import(&mut self, ctx: &egui::Context) -> bool {
        let Some(job) = ctx.data(|data| data.get_temp::<ImportJob>(import_job_id())) else { return false; };
        let answer = match job.lock().unwrap_or_else(|broken| broken.into_inner()).try_recv() {
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(150));
                return true;
            }
            Ok(answer) => answer,
            Err(TryRecvError::Disconnected) => Err("The import stopped unexpectedly.".to_string()),
        };
        ctx.data_mut(|data| data.remove::<ImportJob>(import_job_id()));
        match answer {
            Ok((snapshot, message)) => {
                super::builds::install_snapshot(self, ctx, snapshot);
                self.set_notice(message, Tone::Green);
            }
            Err(message) => self.set_notice(message, Tone::Red),
        }
        false
    }

    fn freecam_results(
        &mut self,
        ui: &mut Ui,
        p: &Palette,
        flights: &[(String, Value)],
        st: &mut ResultsUi,
        frames: &mut FrameStore,
    ) {
        let needle = st.search.trim().to_ascii_lowercase();
        let no_result_count = flights.iter().filter(|(_, flight)| !is_finished_flight(flight)).count();
        filter_bar(ui, p, &mut st.search, &mut st.show_incomplete, no_result_count, "Search flights");
        ui.add_space(8.0);

        // Reference the compare slots, pruning ids that are no longer finished flights.
        if let Some(a) = st.compare_a.clone() {
            if !flights.iter().any(|(id, flight)| id == &a && is_finished_flight(flight)) {
                st.compare_a = None;
                if st.compare_b.as_deref() == Some(a.as_str()) {
                    st.compare_b = None;
                }
            }
        }
        if let Some(b) = st.compare_b.clone() {
            if !flights.iter().any(|(id, flight)| id == &b && is_finished_flight(flight)) {
                st.compare_b = None;
            }
        }
        if st.compare_a.is_some() && st.compare_a == st.compare_b {
            st.compare_b = None;
        }

        compare_bar(ui, p, flights, st);
        ui.add_space(8.0);

        // Zone-aligned A/B overlay once both slots hold a completed flight.
        let id_a_opt = st.compare_a.clone();
        let id_b_opt = st.compare_b.clone();
        let pair = id_a_opt.as_deref().and_then(|a_id| {
            let a = flights.iter().find(|(fid, _)| fid == a_id)?;
            let b_id = id_b_opt.as_deref()?;
            let b = flights.iter().find(|(fid, _)| fid == b_id)?;
            Some((a, b))
        });
        if let Some(((id_a, flight_a), (id_b, flight_b))) = pair {
            let blockers = compare_blockers(flight_a, flight_b);
            widgets::card(ui, p, |ui| {
                if !blockers.is_empty() {
                    overlay_refusal(ui, p, &blockers);
                    return;
                }
                overlay_summary(ui, p, flight_a, flight_b);
                ui.add_space(8.0);
                widgets::divider(ui, p);
                ui.add_space(8.0);
                let requests = vec![
                    chart_request("A", flight_a),
                    chart_request("B", flight_b),
                ];
                let key = format!("overlay:{id_a}|{id_b}");
                frame_chart_panel(ui, p, frames, &key, &requests, &mut st.zoom_zone);
            });
            ui.add_space(10.0);
        }

        let visible: Vec<&(String, Value)> = flights
            .iter()
            .filter(|(id, flight)| {
                let open = st.open_flight.as_deref() == Some(id.as_str());
                let status_ok = st.show_incomplete || is_finished_flight(flight) || open;
                status_ok && matches_flight_search(flight, &needle)
            })
            .collect();
        if visible.is_empty() {
            widgets::card(ui, p, |ui| {
                if flights.is_empty() {
                    widgets::empty_state(ui, p, "No freecam flights yet", "Pick a build and run it with Freecam.");
                } else if no_result_count > 0 && !st.show_incomplete {
                    widgets::empty_state(ui, p, "No completed flights match", "Turn on \"Show without a result\" above to see flights that did not finish.");
                } else {
                    widgets::empty_state(ui, p, "Nothing matches the filter", "Try another build name, console or track.");
                }
            });
            return;
        }

        widgets::card(ui, p, |ui| {
            for (index, (id, flight)) in visible.iter().enumerate() {
                let open = st.open_flight.as_deref() == Some(id.as_str());
                let finished = is_finished_flight(flight);
                let is_a = st.compare_a.as_deref() == Some(id.as_str());
                let is_b = st.compare_b.as_deref() == Some(id.as_str());
                let mut pick: Option<char> = None;
                let row_result = widgets::table_row(ui, p, ("flight_row", id.clone()), 60.0, open, |ui| {
                    let total = ui.available_width();
                    let date_w = (total * 0.14).clamp(104.0, 150.0);
                    let status_w = 178.0;
                    let num_w = 84.0;
                    let pick_w = 66.0;
                    let chev_w = 20.0;
                    let build_w = (total - date_w - status_w - num_w * 2.0 - pick_w - chev_w - 6.0 * ui.spacing().item_spacing.x).max(120.0);

                    cell(ui, build_w, 60.0, |ui| {
                        let name = flight_name(flight);
                        let version = [s(flight, "version"), s(flight, "ref")].into_iter().filter(|v| !v.trim().is_empty()).collect::<Vec<_>>().join(" ");
                        let console = first_text(flight, &["console_label", "console"]);
                        let cap = flight.get("fps_cap").and_then(|v| v.as_f64()).map(|v| format!("cap {v:.0}")).unwrap_or_default();
                        let track = {
                            let group = obj(flight, "track_group");
                            first_text(group, &["label", "key"])
                        };
                        let mut sub = vec![version, console, cap];
                        if !track.is_empty() {
                            sub.push(track);
                        }
                        let sub: Vec<String> = sub.into_iter().filter(|v| !v.trim().is_empty()).collect();
                        widgets::stack(ui, (build_w - 8.0).max(60.0), |ui| {
                            ui.add(Label::new(RichText::new(name).size(14.0).color(p.text)).truncate().selectable(false));
                            ui.add(
                                Label::new(RichText::new(sub.join(" · ")).size(11.5).monospace().color(p.muted))
                                    .truncate()
                                    .selectable(false),
                            );
                        });
                    });
                    cell(ui, date_w, 60.0, |ui| {
                        ui.add(
                            Label::new(RichText::new(date_text(flight)).size(11.5).monospace().color(p.muted))
                                .truncate()
                                .selectable(false),
                        );
                    });
                    cell(ui, status_w, 60.0, |ui| {
                        let (label, tone) = flight_status(flight);
                        widgets::status_badge(ui, p, &label, tone, true);
                    });
                    cell(ui, pick_w, 60.0, |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if mini_toggle(ui, p, "A", is_a, finished).on_hover_text("Use as side A of the overlay")
                            .on_disabled_hover_text("Only completed flights can be compared.").clicked() {
                            pick = Some('A');
                        }
                        if mini_toggle(ui, p, "B", is_b, finished).on_hover_text("Use as side B of the overlay")
                            .on_disabled_hover_text("Only completed flights can be compared.").clicked() {
                            pick = Some('B');
                        }
                    });
                    right_stat(ui, p, num_w, 60.0, "AVG FPS", &fps_text(num(report_of(flight), "fps")));
                    right_stat(ui, p, num_w, 60.0, "1% LOW", &fps_text(num(report_of(flight), "low_1pct_fps")));
                    cell(ui, chev_w, 60.0, |ui| {
                        widgets::chevron(ui, p, open);
                    });
                });

                if let Some(side) = pick {
                    st.zoom_zone = None;
                    match side {
                        'A' => {
                            if st.compare_a.as_deref() == Some(id.as_str()) {
                                st.compare_a = None;
                            } else {
                                if st.compare_b.as_deref() == Some(id.as_str()) {
                                    st.compare_b = None;
                                }
                                st.compare_a = Some(id.clone());
                            }
                        }
                        'B' => {
                            if st.compare_b.as_deref() == Some(id.as_str()) {
                                st.compare_b = None;
                            } else {
                                if st.compare_a.as_deref() == Some(id.as_str()) {
                                    st.compare_a = None;
                                }
                                st.compare_b = Some(id.clone());
                            }
                        }
                        _ => {}
                    }
                } else if row_result.0.clicked() {
                    if open {
                        st.open_flight = None;
                    } else {
                        st.open_flight = Some(id.clone());
                        st.zoom_zone = None;
                    }
                }
                // Recompute open after a click above.
                let open_now = st.open_flight.as_deref() == Some(id.as_str());
                if open_now {
                    ui.add_space(5.0);
                    Frame::new()
                        .fill(p.card_inset)
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            let width = ui.available_width();
                            ui.set_min_width(width);
                            flight_detail(ui, p, frames, flight, id, &mut st.zoom_zone);
                        });
                    ui.add_space(5.0);
                }
                if index + 1 < visible.len() {
                    widgets::divider(ui, p);
                }
            }
        });
    }
}

fn filter_bar(
    ui: &mut Ui,
    p: &Palette,
    search: &mut String,
    show_incomplete: &mut bool,
    no_result_count: usize,
    placeholder: &str,
) {
    ui.horizontal(|ui| {
        ui.add(
            TextEdit::singleline(search)
                .hint_text(widgets::hint(p, placeholder))
                .desired_width(300.0)
                .margin(Margin::symmetric(9, 6)),
        );
        if no_result_count > 0 {
            ui.add_space(6.0);
            let mut checked = *show_incomplete;
            let label = if no_result_count == 1 {
                "Show 1 without a result".to_string()
            } else {
                format!("Show {no_result_count} without a result")
            };
            if ui.checkbox(&mut checked, RichText::new(label).size(12.0).color(p.muted))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .changed()
            {
                *show_incomplete = checked;
            }
        }
    });
}

fn compare_bar(ui: &mut Ui, p: &Palette, flights: &[(String, Value)], st: &mut ResultsUi) {
    let a = st.compare_a.as_deref().and_then(|id| flights.iter().find(|(fid, _)| fid == id));
    let b = st.compare_b.as_deref().and_then(|id| flights.iter().find(|(fid, _)| fid == id));
    widgets::inset(ui, p, |ui| {
        ui.horizontal(|ui| {
            widgets::section_label(ui, p, "A/B OVERLAY");
            ui.add_space(4.0);
            compare_slot(ui, p, "A", p.frames_a, a.map(|(_, f)| f));
            ui.add_space(8.0);
            compare_slot(ui, p, "B", p.frames_b, b.map(|(_, f)| f));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let both = a.is_some() && b.is_some();
                let any = a.is_some() || b.is_some();
                if widgets::small_button(ui, p, "Clear", ButtonKind::Ghost, any)
                    .on_disabled_hover_text("Select a flight to clear.").clicked() {
                    st.compare_a = None;
                    st.compare_b = None;
                    st.zoom_zone = None;
                }
                if widgets::small_button(ui, p, "Swap", ButtonKind::Secondary, both)
                    .on_disabled_hover_text("Select both A and B to swap them.").clicked() {
                    std::mem::swap(&mut st.compare_a, &mut st.compare_b);
                    st.zoom_zone = None;
                }
            });
        });
        if a.is_none() || b.is_none() {
            ui.add_space(3.0);
            widgets::muted(
                ui,
                p,
                "Pick A and B on two completed flights to overlay their frame times zone by zone.",
                11.5,
            );
        }
    });
}

fn compare_slot(ui: &mut Ui, p: &Palette, letter: &str, color: Color32, flight: Option<&Value>) {
    // The slot identifies a series. Only the A/B buttons in the flight rows change it.
    ui.add(Label::new(RichText::new(letter).font(crate::theme::semibold(12.0)).color(color)).selectable(false));
    match flight {
        Some(flight) => {
            let name = flight_name(flight);
            let avg = num(report_of(flight), "fps");
            ui.allocate_ui_with_layout(Vec2::new(178.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    Label::new(RichText::new(format!("{name} · {}", fps_text(avg))).size(12.0).color(p.text))
                        .truncate()
                        .selectable(false),
                )
                .on_hover_text(format!("{name} — {} avg FPS", fps_text(avg)));
            });
        }
        None => {
            widgets::muted(ui, p, "Not selected", 12.0);
        }
    }
}

/// Why A and B may not be compared, in place of the numbers and the curves: the web page leaves out both.
fn overlay_refusal(ui: &mut Ui, p: &Palette, reasons: &[String]) {
    widgets::heading(ui, p, "These two cannot be compared", 14.0);
    ui.add_space(4.0);
    for reason in reasons {
        ui.add(Label::new(RichText::new(reason).size(12.0).color(p.amber)).wrap().selectable(false));
    }
}

fn overlay_summary(ui: &mut Ui, p: &Palette, flight_a: &Value, flight_b: &Value) {
    let report_a = report_of(flight_a);
    let report_b = report_of(flight_b);
    let avg_a = num(report_a, "fps");
    let avg_b = num(report_b, "fps");
    let low_a = num(report_a, "low_1pct_fps");
    let low_b = num(report_b, "low_1pct_fps");
    ui.horizontal_wrapped(|ui| {
        widgets::heading(ui, p, "A/B overlay", 14.0);
        ui.add_space(6.0);
        widgets::muted(ui, p, "Both flights along the same track; each zone is as wide for A as for B.", 12.0);
    });
    ui.add_space(7.0);
    let gap = 8.0;
    let total = ui.available_width();
    let tile_w = ((total - gap * 3.0) / 4.0).max(130.0);
    let sub_a = format!("{} · 1% low {}", flight_name(flight_a), fps_text(low_a));
    let sub_b = format!("{} · 1% low {}", flight_name(flight_b), fps_text(low_b));
    let delta_avg = percent_delta(avg_a, avg_b);
    let (avg_text, avg_tone) = delta_label(delta_avg, false);
    let delta_low = percent_delta(low_a, low_b);
    let (low_text, low_tone) = delta_label(delta_low, false);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        overlay_tile(ui, p, tile_w, "AVERAGE FPS · A", &fps_text(avg_a), &sub_a, None);
        overlay_tile(ui, p, tile_w, "AVERAGE FPS · B", &fps_text(avg_b), &sub_b, None);
        overlay_tile(ui, p, tile_w, "B VS A · AVERAGE", &avg_text, &delta_sentence(delta_avg, "faster", "slower"), avg_tone);
        overlay_tile(ui, p, tile_w, "B VS A · 1% LOW", &low_text, &delta_sentence(delta_low, "higher", "lower"), low_tone);
    });

    let qual_a = obj(flight_a, "quality");
    let qual_b = obj(flight_b, "quality");
    let low01_a = num(qual_a, "low_01pct_fps");
    let low01_b = num(qual_b, "low_01pct_fps");
    let p99_a = num(report_a, "p99_ms");
    let p99_b = num(report_b, "p99_ms");
    let stutter_a = num(qual_a, "stutter_pct");
    let stutter_b = num(qual_b, "stutter_pct");
    let vram_a = num(qual_a, "vram_peak_mb");
    let vram_b = num(qual_b, "vram_peak_mb");
    if [low01_a, low01_b, p99_a, p99_b, stutter_a, stutter_b, vram_a, vram_b].iter().any(Option::is_some) {
        let delta_low01 = percent_delta(low01_a, low01_b);
        let (low01_text, low01_tone) = delta_label(delta_low01, false);
        let delta_p99 = percent_delta(p99_a, p99_b);
        let (p99_text, p99_tone) = delta_label(delta_p99, true);
        let (stutter_text, stutter_sub, stutter_tone) = pp_delta_label(stutter_a, stutter_b);
        let (vram_text, vram_sub, vram_tone) = vram_delta_label(vram_a, vram_b);
        ui.add_space(gap);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            overlay_tile(ui, p, tile_w, "B VS A · 0.1% LOW", &low01_text, &delta_sentence(delta_low01, "higher", "lower"), low01_tone);
            overlay_tile(ui, p, tile_w, "B VS A · P99", &p99_text, &delta_sentence(delta_p99, "higher", "lower"), p99_tone);
            overlay_tile(ui, p, tile_w, "B VS A · STUTTER", &stutter_text, &stutter_sub, stutter_tone);
            overlay_tile(ui, p, tile_w, "B VS A · VRAM PEAK", &vram_text, &vram_sub, vram_tone);
        });
    }

    let zone_rows = zone_ab_rows(flight_a, flight_b);
    if !zone_rows.is_empty() {
        ui.add_space(9.0);
        widgets::section_label(ui, p, "PER-ZONE A/B DELTA");
        ui.add_space(3.0);
        let table_w = ui.available_width();
        let delta_w = 78.0;
        let run_w = (table_w * 0.19).clamp(112.0, 160.0);
        let zone_w = (table_w - run_w * 2.0 - delta_w * 3.0 - 5.0 * ui.spacing().item_spacing.x).max(110.0);
        let tone_color = |tone: Option<Tone>| match tone {
            Some(Tone::Green) => p.green,
            Some(Tone::Red) => p.red,
            _ => p.muted,
        };
        ui.horizontal(|ui| {
            cell(ui, zone_w, 16.0, |ui| { widgets::section_label(ui, p, "ZONE"); });
            cell(ui, run_w, 16.0, |ui| { widgets::section_label(ui, p, "A AVG (1%)"); });
            cell(ui, run_w, 16.0, |ui| { widgets::section_label(ui, p, "B AVG (1%)"); });
            cell(ui, delta_w, 16.0, |ui| { widgets::section_label(ui, p, "AVG Δ"); });
            cell(ui, delta_w, 16.0, |ui| { widgets::section_label(ui, p, "1% LOW Δ"); });
            cell(ui, delta_w, 16.0, |ui| { widgets::section_label(ui, p, "P99 Δ"); });
        });
        for row in &zone_rows {
            let (avg_d_text, avg_d_tone) = delta_label(row.avg_delta_pct, false);
            let (low_d_text, low_d_tone) = delta_label(row.low1_delta_pct, false);
            let (p99_d_text, p99_d_tone) = delta_label(row.p99_delta_pct, true);
            let a_col = format!("{} ({})", fps_text(row.a_avg), fps_text(row.a_low1));
            let b_col = format!("{} ({})", fps_text(row.b_avg), fps_text(row.b_low1));
            ui.horizontal(|ui| {
                cell(ui, zone_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(&row.label).size(11.5).color(p.text)).truncate().selectable(false))
                        .on_hover_text(&row.label);
                });
                cell(ui, run_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(a_col).size(11.5).monospace().color(p.muted)).truncate().selectable(false));
                });
                cell(ui, run_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(b_col).size(11.5).monospace().color(p.muted)).truncate().selectable(false));
                });
                cell(ui, delta_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(avg_d_text).size(11.5).monospace().color(tone_color(avg_d_tone))).selectable(false));
                });
                cell(ui, delta_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(low_d_text).size(11.5).monospace().color(tone_color(low_d_tone))).selectable(false));
                });
                cell(ui, delta_w, 20.0, |ui| {
                    ui.add(Label::new(RichText::new(p99_d_text).size(11.5).monospace().color(tone_color(p99_d_tone))).selectable(false));
                });
            });
        }
    }
}

fn overlay_tile(ui: &mut Ui, p: &Palette, width: f32, label: &str, value: &str, sub: &str, tone: Option<Tone>) {
    Frame::new()
        .fill(p.card_inset)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width((width - 22.0).max(80.0));
            ui.set_max_width((width - 22.0).max(80.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            widgets::section_label(ui, p, label);
            let color = match tone {
                Some(Tone::Green) => p.green,
                Some(Tone::Red) => p.red,
                _ => p.text,
            };
            ui.add(Label::new(RichText::new(value).size(18.0).monospace().color(color)).truncate().selectable(false));
            ui.add(Label::new(RichText::new(sub).size(11.0).color(p.muted)).truncate().selectable(false)).on_hover_text(sub);
        });
}

fn percent_delta(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    let a = a?;
    let b = b?;
    if a <= 0.0 {
        None
    } else {
        Some((b - a) / a * 100.0)
    }
}

fn delta_label(delta: Option<f64>, lower_is_better: bool) -> (String, Option<Tone>) {
    match delta {
        None => ("-".to_string(), None),
        Some(v) => {
            if v.abs() < 0.05 {
                ("0.0%".to_string(), None)
            } else {
                let text = format!("{}{:.1}%", if v > 0.0 { "+" } else { "" }, v);
                let better = if lower_is_better { v < 0.0 } else { v > 0.0 };
                (text, Some(if better { Tone::Green } else { Tone::Red }))
            }
        }
    }
}

fn delta_sentence(delta: Option<f64>, better_word: &str, worse_word: &str) -> String {
    match delta {
        None => "Needs both runs".to_string(),
        Some(v) if v.abs() < 0.05 => "Equal".to_string(),
        Some(v) => format!("{:.1}% {}", v.abs(), if v > 0.0 { better_word } else { worse_word }),
    }
}

fn pp_delta_label(a: Option<f64>, b: Option<f64>) -> (String, String, Option<Tone>) {
    match (a, b) {
        (Some(a), Some(b)) => {
            let diff = b - a;
            if diff.abs() < 0.005 {
                ("0.00 pp".to_string(), format!("{a:.2}% → {b:.2}%"), None)
            } else {
                let sign = if diff > 0.0 { "+" } else { "" };
                let tone = if diff < 0.0 { Tone::Green } else { Tone::Red };
                (format!("{sign}{diff:.2} pp"), format!("{a:.2}% → {b:.2}%"), Some(tone))
            }
        }
        _ => ("-".to_string(), "Needs both runs".to_string(), None),
    }
}

fn vram_delta_label(a_mb: Option<f64>, b_mb: Option<f64>) -> (String, String, Option<Tone>) {
    match (a_mb, b_mb) {
        (Some(a), Some(b)) => {
            let diff = b - a;
            let sub = format!("{:.1} → {:.1} GB", a / 1024.0, b / 1024.0);
            if diff.abs() < 1.0 {
                ("0 MB".to_string(), sub, None)
            } else {
                let sign = if diff > 0.0 { "+" } else { "" };
                let text = if diff.abs() >= 1024.0 {
                    format!("{sign}{:.2} GB", diff / 1024.0)
                } else {
                    format!("{sign}{diff:.0} MB")
                };
                let tone = if diff < 0.0 { Tone::Green } else { Tone::Red };
                (text, sub, Some(tone))
            }
        }
        _ => ("-".to_string(), "Needs both runs".to_string(), None),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ZoneAbRow {
    label: String,
    a_avg: Option<f64>,
    a_low1: Option<f64>,
    b_avg: Option<f64>,
    b_low1: Option<f64>,
    avg_delta_pct: Option<f64>,
    low1_delta_pct: Option<f64>,
    p99_delta_pct: Option<f64>,
}

fn zone_ab_rows(flight_a: &Value, flight_b: &Value) -> Vec<ZoneAbRow> {
    let passes_a = arr(report_of(flight_a), "passes");
    let passes_b = arr(report_of(flight_b), "passes");
    let mut rows = Vec::new();
    for pass_a in passes_a {
        let index_a = num(pass_a, "index").map(|v| v.round() as i64).unwrap_or(0);
        let name_a = s(pass_a, "name");
        let Some(pass_b) = passes_b.iter().find(|pb| {
            num(pb, "index").map(|v| v.round() as i64).unwrap_or(0) == index_a && s(pb, "name") == name_a
        }) else {
            continue;
        };
        let a_avg = num(pass_a, "fps");
        let b_avg = num(pass_b, "fps");
        let a_low1 = num(pass_a, "low_1pct_fps");
        let b_low1 = num(pass_b, "low_1pct_fps");
        let a_p99 = num(pass_a, "p99_ms");
        let b_p99 = num(pass_b, "p99_ms");
        rows.push(ZoneAbRow {
            label: zone_label(index_a, name_a),
            a_avg,
            a_low1,
            b_avg,
            b_low1,
            avg_delta_pct: percent_delta(a_avg, b_avg),
            low1_delta_pct: percent_delta(a_low1, b_low1),
            p99_delta_pct: percent_delta(a_p99, b_p99),
        });
    }
    rows
}

fn format_quality_pacing(quality: &Value) -> Option<String> {
    let mut pieces = Vec::new();
    if let Some(v) = num(quality, "low_01pct_fps") {
        pieces.push(format!("0.1% low {v:.1} FPS"));
    }
    if let Some(v) = num(quality, "p999_ms") {
        pieces.push(format!("P99.9 {v:.2} ms"));
    }
    if let Some(v) = num(quality, "stutter_pct") {
        pieces.push(format!("time in stutters {v:.2}%"));
    }
    let over: Vec<String> = [("over50", "50"), ("over100", "100"), ("over250", "250")]
        .into_iter()
        .filter_map(|(key, ms)| num(quality, key).map(|v| format!(">{ms} ms: {:.0}", v)))
        .collect();
    if !over.is_empty() {
        pieces.push(over.join(" / "));
    }
    (!pieces.is_empty()).then(|| pieces.join(" · "))
}

fn format_quality_hardware(quality: &Value) -> Option<String> {
    let mut pieces = Vec::new();
    if let Some(v) = num(quality, "ram_peak_mb") {
        pieces.push(format!("RAM peak {:.1} GB", v / 1024.0));
    }
    match (num(quality, "vram_peak_mb"), num(quality, "vram_total_mb")) {
        (Some(used), Some(total)) if total > 0.0 => {
            pieces.push(format!("VRAM peak {:.1} / {:.1} GB", used / 1024.0, total / 1024.0));
        }
        (Some(used), _) => pieces.push(format!("VRAM peak {:.1} GB", used / 1024.0)),
        _ => {}
    }
    if let Some(card) = quality.get("graphics_card").filter(|v| v.is_object()) {
        match (num(card, "core_mhz"), num(card, "core_peak_mhz")) {
            (Some(avg), Some(peak)) => pieces.push(format!("GPU core {avg:.0} MHz (peak {peak:.0})")),
            (Some(avg), None) => pieces.push(format!("GPU core {avg:.0} MHz")),
            (None, Some(peak)) => pieces.push(format!("GPU core peak {peak:.0} MHz")),
            _ => {}
        }
        if let Some(mem) = num(card, "memory_mhz") {
            pieces.push(format!("VRAM clock {mem:.0} MHz"));
        }
        match (num(card, "power_w"), num(card, "power_peak_w")) {
            (Some(avg), Some(peak)) => pieces.push(format!("Power {avg:.0} W (peak {peak:.0})")),
            (Some(avg), None) => pieces.push(format!("Power {avg:.0} W")),
            (None, Some(peak)) => pieces.push(format!("Power peak {peak:.0} W")),
            _ => {}
        }
        if let Some(temp) = num(card, "temp_peak_c") {
            pieces.push(format!("Peak temp {temp:.0} °C"));
        }
    }
    (!pieces.is_empty()).then(|| pieces.join(" · "))
}

fn format_slowest_line(quality: &Value) -> Option<String> {
    let items: Vec<String> = arr(quality, "slowest")
        .iter()
        .take(3)
        .filter_map(|item| {
            let zone = num(item, "zone")?.round() as i64;
            let second = num(item, "second")?;
            let ms = num(item, "ms")?;
            Some(format!("Z{zone} @{second:.1}s ({ms:.1} ms)"))
        })
        .collect();
    (!items.is_empty()).then(|| format!("Slowest frames: {}", items.join(", ")))
}

fn format_engine_line(quality: &Value) -> Option<(String, bool)> {
    let engine = quality.get("engine").filter(|v| v.is_object())?;
    let shown = num(engine, "shown")?;
    let made = num(engine, "made")?;
    let ratio = num(engine, "shown_per_made")?;
    let text = format!("Engine frames: {shown:.0} shown / {made:.0} made ({ratio:.3}x)");
    Some((text, ratio >= 1.5))
}

fn format_present_line(quality: &Value) -> Option<(String, bool)> {
    let present = quality.get("present").filter(|v| v.is_object())?;
    let mut parts = Vec::new();
    if let Some(modes_map) = present.get("present_modes").and_then(Value::as_object) {
        let mut modes: Vec<(&str, u64)> = modes_map
            .iter()
            .filter_map(|(k, v)| Some((k.as_str(), v.as_u64()?)))
            .collect();
        modes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        if !modes.is_empty() {
            let summary: Vec<String> = modes.into_iter().take(3).map(|(k, n)| format!("{k} ({n})")).collect();
            parts.push(format!("Present: {}", summary.join(", ")));
        }
    }
    if let Some(dc) = present.get("display_change").filter(|v| v.is_object()) {
        let mut dc_parts = Vec::new();
        if let Some(p95) = num(dc, "p95_ms") {
            dc_parts.push(format!("P95 {p95:.2} ms"));
        }
        if let Some(p99) = num(dc, "p99_ms") {
            dc_parts.push(format!("P99 {p99:.2} ms"));
        }
        if !dc_parts.is_empty() {
            parts.push(format!("Display change {}", dc_parts.join(" / ")));
        }
    }
    let stall = bool_at(present, "stall_detected");
    if let Some(gap) = num(present, "longest_gap_ms").filter(|v| *v > 0.0) {
        parts.push(if stall {
            format!("STALL detected: max gap {gap:.0} ms")
        } else {
            format!("Max present gap {gap:.0} ms")
        });
    } else if stall {
        parts.push("STALL detected".to_string());
    }
    (!parts.is_empty()).then(|| (parts.join(" · "), stall))
}

fn format_rt_line(rt: &Value) -> Option<(String, bool)> {
    if !rt.is_object() {
        return None;
    }
    let windows = num(rt, "rt_windows")?.round() as u64;
    if windows == 0 {
        return None;
    }
    let active = num(rt, "rt_nonzero_windows").unwrap_or(0.0).round() as u64;
    let builds = num(rt, "peak_builds").unwrap_or(0.0).round() as u64;
    let tlas = num(rt, "peak_tlas").unwrap_or(0.0).round() as u64;
    let refused = num(rt, "refused_bad").unwrap_or(0.0).round() as u64;
    let misses = num(rt, "instance_misses_max").unwrap_or(0.0).round() as u64;
    let dropped = num(rt, "dispatches_dropped_not_ready_max").unwrap_or(0.0).round() as u64;
    let skips = num(rt, "not_ready_skips_max").unwrap_or(0.0).round() as u64;
    let eq_zero = rt.get("equivalence_all_zero").and_then(Value::as_bool).unwrap_or(true);
    let warn = !eq_zero || refused > 0 || misses > 0 || dropped > 0 || skips > 0;
    let text = format!(
        "RT (10s): {active}/{windows} active windows · peak builds {builds} · peak TLAS {tlas} · refused {refused} · misses max {misses} · dropped {dropped} · skips {skips}"
    );
    Some((text, warn))
}

fn zone_subdetail(pass: &Value, bg_zone: Option<&Value>) -> (String, Option<(String, bool)>) {
    let mut metrics = Vec::new();
    if let Some(v) = num(pass, "low_1pct_fps") {
        metrics.push(format!("1% {}", fps_text(Some(v))));
    }
    if let Some(v) = num(pass, "p95_ms") {
        metrics.push(format!("P95 {v:.2} ms"));
    }
    if let Some(v) = num(pass, "p99_ms") {
        metrics.push(format!("P99 {v:.2} ms"));
    }
    let bg = bg_zone.and_then(|z| {
        let busy = num(z, "busy_seconds").unwrap_or(0.0);
        if busy > 0.0 {
            Some((format!("bg busy {busy:.0}s"), true))
        } else {
            let cpu = num(z, "cpu_avg_pct");
            let gpu = num(z, "gpu_avg_pct");
            if cpu.is_some() || gpu.is_some() {
                Some((format!("bg CPU {}% GPU {}%", fps_text(cpu), fps_text(gpu)), false))
            } else {
                None
            }
        }
    });
    (metrics.join(" · "), bg)
}

fn report_of(flight: &Value) -> &Value {
    let measured = obj(flight, "measured");
    if measured.is_object() {
        measured
    } else {
        let warmup = obj(flight, "warmup");
        if warmup.is_object() { warmup } else { &Value::Null }
    }
}

fn flight_status(flight: &Value) -> (String, Tone) {
    let measured = obj(flight, "measured");
    let fallback = if bool_at(flight, "cancelled") {
        "Cancelled"
    } else if num(measured, "fps").is_some() {
        if is_finished_flight(flight) || bool_at(flight, "complete") { "Completed" } else { "Incomplete" }
    } else if num(obj(flight, "warmup"), "p95_ms").is_some() {
        "Warm-up only"
    } else {
        "No frame data"
    };
    let label = outcome_label(flight, fallback);
    let tone = outcome_tone(flight, fallback);
    (label, tone)
}

fn date_text(item: &Value) -> String {
    let raw = first_text(item, &["started_utc", "date"]);
    if !raw.is_empty() {
        return short_date(&raw);
    }
    if let Some(timestamp) = num(item, "timestamp") {
        return format_epoch_ms(timestamp);
    }
    "-".to_string()
}

fn format_epoch_ms(ms: f64) -> String {
    // The shared state already usually has a formatted date; this is a quiet fallback.
    let secs = (ms / 1000.0).floor() as i64;
    if secs <= 0 {
        return "-".to_string();
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn matches_flight_search(flight: &Value, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let group = obj(flight, "track_group");
    let fields = [
        first_text(flight, &["build", "slug"]),
        s(flight, "version").to_string(),
        s(flight, "ref").to_string(),
        first_text(flight, &["console_label", "console"]),
        first_text(group, &["label", "key"]),
    ];
    fields.iter().any(|field| field.to_ascii_lowercase().contains(needle))
}

fn matches_run_search(run: &Value, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let fields = [
        first_text(run, &["build", "label"]),
        s(run, "version").to_string(),
        s(run, "commit").to_string(),
        s(run, "profile").to_string(),
        s(run, "kit").to_string(),
    ];
    fields.iter().any(|field| field.to_ascii_lowercase().contains(needle))
}

fn right_stat(ui: &mut Ui, p: &Palette, width: f32, height: f32, label: &str, value: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let anchor = rect.right_center();
    ui.painter().text(anchor - Vec2::new(0.0, 10.0), egui::Align2::RIGHT_CENTER,
        label, FontId::proportional(11.5), p.muted);
    ui.painter().text(anchor + Vec2::new(0.0, 9.0), egui::Align2::RIGHT_CENTER,
        value, FontId::monospace(15.0), p.text);
}

fn passes_of(report: &Value) -> Vec<(i64, String)> {
    arr(report, "passes")
        .iter()
        .filter_map(|pass| {
            let index = num(pass, "index").map(|v| v.round() as i64).unwrap_or(0);
            let name = s(pass, "name").to_string();
            Some((index, name))
        })
        .collect()
}

fn chart_request(letter: &'static str, flight: &Value) -> ChartRequest {
    ChartRequest {
        name: flight_name(flight),
        letter,
        dir: s(flight, "dir").to_string(),
        passes: passes_of(obj(flight, "measured")),
    }
}

fn flight_detail(ui: &mut Ui, p: &Palette, frames: &mut FrameStore, flight: &Value, key: &str, zoom_zone: &mut Option<i64>) {
    let measured = obj(flight, "measured");
    let warmup = obj(flight, "warmup");
    let using_warmup = !measured.is_object();
    let report = report_of(flight);
    let name = flight_name(flight);
    let console = first_text(flight, &["console_label", "console"]);
    let cap = flight.get("fps_cap").and_then(|v| v.as_f64()).map(|v| format!("cap {v:.0}")).unwrap_or_default();
    let track = first_text(obj(flight, "track_group"), &["label", "key"]);
    let date = date_text(flight);
    let hint = [console, cap, track, date].into_iter().filter(|v| !v.trim().is_empty()).collect::<Vec<_>>().join(" · ");
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            widgets::heading(ui, p, &name, 14.0);
            if !hint.is_empty() {
                widgets::muted(ui, p, &hint, 11.5);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (label, tone) = flight_status(flight);
            widgets::status_badge(ui, p, &label, tone, true);
        });
    });
    if let Some((_, _, reason)) = outcome_info(flight) {
        if !reason.is_empty() {
            ui.add_space(3.0);
            ui.add(Label::new(RichText::new(format!("Reason: {reason}")).size(12.0).color(p.amber)).wrap().selectable(false));
        }
    }
    if using_warmup && warmup.is_object() {
        ui.add_space(3.0);
        widgets::muted(ui, p, "These numbers are from the warm-up flight. The measured flight did not run.", 12.0);
    }

    let badges = flight_badges(flight);
    if !badges.is_empty() {
        ui.add_space(5.0);
        ui.horizontal_wrapped(|ui| {
            for (label, tone) in badges {
                widgets::status_badge(ui, p, &label, tone, true);
            }
        });
    }

    ui.add_space(8.0);
    let stats = [
        ("AVERAGE FPS", fps_text(num(report, "fps"))),
        ("1% LOW FPS", fps_text(num(report, "low_1pct_fps"))),
        ("P95", ms_text_local(num(report, "p95_ms"))),
        ("P99", ms_text_local(num(report, "p99_ms"))),
    ];
    stat_tiles(ui, p, &stats);

    if let Some(quality) = flight.get("quality").filter(|v| v.is_object()) {
        let lines = [
            format_quality_pacing(quality).map(|t| (t, false)),
            format_quality_hardware(quality).map(|t| (t, false)),
            format_slowest_line(quality).map(|t| (t, false)),
            format_engine_line(quality),
            format_present_line(quality),
        ];
        for (idx, line) in lines.into_iter().flatten().enumerate() {
            ui.add_space(if idx == 0 { 5.0 } else { 2.0 });
            let color = if line.1 { p.amber } else { p.muted };
            ui.add(Label::new(RichText::new(line.0).size(11.5).color(color)).wrap().selectable(false));
        }
    }

    if let Some(crash) = flight.get("crash").filter(|v| v.is_object()) {
        let summary = s(crash, "summary").trim();
        if !summary.is_empty() {
            ui.add_space(4.0);
            ui.add(
                Label::new(RichText::new(format!("Crash diagnostics: {summary}")).size(11.5).monospace().color(p.amber))
                    .wrap()
                    .selectable(false),
            );
        }
    }

    if let Some((rt_text, rt_warn)) = format_rt_line(obj(obj(flight, "check"), "rt_details")) {
        ui.add_space(3.0);
        let color = if rt_warn { p.amber } else { p.muted };
        ui.add(Label::new(RichText::new(rt_text).size(11.5).monospace().color(color)).wrap().selectable(false));
    }

    // FPS bars by zone.
    let passes = arr(report, "passes");
    let bg_zones = arr(obj(flight, "background"), "zones");
    if !passes.is_empty() {
        ui.add_space(9.0);
        widgets::section_label(ui, p, "AVERAGE FPS BY ZONE");
        ui.add_space(3.0);
        let scale = passes
            .iter()
            .filter_map(|pass| num(pass, "fps"))
            .fold(60.0_f64, f64::max);
        for pass in passes {
            let index = num(pass, "index").unwrap_or(0.0).round() as i64;
            let label = zone_label(index, s(pass, "name"));
            let fps = num(pass, "fps");
            let bg_zone = bg_zones.iter().find(|z| num(z, "index").map(|v| v.round() as i64) == Some(index));
            fps_zone_bar(ui, p, &label, fps, scale);
            let (detail, bg_label) = zone_subdetail(pass, bg_zone);
            if !detail.is_empty() || bg_label.is_some() {
                ui.horizontal(|ui| {
                    ui.add_space(188.0 + ui.spacing().item_spacing.x);
                    if !detail.is_empty() {
                        ui.add(Label::new(RichText::new(detail).size(10.5).monospace().color(p.dim)).selectable(false));
                    }
                    if let Some((text, busy)) = bg_label {
                        let color = if busy { p.amber } else { p.dim };
                        ui.add(Label::new(RichText::new(text).size(10.5).monospace().color(color)).selectable(false));
                    }
                });
            }
        }
    }

    // Native frame-time chart for the measured flight.
    let dir = s(flight, "dir");
    if measured.is_object() && !dir.is_empty() {
        ui.add_space(8.0);
        widgets::divider(ui, p);
        ui.add_space(8.0);
        let requests = vec![chart_request("A", flight)];
        let plot_key = format!("single:{key}");
        frame_chart_panel(ui, p, frames, &plot_key, &requests, zoom_zone);
    } else {
        ui.add_space(8.0);
        widgets::muted(ui, p, "No measured frame data was recorded for this flight.", 12.0);
    }
}

fn ms_text_local(value: Option<f64>) -> String {
    value.map(|v| format!("{v:.2} ms")).unwrap_or_else(|| "-".to_string())
}

fn flight_badges(flight: &Value) -> Vec<(String, Tone)> {
    let mut out = Vec::new();
    let imported = obj(flight, "imported");
    if imported.is_object() {
        let from = s(imported, "from");
        out.push((if from.is_empty() { "Imported".to_string() } else { format!("Imported from {from}") }, Tone::Info));
        let check = s(obj(imported, "check"), "overall");
        if !check.is_empty() {
            out.push((format!("ZIP check: {check}"), badge_tone(check)));
        }
    }
    if let Some(score) = num(flight, "fidelity").or_else(|| {
        flight.get("fidelity").and_then(|f| num(f, "score"))
    }) {
        let tone = if score >= 90.0 { Tone::Green } else if score >= 70.0 { Tone::Amber } else { Tone::Red };
        out.push((format!("Fidelity {score:.0}"), tone));
    }
    let check = obj(flight, "check");
    let gates = obj(check, "gates");
    for key in ["G1", "G2", "G3", "G4", "Item5"] {
        if let Some(gate) = gates.get(key) {
            if gate.is_object() {
                let raw = crate::data::gate_status_label(s(gate, "status"));
                let shown = if raw == "HOLD" && matches!(key, "G2" | "G4" | "Item5") { "MANUAL".to_string() } else { raw };
                let label_key = if key == "Item5" { "G5" } else { key };
                out.push((format!("{label_key}: {shown}"), badge_tone(&shown)));
            }
        }
    }
    let parity = obj(check, "parity");
    let parity_status = s(parity, "status");
    if !parity_status.is_empty() {
        let shown = crate::data::gate_status_label(parity_status);
        out.push((format!("Console settings: {shown}"), badge_tone(&shown)));
    }
    let heap = obj(flight, "nvidia_heap");
    if let Some(mb) = num(heap, "active_mb") {
        let tone = if s(heap, "state") == "active" { Tone::Green } else { Tone::Amber };
        out.push((format!("Shader heap: {:.0} MB", mb), tone));
    }
    let background = obj(flight, "background");
    if background.is_object() {
        let busy = bool_at(background, "busy");
        let cpu = num(background, "cpu_avg_pct");
        let gpu = num(background, "gpu_avg_pct");
        let mut text = "Other programs".to_string();
        if cpu.is_some() || gpu.is_some() {
            text = format!("Other programs: CPU {}%, GPU {}%", fps_text(cpu), fps_text(gpu));
        }
        out.push((text, if busy { Tone::Amber } else { Tone::Green }));
    }
    out
}

fn stat_tiles(ui: &mut Ui, p: &Palette, stats: &[(&str, String)]) {
    if stats.is_empty() {
        return;
    }
    let gap = 8.0;
    let total = ui.available_width();
    let width = ((total - gap * (stats.len().saturating_sub(1)) as f32) / stats.len() as f32).max(96.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (label, value) in stats {
            Frame::new()
                .fill(p.card)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width((width - 22.0).max(70.0));
                    ui.set_max_width((width - 22.0).max(70.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    widgets::section_label(ui, p, label);
                    ui.add(Label::new(RichText::new(value).size(17.0).monospace().color(p.text)).truncate().selectable(false));
                });
        }
    });
}

fn fps_zone_bar(ui: &mut Ui, p: &Palette, label: &str, fps: Option<f64>, scale: f64) {
    ui.horizontal(|ui| {
        let label_w = 188.0;
        cell(ui, label_w, 22.0, |ui| {
            ui.add(Label::new(RichText::new(label).size(12.0).color(p.muted)).truncate().selectable(false)).on_hover_text(label);
        });
        let value_w = 58.0;
        let bar_w = (ui.available_width() - value_w - 8.0).max(80.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 8.0), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(4), p.card);
        if let Some(fps) = fps {
            let fraction = (fps / scale.max(1.0)).clamp(0.0, 1.0) as f32;
            if fraction > 0.001 {
                let filled = egui::Rect::from_min_size(rect.min, Vec2::new((bar_w * fraction).max(3.0), 8.0));
                ui.painter().rect_filled(filled, CornerRadius::same(4), with_alpha(mix(p.accent, p.frames_a, 0.35), 200));
            }
        }
        cell(ui, value_w, 22.0, |ui| {
            ui.add(Label::new(RichText::new(fps_text(fps)).size(12.5).monospace().color(p.text)).selectable(false));
        });
    });
}

fn sorted_runs(runs: &[Value]) -> Vec<Value> {
    let mut indexed: Vec<(usize, Value)> = runs.iter().cloned().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let ta = num(a, "timestamp").unwrap_or(*ia as f64);
        let tb = num(b, "timestamp").unwrap_or(*ib as f64);
        tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
    });
    indexed.into_iter().map(|(_, run)| run).collect()
}

fn has_run_result(run: &Value) -> bool {
    num(run, "avgFps").is_some()
}

fn activity_results(ui: &mut Ui, p: &Palette, runs: &[Value], failed: &[Value], st: &mut ResultsUi) {
    let needle = st.search.trim().to_ascii_lowercase();
    let no_result_count = failed.len() + runs.iter().filter(|run| !has_run_result(run)).count();
    filter_bar(ui, p, &mut st.search, &mut st.show_incomplete, no_result_count, "Search builds");
    ui.add_space(8.0);

    let visible_runs: Vec<(String, &Value)> = runs
        .iter()
        .enumerate()
        .map(|(index, run)| {
            let id = if s(run, "id").is_empty() { format!("run-{index}") } else { s(run, "id").to_string() };
            (id, run)
        })
        .filter(|(id, run)| {
            let open = st.open_run.as_deref() == Some(id.as_str());
            let status_ok = st.show_incomplete || has_run_result(run) || open;
            status_ok && matches_run_search(run, &needle)
        })
        .collect();
    let visible_failed: Vec<(String, &Value)> = if st.show_incomplete {
        failed
            .iter()
            .filter(|row| {
                if needle.is_empty() {
                    return true;
                }
                let fields = [
                    first_text(row, &["build", "name"]),
                    s(row, "reason").to_string(),
                    s(row, "failureKind").to_string(),
                ];
                fields.iter().any(|field| field.to_ascii_lowercase().contains(&needle))
            })
            .map(|row| {
                let name = s(row, "name");
                (if name.is_empty() { format!("failed-{}", first_text(row, &["build"])) } else { name.to_string() }, row)
            })
            .collect()
    } else {
        Vec::new()
    };

    if visible_runs.is_empty() && visible_failed.is_empty() {
        widgets::card(ui, p, |ui| {
            if runs.is_empty() && failed.is_empty() {
                widgets::empty_state(ui, p, "No Activity Kit runs yet", "Pick a build on Benchmarks and run it with the Activity Kit.");
            } else if no_result_count > 0 && !st.show_incomplete {
                widgets::empty_state(ui, p, "No completed runs match", "Turn on \"Show without a result\" to include failed or unreadable runs.");
            } else {
                widgets::empty_state(ui, p, "Nothing matches the filter", "Try another build name, revision or console profile.");
            }
        });
        return;
    }

    widgets::card(ui, p, |ui| {
        let mut wrote_any = false;
        for (index, (id, run)) in visible_runs.iter().enumerate() {
            let open = st.open_run.as_deref() == Some(id.as_str());
            let (label, tone) = run_status(run);
            let saw_result = has_run_result(run);
            let (response, _) = widgets::table_row(ui, p, ("run_row", id.clone()), 60.0, open, |ui| {
                let total = ui.available_width();
                let date_w = (total * 0.15).clamp(112.0, 158.0);
                let status_w = 178.0;
                let num_w = 84.0;
                let chev_w = 20.0;
                let build_w = (total - date_w - status_w - num_w * 2.0 - chev_w - 5.0 * ui.spacing().item_spacing.x).max(130.0);
                cell(ui, build_w, 60.0, |ui| {
                    let name = first_text(run, &["build", "label"]);
                    let name = if name.is_empty() { "Run".to_string() } else { name };
                    let version = run_ref_text(run);
                    let profile = s(run, "profile");
                    let sub: Vec<&str> = [version.as_str(), profile].into_iter().filter(|v| !v.is_empty()).collect();
                    widgets::stack(ui, (build_w - 8.0).max(60.0), |ui| {
                        ui.add(Label::new(RichText::new(name).size(14.0).color(p.text)).truncate().selectable(false));
                        ui.add(Label::new(RichText::new(sub.join(" · ")).size(11.5).monospace().color(p.muted)).truncate().selectable(false));
                    });
                });
                cell(ui, date_w, 60.0, |ui| {
                    ui.add(Label::new(RichText::new(date_text(run)).size(11.5).monospace().color(p.muted)).truncate().selectable(false));
                });
                cell(ui, status_w, 60.0, |ui| {
                    widgets::status_badge(ui, p, &label, tone, true);
                });
                right_stat(ui, p, num_w, 60.0, "AVG FPS", &fps_text(num(run, "avgFps")));
                right_stat(ui, p, num_w, 60.0, "1% LOW", &fps_text(num(run, "low1Fps")));
                cell(ui, chev_w, 60.0, |ui| widgets::chevron(ui, p, open));
            });
            if response.clicked() {
                if open {
                    st.open_run = None;
                } else {
                    st.open_run = Some(id.clone());
                }
            }
            let open_now = st.open_run.as_deref() == Some(id.as_str());
            if open_now {
                ui.add_space(5.0);
                Frame::new()
                    .fill(p.card_inset)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        let width = ui.available_width();
                        ui.set_min_width(width);
                        run_detail(ui, p, run, saw_result);
                    });
                ui.add_space(5.0);
            }
            wrote_any = true;
            if index + 1 < visible_runs.len() || !visible_failed.is_empty() {
                widgets::divider(ui, p);
            }
        }

        for (index, (id, row)) in visible_failed.iter().enumerate() {
            if wrote_any || index > 0 {
                // Divider already drawn between sections where needed; keep rows tidy.
            }
            let open = st.failed_open.as_deref() == Some(id.as_str());
            let (label, tone) = run_status(row);
            let (response, _) = widgets::table_row(ui, p, ("failed_row", id.clone()), 54.0, open, |ui| {
                let total = ui.available_width();
                let date_w = (total * 0.15).clamp(112.0, 158.0);
                let status_w = 178.0;
                let num_w = 84.0;
                let chev_w = 20.0;
                let build_w = (total - date_w - status_w - num_w * 2.0 - chev_w - 5.0 * ui.spacing().item_spacing.x).max(130.0);
                cell(ui, build_w, 54.0, |ui| {
                    let name = first_text(row, &["build", "name"]);
                    let name = if name.is_empty() { "Failed run".to_string() } else { name };
                    let sub = first_text(row, &["failureKind", "reason"]);
                    widgets::stack(ui, (build_w - 8.0).max(60.0), |ui| {
                        ui.add(Label::new(RichText::new(name).size(13.5).color(p.text)).truncate().selectable(false));
                        if !sub.is_empty() {
                            ui.add(Label::new(RichText::new(sub).size(11.0).color(p.amber)).truncate().selectable(false));
                        }
                    });
                });
                cell(ui, date_w, 54.0, |ui| {
                    let date = if s(row, "date").is_empty() && s(row, "started_utc").is_empty() { "-".to_string() } else { date_text(row) };
                    ui.add(Label::new(RichText::new(date).size(11.5).monospace().color(p.muted)).truncate().selectable(false));
                });
                cell(ui, status_w, 54.0, |ui| widgets::status_badge(ui, p, &label, tone, true));
                right_stat(ui, p, num_w, 54.0, "AVG FPS", "-");
                right_stat(ui, p, num_w, 54.0, "1% LOW", "-");
                cell(ui, chev_w, 54.0, |ui| widgets::chevron(ui, p, open));
            });
            if response.clicked() {
                if open {
                    st.failed_open = None;
                } else {
                    st.failed_open = Some(id.clone());
                }
            }
            if st.failed_open.as_deref() == Some(id.as_str()) {
                ui.add_space(5.0);
                Frame::new()
                    .fill(p.card_inset)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        let width = ui.available_width();
                        ui.set_min_width(width);
                        failed_detail(ui, p, row);
                    });
                ui.add_space(5.0);
            }
            if index + 1 < visible_failed.len() {
                widgets::divider(ui, p);
            }
        }
    });
}

fn run_ref_text(run: &Value) -> String {
    let version = s(run, "version");
    let commit = s(run, "commit");
    if !version.is_empty() && !commit.is_empty() {
        format!("{version} ({commit})")
    } else if !version.is_empty() {
        version.to_string()
    } else {
        commit.to_string()
    }
}

fn run_status(run: &Value) -> (String, Tone) {
    let fallback = s(run, "status");
    let fallback = if fallback.trim().is_empty() { "Unknown" } else { fallback };
    let label = outcome_label(run, fallback);
    let tone = outcome_tone(run, fallback);
    (label, tone)
}

fn run_detail(ui: &mut Ui, p: &Palette, run: &Value, has_result: bool) {
    let screen = obj(run, "screen");
    let screen_empty = screen.as_object().map(|o| o.is_empty()).unwrap_or(true);
    let name = first_text(run, &["build", "label"]);
    let name = if name.is_empty() { "Run".to_string() } else { name };
    if screen_empty {
        ui.horizontal(|ui| {
            widgets::heading(ui, p, &name, 14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, tone) = run_status(run);
                widgets::status_badge(ui, p, &label, tone, true);
            });
        });
        ui.add_space(6.0);
        let reason = if !s(run, "zip_path").is_empty() {
            "No results screen or pass summary could be read from this run's results file."
        } else {
            "The results file was moved or deleted, so this run has no metrics to show."
        };
        ui.add(Label::new(RichText::new(reason).size(12.5).color(p.muted)).wrap().selectable(false));
        return;
    }

    let res = obj(screen, "results");
    let hint = [
        s(run, "kit").to_string(),
        s(run, "profile").to_string(),
        date_text(run),
        if !bool_at(run, "hasScreen") && bool_at(run, "hasSummary") { "built from the kit's pass summaries (no benchmark results screen)".to_string() } else { String::new() },
    ]
    .into_iter()
    .filter(|part| !part.trim().is_empty() && !part.starts_with('-'))
    .collect::<Vec<_>>()
    .join(" · ");
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            widgets::heading(ui, p, &name, 14.0);
            if !hint.is_empty() {
                widgets::muted(ui, p, &hint, 11.5);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (label, tone) = run_status(run);
            widgets::status_badge(ui, p, &label, tone, true);
        });
    });
    if let Some((_, _, reason)) = outcome_info(run) {
        if !reason.is_empty() {
            ui.add_space(3.0);
            ui.add(Label::new(RichText::new(format!("Reason: {reason}")).size(12.0).color(p.amber)).wrap().selectable(false));
        }
    }
    if bool_at(run, "heap_retry_used") {
        ui.add_space(5.0);
        ui.horizontal_wrapped(|ui| {
            widgets::status_badge(ui, p, "2048 MB heap needed (auto-retried)", Tone::Amber, false);
            let failed = num(run, "initial_exit_code").map(|code| code != 0.0).unwrap_or(false);
            let note = if failed { "Initial run failed; retry succeeded with 2048 MB heap." } else { "Retried with 2048 MB heap." };
            widgets::muted(ui, p, note, 11.5);
        });
    }

    ui.add_space(8.0);
    let frame_time = match (num(run, "frameTimeMs"), bool_at(run, "frameTimeDerived")) {
        (Some(v), true) => format!("~{v:.2} ms"),
        (Some(v), false) => format!("{v:.2} ms"),
        _ => "-".to_string(),
    };
    let stats = [
        ("AVERAGE FPS", fps_text(num(run, "avgFps"))),
        ("1% LOW FPS", fps_text(num(run, "low1Fps"))),
        ("0.1% LOW FPS", fps_text(num(run, "low01Fps"))),
        ("FRAME TIME", frame_time),
    ];
    stat_tiles(ui, p, &stats);

    // Extra figures from the results screen.
    let extra = [
        ("Min FPS", json_value_text(res, "Min FPS")),
        ("Max FPS", json_value_text(res, "Max FPS")),
        ("Time (s)", json_value_text(res, "Time")),
        ("Frames", json_value_text(res, "Number of Frames")),
    ];
    if extra.iter().any(|(_, v)| v != "-") {
        ui.add_space(4.0);
        let text = extra.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(" · ");
        widgets::muted(ui, p, &text, 11.5);
    }
    if !has_result {
        ui.add_space(3.0);
        widgets::muted(ui, p, "This run has no average FPS in the summary; pass rows below are shown as recorded.", 11.5);
    }

    let passes = arr(res, "Per-Pass Breakdown");
    if !passes.is_empty() {
        ui.add_space(9.0);
        widgets::section_label(ui, p, "PER-PASS BREAKDOWN");
        ui.add_space(3.0);
        for pass in passes {
            Frame::new()
                .fill(p.card)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    let width = ui.available_width();
                    ui.set_min_width(width);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let pass_name = s(pass, "pass");
                    let stats = format!(
                        "avg {} FPS · min {} · max {} · 1% {} · 0.1% {}",
                        text_or_dash(pass, "avgFps"),
                        text_or_dash(pass, "minFps"),
                        text_or_dash(pass, "maxFps"),
                        text_or_dash(pass, "low1Fps"),
                        text_or_dash(pass, "low01Fps"),
                    );
                    let meta = format!(
                        "{} frames · {} s{}",
                        text_or_dash(pass, "frames"),
                        text_or_dash(pass, "timeSec"),
                        {
                            let status = s(pass, "status");
                            if status.is_empty() { String::new() } else { format!(" · {status}") }
                        }
                    );
                    ui.add(Label::new(RichText::new(pass_name).size(12.5).color(p.text)).selectable(false));
                    ui.add(Label::new(RichText::new(stats).size(11.5).monospace().color(p.muted)).wrap().selectable(false));
                    ui.add(Label::new(RichText::new(meta).size(11.0).color(p.dim)).wrap().selectable(false));
                });
            ui.add_space(4.0);
        }
    }

    // Integrity gate strip.
    let strip = obj(screen, "integrityGateStrip");
    if strip.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        ui.add_space(6.0);
        widgets::section_label(ui, p, "INTEGRITY GATE STRIP");
        ui.add_space(3.0);
        let mut manual = false;
        ui.horizontal_wrapped(|ui| {
            for (key, label) in [("G1", "G1"), ("G2", "G2"), ("G3", "G3"), ("G4", "G4"), ("Item 5", "G5"), ("consoleValuesHeld", "Console values")] {
                let raw = strip.get(key).map(json_scalar_text).unwrap_or_else(|| "-".to_string());
                let is_manual = raw.trim().eq_ignore_ascii_case("HOLD") && matches!(key, "G2" | "G4" | "Item 5");
                if is_manual {
                    manual = true;
                }
                let shown = if is_manual { "MANUAL".to_string() } else { crate::data::gate_status_label(&raw) };
                widgets::status_badge(ui, p, &format!("{label}: {shown}"), badge_tone(&shown), false);
            }
        });
        if manual {
            ui.add_space(3.0);
            widgets::muted(
                ui,
                p,
                "Static code-audit gates are verified manually; missing runtime counters do not fail a build.",
                11.5,
            );
        }
    }

    // Settings and RT lock values.
    let settings = obj(screen, "settings");
    if let Some(map) = settings.as_object() {
        if !map.is_empty() {
            ui.add_space(8.0);
            widgets::section_label(ui, p, "SETTINGS & RT LOCK");
            ui.add_space(3.0);
            for (key, value) in map.iter().take(8) {
                ui.horizontal(|ui| {
                    cell(ui, 190.0, 19.0, |ui| {
                        ui.add(Label::new(RichText::new(key).size(11.5).color(p.muted)).truncate().selectable(false)).on_hover_text(key);
                    });
                    let shown = json_scalar_text(value);
                    let width = ui.available_width().max(80.0);
                    ui.add_sized(
                        Vec2::new(width, 19.0),
                        Label::new(RichText::new(&shown).size(11.5).monospace().color(p.text)).truncate().selectable(false),
                    )
                    .on_hover_text(shown);
                });
            }
            if map.len() > 8 {
                widgets::muted(ui, p, &format!("… and {} more settings in the results file.", map.len() - 8), 11.0);
            }
        }
    }
}

fn failed_detail(ui: &mut Ui, p: &Palette, row: &Value) {
    let name = first_text(row, &["name", "build"]);
    let name = if name.is_empty() { "Failed run".to_string() } else { name };
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            widgets::heading(ui, p, &name, 14.0);
            if !s(row, "path").is_empty() {
                widgets::muted(ui, p, s(row, "path"), 11.0);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (label, tone) = run_status(row);
            widgets::status_badge(ui, p, &label, tone, true);
        });
    });
    ui.add_space(6.0);
    let rows = [
        ("Failure", first_text(row, &["failureKind"])),
        ("Status", first_text(row, &["status"])),
        ("TDR / Crash Codes", first_text(row, &["codes"])),
        ("Reason", first_text(row, &["reason"])),
        ("Log folder", s(row, "path").to_string()),
    ];
    for (key, value) in rows {
        if value.trim().is_empty() {
            continue;
        }
        ui.horizontal(|ui| {
            cell(ui, 150.0, 19.0, |ui| {
                ui.add(Label::new(RichText::new(key).size(12.0).color(p.muted)).selectable(false));
            });
            let width = ui.available_width().max(80.0);
            ui.add_sized(
                Vec2::new(width, 19.0),
                Label::new(RichText::new(&value).size(12.0).color(p.text)).truncate().selectable(false),
            )
            .on_hover_text(value);
        });
    }
}

fn json_scalar_text(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => {
            if let Some(v) = n.as_f64() {
                if (v.fract()).abs() < 1e-9 {
                    format!("{v:.0}")
                } else {
                    format!("{v:.4}").trim_end_matches('0').trim_end_matches('.').to_string()
                }
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

fn json_value_text(value: &Value, key: &str) -> String {
    value.get(key).map(json_scalar_text).unwrap_or_else(|| "-".to_string())
}

fn text_or_dash(value: &Value, key: &str) -> String {
    let raw = json_scalar_text(value.get(key).unwrap_or(&Value::Null));
    if raw.is_empty() { "-".to_string() } else { raw }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delta_helpers_handle_polarity_and_missing_values() {
        assert_eq!(percent_delta(Some(100.0), Some(110.0)), Some(10.0));
        assert_eq!(percent_delta(Some(0.0), Some(10.0)), None);
        assert_eq!(percent_delta(None, Some(10.0)), None);

        assert_eq!(delta_label(Some(10.0), false), ("+10.0%".into(), Some(Tone::Green)));
        assert_eq!(delta_label(Some(-10.0), false), ("-10.0%".into(), Some(Tone::Red)));
        assert_eq!(delta_label(Some(-10.0), true), ("-10.0%".into(), Some(Tone::Green)));
        assert_eq!(delta_label(Some(10.0), true), ("+10.0%".into(), Some(Tone::Red)));
        assert_eq!(delta_label(Some(0.01), true), ("0.0%".into(), None));
        assert_eq!(delta_sentence(Some(-12.3), "higher", "lower"), "12.3% lower");
        assert_eq!(delta_sentence(Some(12.3), "higher", "lower"), "12.3% higher");

        assert_eq!(pp_delta_label(Some(2.5), Some(1.0)), ("-1.50 pp".into(), "2.50% → 1.00%".into(), Some(Tone::Green)));
        assert_eq!(pp_delta_label(Some(1.0), Some(1.5)), ("+0.50 pp".into(), "1.00% → 1.50%".into(), Some(Tone::Red)));
        assert_eq!(pp_delta_label(Some(1.0), None).2, None);

        assert_eq!(vram_delta_label(Some(8192.0), Some(7680.0)), ("-512 MB".into(), "8.0 → 7.5 GB".into(), Some(Tone::Green)));
        assert_eq!(vram_delta_label(Some(8192.0), Some(10240.0)), ("+2.00 GB".into(), "8.0 → 10.0 GB".into(), Some(Tone::Red)));
        assert_eq!(vram_delta_label(Some(8192.0), Some(8192.5)).0, "0 MB");
    }

    #[test]
    fn quality_formatters_surface_all_recorded_metrics_and_skip_nulls() {
        assert_eq!(format_quality_pacing(&json!({})), None);
        assert_eq!(format_quality_hardware(&json!({})), None);
        assert_eq!(format_slowest_line(&json!({})), None);
        assert_eq!(format_engine_line(&json!({})), None);
        assert_eq!(format_present_line(&json!({})), None);
        assert_eq!(format_rt_line(&json!({})), None);

        let quality = json!({
            "low_01pct_fps": 12.3,
            "p999_ms": 81.25,
            "stutter_pct": 1.42,
            "over50": 4,
            "over100": 2,
            "over250": 1,
            "ram_peak_mb": 16384.0,
            "vram_peak_mb": 10240.0,
            "vram_total_mb": 16384.0,
            "graphics_card": {
                "core_mhz": 2650.0,
                "core_peak_mhz": 2800.0,
                "memory_mhz": 14001.0,
                "power_w": 240.0,
                "power_peak_w": 255.0,
                "temp_peak_c": 64.0
            },
            "slowest": [
                {"zone": 1, "second": 4.2, "ms": 300.5},
                {"zone": 2, "second": 9.8, "ms": 142.1}
            ],
            "engine": {"shown": 400, "made": 200, "shown_per_made": 2.0},
            "present": {
                "present_modes": {"Composed: Flip": 20, "Hardware: Independent Flip": 100},
                "display_change": {"p95_ms": 18.2, "p99_ms": 24.5},
                "longest_gap_ms": 1250.0,
                "stall_detected": true
            }
        });
        assert_eq!(
            format_quality_pacing(&quality).unwrap(),
            "0.1% low 12.3 FPS · P99.9 81.25 ms · time in stutters 1.42% · >50 ms: 4 / >100 ms: 2 / >250 ms: 1"
        );
        assert_eq!(
            format_quality_hardware(&quality).unwrap(),
            "RAM peak 16.0 GB · VRAM peak 10.0 / 16.0 GB · GPU core 2650 MHz (peak 2800) · VRAM clock 14001 MHz · Power 240 W (peak 255) · Peak temp 64 °C"
        );
        assert_eq!(
            format_slowest_line(&quality).unwrap(),
            "Slowest frames: Z1 @4.2s (300.5 ms), Z2 @9.8s (142.1 ms)"
        );
        assert_eq!(
            format_engine_line(&quality).unwrap(),
            ("Engine frames: 400 shown / 200 made (2.000x)".into(), true)
        );
        let (present_text, stall) = format_present_line(&quality).unwrap();
        assert!(stall);
        assert!(present_text.contains("Hardware: Independent Flip (100), Composed: Flip (20)"), "{present_text}");
        assert!(present_text.contains("Display change P95 18.20 ms / P99 24.50 ms"), "{present_text}");
        assert!(present_text.contains("STALL detected: max gap 1250 ms"), "{present_text}");

        let rt = json!({
            "rt_windows": 4,
            "rt_nonzero_windows": 3,
            "peak_builds": 120,
            "peak_tlas": 2,
            "refused_bad": 1,
            "instance_misses_max": 0,
            "dispatches_dropped_not_ready_max": 0,
            "not_ready_skips_max": 2,
            "equivalence_all_zero": false
        });
        let (rt_text, rt_warn) = format_rt_line(&rt).unwrap();
        assert!(rt_warn);
        assert!(rt_text.contains("RT (10s): 3/4 active windows"), "{rt_text}");
        assert!(rt_text.contains("refused 1") && rt_text.contains("skips 2"), "{rt_text}");
        assert_eq!(format_rt_line(&json!({"rt_windows": 0})), None);
    }

    #[test]
    fn zone_ab_rows_match_by_index_and_name_and_zone_subdetail_formats_bg() {
        let a = json!({"measured": {"passes": [
            {"index": 1, "name": "coast", "fps": 50.0, "low_1pct_fps": 40.0, "p99_ms": 30.0},
            {"index": 2, "name": "city", "fps": 40.0, "low_1pct_fps": 30.0, "p99_ms": 40.0}
        ]}});
        let b = json!({"measured": {"passes": [
            {"index": 1, "name": "coast", "fps": 60.0, "low_1pct_fps": 44.0, "p99_ms": 24.0},
            {"index": 2, "name": "other", "fps": 45.0, "low_1pct_fps": 35.0, "p99_ms": 35.0}
        ]}});
        let rows = zone_ab_rows(&a, &b);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].avg_delta_pct, Some(20.0));
        assert_eq!(rows[0].low1_delta_pct, Some(10.0));
        assert_eq!(rows[0].p99_delta_pct, Some(-20.0));

        let pass = &a["measured"]["passes"][0];
        let (detail, bg) = zone_subdetail(pass, Some(&json!({"index": 1, "busy_seconds": 7})));
        assert_eq!(detail, "1% 40.0 · P99 30.00 ms");
        assert_eq!(bg, Some(("bg busy 7s".into(), true)));
        let (_, bg_quiet) = zone_subdetail(pass, Some(&json!({"index": 1, "busy_seconds": 0, "cpu_avg_pct": 2.0, "gpu_avg_pct": 1.0})));
        assert_eq!(bg_quiet, Some(("bg CPU 2.0% GPU 1.0%".into(), false)));
    }
}
