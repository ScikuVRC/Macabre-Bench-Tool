//! Outcome-driven crash classification from the clean-room specification.

use super::capture::{inspect_frames_csv, CaptureAnomaly};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashClass {
    None,
    ResourceExhaustion,
    ShaderOrPipeline,
    DeviceOrDriverLoss,
    ContentHookOrMod,
    HarnessOrIo,
    Unclassified,
    HarnessStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MatchSource {
    ExitCode,
    OsException,
    Signal,
    Watchdog,
    Log,
    FramesCsv,
    Telemetry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashReport {
    pub class: CrashClass,
    pub match_source: MatchSource,
    pub confidence: &'static str,
    pub excerpt: String,
    pub game_exit_code: Option<i64>,
    pub runner_exit_code: Option<i32>,
    pub not_judged: bool,
}

#[derive(Debug, Clone)]
pub struct RunObservation<'a> {
    pub log: &'a str,
    pub frames_csv: Option<&'a str>,
    pub frames_were_shown: bool,
    pub game_exit_code: Option<i64>,
    pub runner_exit_code: Option<i32>,
    pub watchdog_fired: bool,
    pub shader_prep_stuck: bool,
    pub hook_named: bool,
}

pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub fn scrub_pii(text: &str) -> String {
    let mut out = text.to_string();
    for marker in ["\\Users\\", "/home/", "\\home\\", "/Users/"] {
        // Every place, not only the first one of each kind.
        let mut from = 0;
        while let Some(at) = out[from..].find(marker) {
            let start = from + at + marker.len();
            let end = out[start..].find(['\\', '/', ' ', '\n']).map_or(out.len(), |end| start + end);
            out.replace_range(start..end, "<user>");
            from = start + "<user>".len();
        }
    }
    out
}

fn advisor_line(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    upper.contains("CAN CAUSE") || upper.contains("MAY CAUSE") || upper.contains("[ADVISOR]")
}

fn fatal_records(log: &str) -> Vec<String> {
    strip_ansi(log)
        .lines()
        .filter(|line| !advisor_line(line))
        .map(str::to_string)
        .collect()
}

fn contains_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| hay.contains(needle))
}

pub fn classify_run(obs: &RunObservation<'_>) -> CrashReport {
    let records = fatal_records(obs.log);
    let joined = records.join("\n").to_ascii_uppercase();
    let frames = inspect_frames_csv(obs.frames_csv, obs.frames_were_shown);
    let excerpt = scrub_pii(
        records
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(String::as_str)
            .unwrap_or(""),
    );

    if obs.runner_exit_code == Some(3) {
        return report(CrashClass::HarnessStop, MatchSource::ExitCode, "high", excerpt, obs, false);
    }
    if obs.runner_exit_code == Some(2) {
        return report(CrashClass::HarnessOrIo, MatchSource::ExitCode, "high", excerpt, obs, false);
    }

    let mut sources = Vec::new();
    let mut class = CrashClass::None;

    if contains_any(
        &joined,
        &[
            "OUT OF MEMORY",
            "BAD ALLOC",
            "COMMIT LIMIT",
            "E_OUTOFMEMORY",
            "MEMORY GUARD",
        ],
    ) {
        class = CrashClass::ResourceExhaustion;
        sources.push(MatchSource::Log);
    }
    if contains_any(
        &joined,
        &[
            "DEVICE REMOVED",
            "DEVICE HUNG",
            "DEVICE RESET",
            "DXGI_ERROR_DEVICE",
            "0X887A0005",
            "0X887A0006",
            "0X887A0007",
        ],
    ) {
        class = CrashClass::DeviceOrDriverLoss;
        sources.push(MatchSource::Log);
        sources.push(MatchSource::OsException);
    }
    if obs.shader_prep_stuck
        || contains_any(&joined, &["SHADER COMPILE", "PIPELINE CREATION FAILED", "FAILED TO COMPILE"])
    {
        if class == CrashClass::None {
            class = CrashClass::ShaderOrPipeline;
        }
        sources.push(MatchSource::Log);
    }
    if obs.hook_named
        || contains_any(&joined, &["TITLE IMAGE MISSING", "DUPLICATE TITLE", "HOOK FAULT"])
    {
        if class == CrashClass::None {
            class = CrashClass::ContentHookOrMod;
        }
        sources.push(MatchSource::Log);
    }
    if !frames.anomalies.is_empty()
        && frames.anomalies.iter().any(|item| {
            matches!(
                item,
                CaptureAnomaly::MissingFile
                    | CaptureAnomaly::TruncatedRow
                    | CaptureAnomaly::MissingColumn(_)
                    | CaptureAnomaly::OutOfOrder
            )
        })
    {
        if class == CrashClass::None {
            class = CrashClass::HarnessOrIo;
        }
        sources.push(MatchSource::FramesCsv);
    }
    if obs.watchdog_fired {
        if class == CrashClass::None {
            class = if obs.shader_prep_stuck {
                CrashClass::ShaderOrPipeline
            } else {
                CrashClass::HarnessOrIo
            };
        }
        sources.push(MatchSource::Watchdog);
    }

    let exit = obs.game_exit_code.map(|code| (code as u64 & 0xFFFF_FFFF) as u32);
    let mut not_judged = false;
    if let Some(code) = exit {
        if code == 0xC000_0005 {
            not_judged = true;
            if class == CrashClass::None {
                class = if obs.hook_named {
                    CrashClass::ContentHookOrMod
                } else {
                    CrashClass::Unclassified
                };
            }
            sources.push(MatchSource::OsException);
        } else if code == 0xC000_0409 {
            if class == CrashClass::None {
                class = CrashClass::ContentHookOrMod;
            }
            sources.push(MatchSource::OsException);
        } else if code != 0 && class == CrashClass::None {
            class = CrashClass::Unclassified;
            sources.push(MatchSource::ExitCode);
        }
    }

    if class == CrashClass::None {
        return report(CrashClass::None, MatchSource::ExitCode, "high", excerpt, obs, false);
    }
    sources.sort_by_key(|source| *source as u8);
    sources.dedup();
    let confidence = if sources.len() >= 2 { "high" } else { "medium" };
    let source = sources.first().copied().unwrap_or(MatchSource::Log);
    report(class, source, confidence, excerpt, obs, not_judged)
}

fn report(
    class: CrashClass,
    match_source: MatchSource,
    confidence: &'static str,
    excerpt: String,
    obs: &RunObservation<'_>,
    not_judged: bool,
) -> CrashReport {
    CrashReport {
        class,
        match_source,
        confidence,
        excerpt,
        game_exit_code: obs.game_exit_code,
        runner_exit_code: obs.runner_exit_code,
        not_judged,
    }
}

/// Extract a deduplicated one-line crash summary (error codes and module names, in first-appearance order)
/// from log texts after stripping ANSI escapes and ignoring advisory hint lines.
pub(crate) fn extract_crash_summary(texts: &[&str]) -> Option<String> {
    use regex::Regex;
    use std::sync::OnceLock;

    static CODE_RES: OnceLock<Vec<Regex>> = OnceLock::new();
    let res = CODE_RES.get_or_init(|| {
        [
            r"0x[0-9A-Fa-f]{8}",
            r"VK_ERROR_[A-Z0-9_]+",
            r"DXGI_ERROR_[A-Z0-9_]+",
            r"(?i)\b[A-Za-z0-9_.-]+\.(?:dll|exe|so)\b",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("fixed crash regex"))
        .collect()
    });

    let mut seen: Vec<String> = Vec::new();
    for text in texts {
        let filtered = fatal_records(text).join("\n");
        let mut found: Vec<(usize, String)> = Vec::new();
        for re in res.iter() {
            for m in re.find_iter(&filtered) {
                found.push((m.start(), m.as_str().to_string()));
            }
        }
        found.sort_by_key(|(pos, _)| *pos);
        for (_, token) in found {
            if !seen.iter().any(|t| t.eq_ignore_ascii_case(&token)) {
                seen.push(token);
            }
        }
        if seen.len() >= 12 {
            break;
        }
    }
    if seen.is_empty() {
        return None;
    }
    seen.truncate(12);
    let mut summary = scrub_pii(&seen.join(", "));
    if summary.chars().count() > 500 {
        summary = summary.chars().take(500).collect();
    }
    Some(summary)
}
