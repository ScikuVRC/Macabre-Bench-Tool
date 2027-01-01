use super::gates::{pattern, peak, GateVerdict, RtEvidence};

pub(super) fn evaluate(warm: &str, measured: &str) -> GateVerdict {
    let mut e = RtEvidence::default();
    let counters = pattern!(
        r"\b(instance_misses|skipped[ _]total|why_sum|geom|(?:remap_)?active_miss(?:es)?|lru_evicted|dispatches_dropped_not_ready|title_failed_allocations|missing_source_ops)\s*[:=]\s*([\d./]+)"
    );
    let memory = pattern!(
        r"\b(?:structures_mb|slab_mb)\s*=\s*([\d.]+)|\barena\s*=\s*\d+\s*\(([\d.]+)\s*MB\)|\brt mem(?:ory)?[^:\n]*:\s*([\d.]+)\s*MiB"
    );
    for log in [warm, measured] {
        let mut phase_memory = None;
        e.interval |= pattern!(r"\bRT:\s*10\s*s\b").is_match(log);
        for c in memory.captures_iter(log) {
            if let Some(n) = c
                .iter()
                .skip(1)
                .flatten()
                .find_map(|m| m.as_str().parse().ok())
            {
                peak(&mut phase_memory, n);
            }
        }
        // A measured zero must supersede positive warmup memory.
        e.memory = phase_memory.or(e.memory);
        for line in log.lines() {
            let refusals = pattern!(r"\brefused(?:\s+builds)?\s*=\s*([\d.]+|none\b)");
            for c in refusals.captures_iter(line) {
                let prefix = &line[..c.get(0).unwrap().start()];
                if pattern!(r"\bdetile_vram=on=\w+\s+n=\d+\s+mb=\d+\s+$").is_match(prefix) {
                    continue;
                }
                if c[1].eq_ignore_ascii_case("none") {
                    peak(&mut e.refused, 0.0);
                } else if let Ok(n) = c[1].parse() {
                    peak(&mut e.refused, n);
                }
            }
            for c in counters.captures_iter(line) {
                if c[1].eq_ignore_ascii_case("geom") {
                    for n in c[2].split('/').filter_map(|v| v.parse().ok()) {
                        peak(&mut e.geometry, n);
                    }
                    continue;
                }
                let Ok(n) = c[2].parse::<f64>() else { continue };
                match c[1].to_ascii_lowercase().as_str() {
                    "instance_misses" => peak(&mut e.instances, n),
                    "skipped_total" | "skipped total" => peak(&mut e.skipped, n),
                    "why_sum" => {
                        let rest = &line[c.get(0).unwrap().end()..];
                        let empty = pattern!(r"^\s*(?:blas=[0-9/]+\s+)?tlas=(\d+)/")
                            .captures(rest)
                            .and_then(|m| m[1].parse().ok())
                            .unwrap_or(0.0);
                        peak(&mut e.reasons, (n - empty).max(0.0));
                    }
                    "lru_evicted" => peak(&mut e.evictions, n),
                    key if key.contains("active_miss") => peak(&mut e.misses, n),
                    _ => e.other_fault |= n > 0.0,
                }
            }
        }
    }
    let required = [
        e.refused,
        e.instances,
        e.skipped,
        e.reasons,
        e.geometry,
        e.misses,
        e.evictions,
    ];
    GateVerdict::decide(
        e.other_fault || required.iter().flatten().any(|&n| n > 0.0),
        (e.interval || e.skipped.is_some())
            && required.iter().all(Option::is_some)
            && e.memory.is_some_and(|n| n > 0.0),
    )
}

/// Structured Mothercore RT telemetry counters (`mothercore-rt-v1` schema).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct MothercoreRtStats {
    pub schema: &'static str,
    pub rt_windows: u64,
    pub rt_nonzero_windows: u64,
    pub peak_builds: u64,
    pub peak_tlas: u64,
    pub peak_refused: u64,
    pub refused_bad: u64,
    pub instance_misses_max: u64,
    pub sum_instance_misses: u64,
    pub dispatches_dropped_not_ready_max: u64,
    pub sum_dispatches_dropped_not_ready: u64,
    pub updates_without_source_max: u64,
    pub copies_without_source_max: u64,
    pub title_failed_allocations_max: u64,
    pub not_ready_skips_max: u64,
    pub readback_cfg_lines: u64,
    pub equivalence_all_zero: bool,
}

/// Parse structured Mothercore `RT: 10s:` telemetry windows across warm-up and measured logs.
/// Returns `None` when no Mothercore RT window line is present.
pub(crate) fn parse_mothercore_rt(warm: &str, measured: &str) -> Option<MothercoreRtStats> {
    use regex::Regex;
    use std::sync::OnceLock;

    static RT_RE: OnceLock<Regex> = OnceLock::new();
    static UWS_RE: OnceLock<Regex> = OnceLock::new();
    static CWS_RE: OnceLock<Regex> = OnceLock::new();
    static TFA_RE: OnceLock<Regex> = OnceLock::new();
    static SKIP_RE: OnceLock<Regex> = OnceLock::new();
    static RB_RE: OnceLock<Regex> = OnceLock::new();

    let rt_re = RT_RE.get_or_init(|| {
        Regex::new(concat!(
            r"RT:\s*10\s*s:\s*builds=(\d+),\s*updates=(\d+),\s*tlas=(\d+),",
            r".*?refused=(\d+),\s*instance_misses=(\d+),\s*dispatches_dropped_not_ready=(\d+)"
        ))
        .expect("fixed regex")
    });
    let uws_re = UWS_RE.get_or_init(|| Regex::new(r"updates_without_source=(\d+)").expect("fixed regex"));
    let cws_re = CWS_RE.get_or_init(|| Regex::new(r"copies_without_source=(\d+)").expect("fixed regex"));
    let tfa_re = TFA_RE.get_or_init(|| Regex::new(r"title_failed_allocations=(\d+)").expect("fixed regex"));
    let skip_re = SKIP_RE.get_or_init(|| Regex::new(r"not_ready_skips=(\d+)").expect("fixed regex"));
    let rb_re = RB_RE.get_or_init(|| Regex::new(r"readback\s+#(\d+):").expect("fixed regex"));

    let mut stats = MothercoreRtStats {
        schema: "mothercore-rt-v1",
        ..MothercoreRtStats::default()
    };

    for log in [warm, measured] {
        for cap in rt_re.captures_iter(log) {
            stats.rt_windows += 1;
            let builds: u64 = cap[1].parse().unwrap_or(0);
            let updates: u64 = cap[2].parse().unwrap_or(0);
            let tlas: u64 = cap[3].parse().unwrap_or(0);
            let refused: u64 = cap[4].parse().unwrap_or(0);
            let misses: u64 = cap[5].parse().unwrap_or(0);
            let dropped: u64 = cap[6].parse().unwrap_or(0);
            if builds > 0 || updates > 0 || tlas > 0 {
                stats.rt_nonzero_windows += 1;
            }
            stats.peak_builds = stats.peak_builds.max(builds);
            stats.peak_tlas = stats.peak_tlas.max(tlas);
            stats.peak_refused = stats.peak_refused.max(refused);
            if refused > 0 {
                stats.refused_bad += 1;
            }
            stats.sum_instance_misses += misses;
            stats.instance_misses_max = stats.instance_misses_max.max(misses);
            stats.sum_dispatches_dropped_not_ready += dropped;
            stats.dispatches_dropped_not_ready_max = stats.dispatches_dropped_not_ready_max.max(dropped);
        }
        for (slot, re) in [
            (&mut stats.updates_without_source_max, uws_re),
            (&mut stats.copies_without_source_max, cws_re),
            (&mut stats.title_failed_allocations_max, tfa_re),
            (&mut stats.not_ready_skips_max, skip_re),
        ] {
            if let Some(m) = re.captures_iter(log).filter_map(|c| c[1].parse::<u64>().ok()).max() {
                *slot = (*slot).max(m);
            }
        }
        stats.readback_cfg_lines += rb_re.captures_iter(log).count() as u64;
    }

    if stats.rt_windows == 0 {
        return None;
    }
    stats.equivalence_all_zero = stats.updates_without_source_max == 0
        && stats.copies_without_source_max == 0
        && stats.dispatches_dropped_not_ready_max == 0
        && stats.title_failed_allocations_max == 0
        && stats.instance_misses_max == 0
        && stats.refused_bad == 0;
    Some(stats)
}
