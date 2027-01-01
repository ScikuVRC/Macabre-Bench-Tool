use super::capability::{
    fixture_provenance, is_live_telemetry, probe_supplied_or_unlinked, CapabilityProbe,
    CapabilityProvenance, CapabilitySnapshot, CapabilitySource, ShadowLiveProbe, SnapshotProbe,
    SuppliedLiveProbe, UnlinkedLiveProbe,
};
use super::capture::inspect_frames_csv;
use super::crash::{classify_run, CrashClass, RunObservation};
use super::preflight::{
    inspect_image_header, record_capabilities, resolve_title_process, run_preflight,
    run_preflight_with_probe, walk_bounded, FindingLevel, IoBudget, ProcessNode, TestProfile,
    TitleIdentity,
};
use super::receipt::{check_kv_baseline, parse_kv_receipt, BaselineVerdict};
use super::shadow::{
    format_audit_diff, format_crash_diff, format_preflight_diff, privacy_safe, run_shadow_preflight,
    shadow_enabled_value, LegacyAuditView, LegacyFindingView,
};
use super::topology::{observe_flight_topology, parse_runner_report, TopologySource};
use std::fs;
use std::time::{Duration, Instant};

fn title() -> TitleIdentity {
    TitleIdentity {
        module_hash: "title".into(),
        pe_timestamp: 1,
        image_size: 4096,
    }
}

fn profile() -> TestProfile {
    TestProfile {
        console: "series-s".into(),
        fps_cap: 60,
        allowed_keys: vec!["MERIDIAN_CACHE".into(), "MERIDIAN_DATA".into()],
        workload_keys: vec!["RESOLUTION".into(), "UPSCALER".into()],
        owned_prefixes: vec!["MERIDIAN_".into()],
    }
}

fn good_csv() -> &'static str {
    "ProcessID,SwapChainAddress,PresentRuntime,CPUStartQPC,MsBetweenPresents,MsGPUBusy\n\
     10,0x1,DXGI,100,16.6,8.0\n\
     10,0x1,DXGI,200,16.7,8.1\n"
}

fn series_s_receipt() -> &'static str {
    "profile=series-s internal=1280x720 output=1920x1080 upscaler=title scale_override=false shader_math_lowered=false native_16=true"
}

fn recorded_snapshot(openxr: Option<bool>, capture_tool_present: bool) -> CapabilitySnapshot {
    CapabilitySnapshot {
        os: "windows x86_64".into(),
        gpu_vendor: None,
        gpu_device: None,
        driver_version: None,
        d3d12: Some(true),
        vulkan: Some(true),
        openxr,
        capture_tool_present,
        provenance: fixture_provenance(Some("recorded-fixture".into())),
    }
}

fn live_snapshot() -> CapabilitySnapshot {
    CapabilitySnapshot {
        os: "windows x86_64".into(),
        gpu_vendor: Some("fixture-vendor".into()),
        gpu_device: Some("fixture-device".into()),
        driver_version: Some("0.0".into()),
        d3d12: Some(true),
        vulkan: Some(true),
        openxr: Some(true),
        capture_tool_present: true,
        provenance: CapabilityProvenance {
            source: CapabilitySource::LiveProbe,
            captured_at_unix_ms: super::capability::now_unix_ms(),
            adapter_id: Some("live-adapter".into()),
        },
    }
}

struct LiveLabeledProbe {
    snapshot: CapabilitySnapshot,
}

impl CapabilityProbe for LiveLabeledProbe {
    fn probe(&self, _budget: &IoBudget) -> Result<CapabilitySnapshot, super::capability::ProbeHold> {
        Ok(self.snapshot.clone())
    }
}

#[test]
fn clean_exit_holds_baseline_and_is_not_a_crash() {
    let receipt = parse_kv_receipt(series_s_receipt()).unwrap();
    assert_eq!(
        check_kv_baseline("series-s", Some(&receipt)),
        BaselineVerdict::Pass
    );
    assert_eq!(receipt.native_f16, Some(true));
    let report = classify_run(&RunObservation {
        log: "route finished\n",
        frames_csv: Some(good_csv()),
        frames_were_shown: true,
        game_exit_code: Some(0),
        runner_exit_code: Some(0),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::None);
}

#[test]
fn out_of_memory_is_resource_exhaustion() {
    let report = classify_run(&RunObservation {
        log: "fatal: out of memory while allocating\n",
        frames_csv: Some(good_csv()),
        frames_were_shown: true,
        game_exit_code: Some(1),
        runner_exit_code: Some(4),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::ResourceExhaustion);
}

#[test]
fn device_timeout_recovery_is_driver_loss() {
    let report = classify_run(&RunObservation {
        log: "DXGI_ERROR_DEVICE_REMOVED 0x887A0005\n",
        frames_csv: Some(good_csv()),
        frames_were_shown: true,
        game_exit_code: Some(1),
        runner_exit_code: Some(4),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::DeviceOrDriverLoss);
}

#[test]
fn shader_compile_abort_is_pipeline_failure() {
    let report = classify_run(&RunObservation {
        log: "failed to compile shader\n",
        frames_csv: None,
        frames_were_shown: false,
        game_exit_code: Some(1),
        runner_exit_code: Some(4),
        watchdog_fired: false,
        shader_prep_stuck: true,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::ShaderOrPipeline);
}

#[test]
fn truncated_csv_is_harness_fault() {
    let csv = "ProcessID,SwapChainAddress,PresentRuntime,CPUStartQPC,MsBetweenPresents,MsGPUBusy\n10,0x1,DXGI,100,16.6";
    let frames = inspect_frames_csv(Some(csv), true);
    assert!(!frames.anomalies.is_empty());
    let report = classify_run(&RunObservation {
        log: "capture ended\n",
        frames_csv: Some(csv),
        frames_were_shown: true,
        game_exit_code: Some(0),
        runner_exit_code: Some(0),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::HarnessOrIo);
}

#[test]
fn missing_csv_after_presents_is_harness_fault() {
    let report = classify_run(&RunObservation {
        log: "process ended\n",
        frames_csv: None,
        frames_were_shown: true,
        game_exit_code: Some(0),
        runner_exit_code: Some(1),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::HarnessOrIo);
}

#[test]
fn advisor_only_log_is_not_a_crash() {
    let report = classify_run(&RunObservation {
        log: "[advisor] low memory can cause a later hitch\nroute finished\n",
        frames_csv: Some(good_csv()),
        frames_were_shown: true,
        game_exit_code: Some(0),
        runner_exit_code: Some(0),
        watchdog_fired: false,
        shader_prep_stuck: false,
        hook_named: false,
    });
    assert_eq!(report.class, CrashClass::None);
}

#[test]
fn launcher_handoff_accepts_child_title() {
    let tree = [
        ProcessNode {
            pid: 1,
            parent_pid: 0,
            image_path: "starter.exe".into(),
            title: None,
            exit_code: Some(0),
        },
        ProcessNode {
            pid: 2,
            parent_pid: 1,
            image_path: "game.exe".into(),
            title: Some(title()),
            exit_code: None,
        },
    ];
    assert_eq!(resolve_title_process(1, &tree).unwrap(), 2);
}

#[test]
fn missing_title_image_is_content_fault() {
    let tree = [ProcessNode {
        pid: 1,
        parent_pid: 0,
        image_path: "starter.exe".into(),
        title: None,
        exit_code: Some(1),
    }];
    let report = run_preflight(1, &tree, &[], &profile(), Some(series_s_receipt()), true);
    assert!(report.blocked());
    assert!(report.findings.iter().any(|f| f.code == "no_title_image"));
    assert_eq!(
        report.capability.as_ref().map(|snap| snap.provenance.source),
        Some(CapabilitySource::RecordedFixture)
    );
}

#[test]
fn foreign_override_blocks_preflight() {
    let tree = [ProcessNode {
        pid: 2,
        parent_pid: 1,
        image_path: "game.exe".into(),
        title: Some(title()),
        exit_code: None,
    }];
    let env = [("FOREIGN_UPSCALER".into(), "on".into())];
    let report = run_preflight(2, &tree, &env, &profile(), Some(series_s_receipt()), true);
    assert!(report
        .findings
        .iter()
        .any(|f| f.code == "foreign_override" && f.level == FindingLevel::Block));
}

#[test]
fn scale_override_receipt_is_not_a_baseline_pass() {
    let receipt = parse_kv_receipt(
        "profile=series-s internal=1280x720 output=1920x1080 scale_override=true",
    )
    .unwrap();
    assert_eq!(
        check_kv_baseline("series-s", Some(&receipt)),
        BaselineVerdict::Fail
    );
}

#[test]
fn other_console_receipt_fails() {
    let receipt = parse_kv_receipt(
        "profile=series-x internal=2560x1440 output=3840x2160 scale_override=false",
    )
    .unwrap();
    assert_eq!(
        check_kv_baseline("series-s", Some(&receipt)),
        BaselineVerdict::Fail
    );
}

#[test]
fn bounded_io_timeout_holds() {
    let dir = std::env::temp_dir().join("meridian-clean-room-io");
    let _ = fs::create_dir_all(&dir);
    fs::write(dir.join("a.bin"), b"abc").unwrap();
    let budget = IoBudget {
        wall_clock: Duration::from_secs(0),
        ..IoBudget::default()
    };
    let started = Instant::now() - Duration::from_secs(1);
    let err = walk_bounded(&dir, &budget, started).unwrap_err();
    assert_eq!(err.code, "io_timeout");
    assert_eq!(err.level, FindingLevel::Hold);
}

#[test]
fn pe_header_records_timestamp_and_image_size() {
    let mut bytes = vec![0u8; 0xA0];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    bytes[0x3c] = 0x40;
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    bytes[0x48..0x4c].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    bytes[0x40 + 24 + 56..0x40 + 24 + 60].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    let header = inspect_image_header(&bytes).unwrap();
    assert_eq!(header.kind, "pe");
    assert_eq!(header.timestamp, Some(0x1122_3344));
    assert_eq!(header.image_size, Some(0x0001_0000));
}

#[test]
fn missing_optional_openxr_is_a_warning() {
    let findings = record_capabilities(&recorded_snapshot(Some(false), true));
    assert!(findings.iter().any(|f| f.code == "openxr_absent" && f.level == FindingLevel::Warn));
    assert!(findings
        .iter()
        .any(|f| f.code == "capability_recorded" && f.level == FindingLevel::Warn));
}

#[test]
fn recorded_fixture_provenance_flows_through_preflight() {
    let tree = [ProcessNode {
        pid: 2,
        parent_pid: 1,
        image_path: "game.exe".into(),
        title: Some(title()),
        exit_code: None,
    }];
    let report = run_preflight(2, &tree, &[], &profile(), Some(series_s_receipt()), true);
    let snapshot = report.capability.expect("fixture snapshot");
    assert_eq!(snapshot.provenance.source, CapabilitySource::RecordedFixture);
    assert!(!is_live_telemetry(&snapshot));
    assert!(snapshot.provenance.captured_at_unix_ms > 0);
    assert_eq!(
        snapshot.provenance.adapter_id.as_deref(),
        Some("recorded-fixture")
    );
    assert!(report
        .findings
        .iter()
        .any(|f| f.code == "capability_recorded" && f.level == FindingLevel::Warn));
}

#[test]
fn snapshot_probe_never_returns_live_telemetry() {
    let probe = SnapshotProbe::new(live_snapshot());
    let snapshot = probe.probe(&IoBudget::default()).unwrap();
    assert_eq!(snapshot.provenance.source, CapabilitySource::RecordedFixture);
    assert!(!is_live_telemetry(&snapshot));
}

#[test]
fn mock_capability_probe_works_across_the_trait_boundary() {
    let tree = [ProcessNode {
        pid: 2,
        parent_pid: 1,
        image_path: "game.exe".into(),
        title: Some(title()),
        exit_code: None,
    }];
    let probe = LiveLabeledProbe {
        snapshot: live_snapshot(),
    };
    let report = run_preflight_with_probe(
        2,
        &tree,
        &[],
        &profile(),
        Some(series_s_receipt()),
        &probe,
        true,
        &IoBudget::default(),
    );
    let snapshot = report.capability.expect("live snapshot");
    assert_eq!(snapshot.provenance.source, CapabilitySource::LiveProbe);
    assert!(is_live_telemetry(&snapshot));
    assert_eq!(snapshot.provenance.adapter_id.as_deref(), Some("live-adapter"));
    assert!(!report
        .findings
        .iter()
        .any(|f| f.code == "capability_not_live"));
}

#[test]
fn recorded_snapshot_is_held_when_live_telemetry_is_required() {
    let tree = [ProcessNode {
        pid: 2,
        parent_pid: 1,
        image_path: "game.exe".into(),
        title: Some(title()),
        exit_code: None,
    }];
    let probe = SnapshotProbe::new(recorded_snapshot(Some(true), true));
    let report = run_preflight_with_probe(
        2,
        &tree,
        &[],
        &profile(),
        Some(series_s_receipt()),
        &probe,
        true,
        &IoBudget::default(),
    );
    assert!(report
        .findings
        .iter()
        .any(|f| f.code == "capability_not_live" && f.level == FindingLevel::Hold));
    assert_eq!(
        report.capability.as_ref().map(|snap| snap.provenance.source),
        Some(CapabilitySource::RecordedFixture)
    );
}

#[test]
fn unlinked_live_probe_returns_a_hold() {
    let hold = UnlinkedLiveProbe.probe(&IoBudget::default()).unwrap_err();
    assert_eq!(hold.code, "live_probe_unlinked");
}

#[test]
fn shadow_flag_is_opt_in_only() {
    assert!(!shadow_enabled_value(None));
    assert!(!shadow_enabled_value(Some("")));
    assert!(!shadow_enabled_value(Some("0")));
    assert!(!shadow_enabled_value(Some("true")));
    assert!(!shadow_enabled_value(Some("yes")));
    assert!(shadow_enabled_value(Some("1")));
}

#[test]
fn shadow_preflight_uses_unlinked_probe_and_reports_side_by_side() {
    let dir = std::env::temp_dir().join("meridian-clean-room-shadow");
    let _ = fs::create_dir_all(&dir);
    let game = dir.join("game.exe");
    let build = dir.join("build.exe");
    fs::write(&game, pe_bytes()).unwrap();
    fs::write(&build, pe_bytes()).unwrap();
    let report = run_shadow_preflight(&build, &game, &UnlinkedLiveProbe);
    assert!(report
        .findings
        .iter()
        .any(|finding| finding.code == "live_probe_unlinked" && finding.level == FindingLevel::Hold));
    assert!(report.capability.is_none());
    assert_eq!(report.topology, TopologySource::Inferred);
    let text = format_preflight_diff(
        &[LegacyFindingView {
            code: "gui_launcher",
            block: true,
        }],
        &report,
    );
    assert!(text.contains("clean-room-shadow preflight:"));
    assert!(text.contains("topology=inferred"));
    assert!(text.contains("legacy: block=true"));
    assert!(text.contains("gui_launcher"));
    assert!(text.contains("live_probe_unlinked"));
    assert!(text.contains("legacy_only="));
    assert!(text.contains("clean_room_only="));
    assert!(!text.contains(&dir.to_string_lossy().into_owned()));
}

#[test]
fn shadow_audit_and_crash_diffs_are_privacy_safe() {
    let log = "profile=series-s internal=1280x720 output=1920x1080 upscaler=title scale_override=false\n\
               device hung C:\\Users\\Jane\\AppData\\game.log TOKEN=super-secret\n";
    let csv = good_csv();
    let audit = format_audit_diff(
        &LegacyAuditView {
            overall: "HOLD",
            finding_count: 1,
            manual_review: true,
            crash_code: Some("gpu_device_hung"),
            frames: 2,
            completed: true,
            console: "series-s",
            cold_log: "",
            measured_log: log,
            game_exit_code: Some(0),
            watchdog: false,
        },
        Some(csv),
    );
    assert!(audit.contains("clean-room-shadow audit:"));
    assert!(audit.contains("legacy: overall=HOLD"));
    assert!(audit.contains("manual_review=true"));
    assert!(audit.contains("clean_room:"));
    assert!(audit.contains("baseline=pass"));
    assert!(audit.contains("device_or_driver_loss"));
    assert!(!audit.contains("Jane"));
    assert!(!audit.contains("super-secret"));
    assert!(!audit.contains("C:\\Users"));

    let crash = format_crash_diff(
        log,
        Some(0),
        false,
        Some(csv),
        true,
        Some("gpu_device_hung"),
    );
    assert!(crash.contains("clean-room-shadow crash:"));
    assert!(crash.contains("legacy: crash=gpu_device_hung"));
    assert!(crash.contains("crash_agree=true"));
    assert!(!crash.contains("Jane"));

    let scrubbed = privacy_safe("open C:\\Users\\Bob\\secret.txt and /home/bob/game.log");
    assert!(!scrubbed.contains("Bob"));
    assert!(!scrubbed.contains("bob"));
    let twice = super::crash::scrub_pii("C:\\Users\\Bob\\a C:\\Users\\Bob\\b /home/bob/c /home/bob");
    assert_eq!(twice, "C:\\Users\\<user>\\a C:\\Users\\<user>\\b /home/<user>/c /home/<user>");
}

#[test]
fn snapshot_probe_downgrade_stays_intact_for_shadow_callers() {
    let probe = SnapshotProbe::new(live_snapshot());
    let snapshot = probe.probe(&IoBudget::default()).unwrap();
    assert_eq!(snapshot.provenance.source, CapabilitySource::RecordedFixture);
}

fn pe_bytes() -> Vec<u8> {
    let mut bytes = vec![0u8; 0xA0];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    bytes[0x3c] = 0x40;
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    bytes[0x48..0x4c].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    bytes[0x40 + 24 + 56..0x40 + 24 + 60].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    bytes
}

fn shadow_g1b_view<'a>(cold_log: &'a str, measured_log: &'a str) -> LegacyAuditView<'a> {
    LegacyAuditView {
        overall: "REJECT", finding_count: 3, manual_review: true,
        crash_code: None, frames: 2, completed: true, console: "series-s",
        cold_log, measured_log, game_exit_code: Some(0), watchdog: false,
    }
}

#[test]
fn shadow_g1b_overrides_missing_baseline_in_either_phase() {
    let event = "\x1b[2mlarp_gpu::shader_replace\x1b[0m: shader replaced \x1b[3mhash\x1b[0m=\"abc\"";
    for view in [shadow_g1b_view(event, ""), shadow_g1b_view("", event)] {
        let diff = format_audit_diff(&view, Some(good_csv()));
        assert!(diff.contains("clean_room: overall=FAIL baseline=hold"), "{diff}");
        assert!(diff.contains("receipt=absent g1b=fail"));
        assert!(diff.contains("overall_agree=true"));
    }
}

#[test]
fn shadow_missing_baseline_without_replacement_stays_on_hold() {
    for log in ["", "shader replacements: off", "no shader replaced", "shader replaced=false"] {
        let diff = format_audit_diff(&shadow_g1b_view("", log), Some(good_csv()));
        assert!(diff.contains("clean_room: overall=HOLD baseline=hold"), "{diff}");
        assert!(diff.contains("receipt=absent g1b=no_evidence"));
    }
}

#[test]
fn partial_larp_settings_do_not_establish_internal_resolution() {
    for resolution in ["resolution  the title's output size this run: 1920x1080 from LARP_RESOLUTION",
                       "ui layout   output 1920x1080; UI plane 3840x2160"] {
        let log = format!("{resolution}\nsettings upscaler=Game Default (TAAU), taa=2\nupscaler=off (LARP_UPSCALER), mode=1\nfeatures=[series_s,1920x1080]");
        let diff = format_audit_diff(&shadow_g1b_view("", &log), Some(good_csv()));
        assert!(diff.contains("overall=HOLD baseline=hold") && diff.contains("receipt=absent"), "{diff}");
        assert!(diff.contains("partial: profile=series_s output=1920x1080 upscaler=\"Game Default (TAAU)\" upscaler_override=\"off\""), "{diff}");
    }
}

#[test]
fn dropped_draws_weight_each_reading_across_phases() {
    let warm = "dropped per frame: 3 without a host pipeline\ndropped per frame: 0 without a host pipeline";
    let measured = "dropped per frame: 0 without a host pipeline, 12 indirect executions";
    for (a,b,expected) in [
        (warm, measured, "warmup_count=2 avg=1.5000 measured_count=1 avg=0.0000"),
        (measured, warm, "warmup_count=1 avg=0.0000 measured_count=2 avg=1.5000"),
    ] {
        let diff = format_audit_diff(&shadow_g1b_view(a,b), Some(good_csv()));
        assert!(diff.contains(expected) && diff.contains("combined_count=3 avg=1.0000"), "{diff}");
    }
}

mod parity {
    use super::*;
    use crate::clean_room::{gates::GateVerdict::*, mesh, rt, sync};

    const RT: &str = "RT: 10s refused builds=0 instance_misses=0 skipped_total=0 why_sum=2 blas=0/0 tlas=2/3 geom=0/0/0 remap_active_misses=0 lru_evicted=0";
    const SYNC: &str = "waits_passed_unmet=0 forced_submissions=0 presents_waited_unmet=0";
    const MESH: &str = "loops_stopped=0 DEFAULT_LOOP_LIMIT=0 mesh_yz_ignored=0 indirect_dropped=0 DispatchMesh: 3 ExecuteIndirect=4";

    #[test]
    fn rt_memory_and_exclusions() {
        assert_eq!(rt::evaluate(RT, ""), Hold);
        for mem in ["arena=2 (8 MB)", "structures_mb=1", "slab_mb=2", "rt mem: 1 MiB", "rt memory: 4 MiB"] {
            assert_eq!(rt::evaluate(RT, mem), Pass);
        }
        assert_eq!(rt::evaluate(&format!("{RT} slab_mb=5"), "structures_mb=0"), Hold);
        assert_eq!(rt::evaluate(RT, "detile_vram=on=yes n=1 mb=2 refused=8 slab_mb=2"), Pass);
        assert_eq!(rt::evaluate(&RT.replace("RT: 10s", ""), "slab_mb=1"), Pass);
    }

    #[test]
    fn rt_violations_win_without_memory() {
        for fault in ["refused=3)", "geom=0/2/0", "why_sum=3 blas=0/0 tlas=2/3",
                      "missing_source_ops=1", "dispatches_dropped_not_ready=1"] {
            assert_eq!(rt::evaluate(RT, fault), Fail, "{fault}");
        }
    }

    #[test]
    fn sync_requires_completed_integer_evidence() {
        assert_eq!(sync::evaluate(SYNC, true, 2), Pass);
        assert_eq!(sync::evaluate(SYNC, false, 2), Hold);
        assert_eq!(sync::evaluate(SYNC, true, 1), Hold);
        assert_eq!(sync::evaluate(&SYNC.replace("=0", "=0.0"), true, 2), Hold);
        assert_eq!(sync::evaluate("unmet_waits=0", true, 2), Hold);
    }

    #[test]
    fn sync_warnings_and_bypasses() {
        assert_eq!(sync::evaluate("unmet_wait_rate=0.00", true, 2), Hold);
        assert_eq!(sync::evaluate("unmet_wait_rate=0.25", true, 2), Fail);
        for text in ["forced_wait", "held submission runs anyway", "a wait on the presenting queue was not met", "unmet_waits=1"] {
            assert_eq!(sync::evaluate(text, false, 0), Fail);
        }
    }

    #[test]
    fn mesh_distinguishes_clamps_and_drops() {
        assert_eq!(mesh::evaluate(MESH, ""), Pass);
        assert_eq!(mesh::evaluate(MESH, "hardware_limit_clamps=1"), Hold);
        assert_eq!(mesh::evaluate(MESH, "internal_caps=1"), Fail);
        assert_eq!(mesh::evaluate(MESH, "dropped_indirect_per_frame=24"), Fail);
        assert_eq!(mesh::evaluate(MESH, "dropped_indirect_per_frame=0"), Pass);
        assert_eq!(mesh::evaluate("", &MESH.replace("=4", "=0")), Hold);
    }

    #[test]
    fn shadow_phase_and_precedence() {
        for marker in ["geom=0/1", "forced_wait", "loop_abort=1"] {
            let diff = format_audit_diff(&shadow_g1b_view("", marker), Some(good_csv()));
            assert!(diff.contains("overall=FAIL baseline=hold"), "{diff}");
        }
        let diff = format_audit_diff(&shadow_g1b_view("forced_wait", ""), Some(good_csv()));
        assert!(diff.contains("overall=HOLD baseline=hold"));
    }

    #[test]
    fn mothercore_rt_parser_extracts_structured_counters_and_skips_non_mothercore() {
        assert_eq!(rt::parse_mothercore_rt("no rt lines", "still nothing"), None);

        let clean = "\
RT: 10s: builds=120, updates=45, tlas=2, extra=1, refused=0, instance_misses=0, dispatches_dropped_not_ready=0\n\
RT: 10s: builds=0, updates=0, tlas=0, extra=0, refused=0, instance_misses=0, dispatches_dropped_not_ready=0\n\
readback #1: ok\n";
        let stats = rt::parse_mothercore_rt("", clean).expect("mothercore stats");
        assert_eq!(stats.schema, "mothercore-rt-v1");
        assert_eq!((stats.rt_windows, stats.rt_nonzero_windows), (2, 1));
        assert_eq!((stats.peak_builds, stats.peak_tlas), (120, 2));
        assert_eq!(stats.readback_cfg_lines, 1);
        assert!(stats.equivalence_all_zero);

        let faulty = "\
RT: 10s: builds=50, updates=10, tlas=1, refused=2, instance_misses=3, dispatches_dropped_not_ready=1\n\
RT: 10s: builds=60, updates=12, tlas=2, refused=0, instance_misses=4, dispatches_dropped_not_ready=2\n\
updates_without_source=5 copies_without_source=1 title_failed_allocations=2 not_ready_skips=7\n\
readback #2: ok\n";
        let f = rt::parse_mothercore_rt(clean, faulty).expect("faulty stats");
        assert_eq!((f.rt_windows, f.rt_nonzero_windows), (4, 3));
        assert_eq!((f.peak_refused, f.refused_bad), (2, 1));
        assert_eq!((f.instance_misses_max, f.sum_instance_misses), (4, 7));
        assert_eq!((f.dispatches_dropped_not_ready_max, f.sum_dispatches_dropped_not_ready), (2, 3));
        assert_eq!(f.updates_without_source_max, 5);
        assert_eq!(f.copies_without_source_max, 1);
        assert_eq!(f.title_failed_allocations_max, 2);
        assert_eq!(f.not_ready_skips_max, 7);
        assert_eq!(f.readback_cfg_lines, 2);
        assert!(!f.equivalence_all_zero);
    }

    #[test]
    fn extract_crash_summary_orders_dedups_filters_advisor_and_caps() {
        use crate::clean_room::crash::extract_crash_summary;
        assert_eq!(extract_crash_summary(&["", "all good"]), None);

        let log = "\
[ADVISOR] default heap can cause 0x887A0005 in fake.dll\n\
\u{1b}[31mDXGI_ERROR_DEVICE_HUNG\u{1b}[0m at 0x887A0006 in d3d12.dll (dxgi_error_device_hung)\n\
secondary VK_ERROR_DEVICE_LOST inside game.exe and D3D12.DLL\n";
        assert_eq!(
            extract_crash_summary(&[log]).as_deref(),
            Some("VK_ERROR_DEVICE_LOST, game.exe, D3D12.DLL, DXGI_ERROR_DEVICE_HUNG, 0x887A0006")
        );

        let many: String = format!(
            "FATAL: {}",
            (0..20).map(|i| format!("mod{i}.dll ")).collect::<String>()
        );
        let capped = extract_crash_summary(&[&many]).unwrap();
        assert_eq!(capped.split(", ").count(), 12);

        let huge = format!("FATAL: {}0xDEADBEEF", format!("{}.dll ", "a".repeat(120)).repeat(6));
        let clipped = extract_crash_summary(&[&huge]).unwrap();
        assert!(clipped.chars().count() <= 500);
    }

    #[test]
    fn extract_crash_summary_ignores_startup_lines_and_captures_tail_crash() {
        use crate::clean_room::crash::extract_crash_summary;
        let startup_only = "\
[0.1s] loaded winmm.dll at 0x142322ec\n\
[0.2s] timer init complete (0x144e4e01)\n\
[0.3s] loaded rpcrt4.dll for local IPC\n\
[0.4s] loaded SDL3.dll input backend\n\
[0.5s] mapped arena flags=0x80000000 size=0x20000000\n\
[0.6s] loaded amdxc64.dll driver module\n\
[0.7s] adapter probe returned 0x80070057\n\
[0.8s] optional query DXGI_ERROR_INVALID_CALL ignored\n\
[0.9s] shader cache base 0x21ab0000\n\
[1.0s] descriptor pool base 0x2a646130\n\
[1.1s] audio device opened at 48000 Hz\n\
[1.2s] display mode 1920x1080@60\n\
[1.3s] swapchain configured with 3 buffers\n\
[1.4s] pipeline cache warmed in 140 ms\n\
[1.5s] input polling active\n\
[1.6s] loading route manifest\n\
[1.7s] route manifest ready\n\
[1.8s] frame pacing monitor active\n\
[1.9s] warmup tick 1 complete\n\
[2.0s] warmup tick 2 complete\n\
[2.1s] warmup tick 3 complete\n\
[2.2s] entering measured window\n";
        assert_eq!(extract_crash_summary(&[startup_only]), None);

        let with_crash = format!(
            "{startup_only}\
FATAL: DXGI_ERROR_DEVICE_HUNG (0x887A0006) in mothercore.exe\n\
Faulting module: d3d12.dll\n"
        );
        let summary = extract_crash_summary(&[&with_crash]).expect("tail crash summary");
        for expected in ["DXGI_ERROR_DEVICE_HUNG", "0x887A0006", "mothercore.exe", "d3d12.dll"] {
            assert!(summary.contains(expected), "missing {expected} in {summary}");
        }
        for unexpected in [
            "winmm.dll",
            "rpcrt4.dll",
            "SDL3.dll",
            "amdxc64.dll",
            "0x142322ec",
            "DXGI_ERROR_INVALID_CALL",
        ] {
            assert!(!summary.contains(unexpected), "unexpected {unexpected} in {summary}");
        }
    }
}

fn live_capability_json(captured_at_unix_ms: u64, source: &str) -> String {
    format!(
        "{{\"os\":\"windows x86_64\",\"gpu_vendor\":\"fixture-vendor\",\"gpu_device\":\"fixture-device\",\"driver_version\":\"0.0\",\"d3d12\":true,\"vulkan\":true,\"openxr\":true,\"capture_tool_present\":true,\"source\":\"{source}\",\"captured_at_unix_ms\":{captured_at_unix_ms},\"adapter_id\":\"live-adapter\"}}"
    )
}

#[test]
fn runner_report_started_game_is_observed_topology() {
    let report = "\
[   0.0 s] process 25528 started\n\
[   1.0 s] the game is the started process 25528 (larp-rtx.exe)\n\
[ 592.0 s] the game's exit code is 0x0\n";
    let observed = parse_runner_report(report, Some(good_csv()), Some(title())).unwrap();
    assert_eq!(observed.source, TopologySource::Observed);
    assert_eq!(observed.started_pid, 25528);
    assert_eq!(observed.game_pid, Some(25528));
    assert_eq!(resolve_title_process(25528, &observed.tree).unwrap(), 25528);
    assert_eq!(
        observed.tree.iter().find(|node| node.pid == 25528).and_then(|node| node.exit_code),
        Some(0)
    );
}

#[test]
fn runner_report_launcher_handoff_tracks_child_title() {
    let report = "\
[   0.0 s] process 17304 started\n\
[   0.1 s] the build has started process 23648 (ReVIve.exe)\n\
[   1.0 s] the game is process 23648 (ReVIve.exe): it has loaded the title, and it comes from the started process 17304\n\
[  22.0 s] process 17304 (victory.exe) has ended with exit code 0x0\n\
[  22.0 s] process 23648 (ReVIve.exe) has ended with exit code 0x0\n";
    let observed = parse_runner_report(report, None, Some(title())).unwrap();
    assert_eq!(observed.source, TopologySource::Observed);
    assert_eq!(observed.started_pid, 17304);
    assert_eq!(resolve_title_process(17304, &observed.tree).unwrap(), 23648);
}

#[test]
fn flight_folder_report_is_observed_and_missing_report_stays_inferred() {
    let dir = std::env::temp_dir().join("meridian-clean-room-topology");
    let run = dir.join("measured").join("run");
    let _ = fs::create_dir_all(&run);
    fs::write(
        run.join("report.txt"),
        "[   0.0 s] process 18024 started\n\
         [   9.6 s] the game is process 24124 (darner.exe): it has loaded the title, and it comes from the started process 18024\n",
    )
    .unwrap();
    let observed = observe_flight_topology(&dir, Some(title()), &IoBudget::default()).unwrap();
    assert_eq!(observed.source, TopologySource::Observed);
    assert_eq!(observed.game_pid, Some(24124));

    let empty = std::env::temp_dir().join("meridian-clean-room-topology-empty");
    let _ = fs::create_dir_all(&empty);
    assert!(observe_flight_topology(&empty, Some(title()), &IoBudget::default()).is_none());
}

#[test]
fn supplied_fresh_live_result_clears_unlinked_hold() {
    let json = live_capability_json(super::capability::now_unix_ms(), "live_probe");
    let snapshot = probe_supplied_or_unlinked(Some(&json), &IoBudget::default()).unwrap();
    assert_eq!(snapshot.provenance.source, CapabilitySource::LiveProbe);
    assert!(is_live_telemetry(&snapshot));
    let probe = SuppliedLiveProbe::accept(live_snapshot(), Duration::from_secs(60)).unwrap();
    let dir = std::env::temp_dir().join("meridian-clean-room-live-probe");
    let _ = fs::create_dir_all(&dir);
    let game = dir.join("game.exe");
    let build = dir.join("build.exe");
    fs::write(&game, pe_bytes()).unwrap();
    fs::write(&build, pe_bytes()).unwrap();
    let report = run_shadow_preflight(&build, &game, &probe);
    assert!(!report
        .findings
        .iter()
        .any(|finding| finding.code == "live_probe_unlinked"));
    let live = report.capability.as_ref().expect("supplied live snapshot");
    assert_eq!(live.provenance.source, CapabilitySource::LiveProbe);
    let text = format_preflight_diff(&[], &report);
    assert!(!text.contains("live_probe_unlinked"));
    assert!(text.contains("capability=LiveProbe"));
}

#[test]
fn stale_or_recorded_supply_keeps_unlinked_fallback() {
    let stale = live_capability_json(1, "live_probe");
    let hold = probe_supplied_or_unlinked(Some(&stale), &IoBudget::default()).unwrap_err();
    assert_eq!(hold.code, "live_probe_unlinked");

    let recorded = live_capability_json(super::capability::now_unix_ms(), "recorded_fixture");
    let hold = probe_supplied_or_unlinked(Some(&recorded), &IoBudget::default()).unwrap_err();
    assert_eq!(hold.code, "live_probe_unlinked");

    let hold = probe_supplied_or_unlinked(None, &IoBudget::default()).unwrap_err();
    assert_eq!(hold.code, "live_probe_unlinked");

    let mut unlabeled = live_snapshot();
    unlabeled.provenance.source = CapabilitySource::RecordedFixture;
    assert!(SuppliedLiveProbe::accept(unlabeled, Duration::from_secs(60)).is_err());
}

#[test]
fn shadow_live_probe_falls_back_when_nothing_is_supplied() {
    if std::env::var_os(super::capability::LIVE_CAPABILITY_ENV).is_some() {
        return;
    }
    let hold = ShadowLiveProbe.probe(&IoBudget::default()).unwrap_err();
    assert_eq!(hold.code, "live_probe_unlinked");
}
