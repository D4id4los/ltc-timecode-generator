use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Once;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use gui_engine::command::{AlertCommand, ConverterCommand, GuiCommand, OffloadCommand};
use gui_engine::engine::{
    engine_main_with_probe, engine_main_with_seams, EngineSeams, ScanCardsFn,
};
use gui_engine::offload::{OffloadFileInfo, SdCardInfo};
use gui_engine::state::AppStateSnapshot;
use gui_engine::{
    decode_ltc_from_wav, AudioEvent, DeviceNameSource, FaultKind, FfmpegCapabilities,
    HwDeviceCapabilities, JobKind, JobPhase, LtcDecodeStatus,
};

// ── Helpers ──────────────────────────────────────────────────────────────

const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

fn make_wav_cli(
    path: &Path,
    fps: f64,
    drop_frame: bool,
    duration: f64,
    sample_rate: u32,
) -> gui_engine::cli::Cli {
    gui_engine::cli::Cli {
        output_to_file: Some(path.to_string_lossy().to_string()),
        duration: Some(duration),
        fps,
        start_timecode: "01:00:00:00".to_string(),
        channel: "both".to_string(),
        volume: Some(0.5),
        sample_rate: Some(sample_rate),
        list_devices: false,
        headless: false,
        device: None,
        device_index: None,
        drop_frame,
        verbose: false,
        debug: false,
        decode: None,
        audio_stream: 0,
        audio_channel: 0,
        decoder: "builtin".to_string(),
        decode_fps: fps,
        decode_drop_frame: drop_frame,
        single_pass: false,
        context_frames: 3,
        list_timecodes: false,
        autostart: false,
        probe_caps: false,
    }
}

fn generate_wav(path: &Path, fps: f64, drop_frame: bool, duration: f64, sample_rate: u32) {
    let cli = make_wav_cli(path, fps, drop_frame, duration, sample_rate);
    gui_engine::cli::generate_wav(cli).expect("WAV generation failed");
}

fn fake_probe() -> FfmpegCapabilities {
    FfmpegCapabilities {
        has_ffmpeg: false,
        available_encoders: BTreeSet::new(),
        available_formats: BTreeSet::new(),
        error_message: None,
        ffmpeg_version: None,
        hw: HwDeviceCapabilities::default(),
    }
}

/// Ensure the test does not write to the real user config directory.
fn init_test_config() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = tempfile::TempDir::new().expect("tempdir for test config");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        // Windows ignores XDG_CONFIG_HOME (dirs uses SHGetKnownFolderPath),
        // so tests isolate config state there via this override instead.
        std::env::set_var("LTC_CONFIG_HOME", dir.path());
        let _ = Box::leak(Box::new(dir));
    });
}

/// Start engine, send commands, wait until a predicate is satisfied, return snapshot.
fn run_engine<F>(commands: Vec<GuiCommand>, use_libltc: bool, predicate: F) -> AppStateSnapshot
where
    F: Fn(&AppStateSnapshot) -> bool,
{
    init_test_config();

    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("gui-engine-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, use_libltc, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    for cmd in commands {
        tx.send(cmd).unwrap();
    }

    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snapshot: AppStateSnapshot = state.load().as_ref().clone();
        if predicate(&snapshot) {
            let final_snapshot: AppStateSnapshot = state.load().as_ref().clone();
            drop(tx);
            handle.join().expect("engine thread panicked");
            return final_snapshot;
        }
        if Instant::now() > deadline {
            panic!(
                "Timeout waiting for predicate (ltc_job={:?}, status={})",
                snapshot.job(JobKind::LtcDecode),
                snapshot.status.message()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

// ── Offload engine-test harness (PR-1/PR-2 seam) ─────────────────────────

/// Handle to a running test engine thread with injectable seams.
struct TestEngine {
    tx: mpsc::Sender<GuiCommand>,
    state: Arc<ArcSwap<AppStateSnapshot>>,
    handle: std::thread::JoinHandle<()>,
    /// Receiver of the engine→GUI audio-event channel (the engine forwards
    /// every drained `AudioEvent` through it, seam or not).
    event_rx: mpsc::Receiver<AudioEvent>,
}

impl TestEngine {
    fn shutdown(self) {
        let _ = self.tx.send(GuiCommand::Shutdown);
        self.handle.join().expect("engine thread panicked");
    }
}

/// Spawn the engine with the default seams except `scan_cards`.
fn spawn_engine_with_scan_seam(scan_cards: ScanCardsFn) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-seams-test".into())
        .spawn(move || {
            let seams = EngineSeams {
                ffmpeg_caps: Box::new(fake_probe),
                scan_cards,
                ..EngineSeams::default()
            };
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

/// Spawn the engine with default seams except `scan_cards` and `offload_copy`.
fn spawn_engine_with_seams(seams: EngineSeams) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-seams-test".into())
        .spawn(move || engine_main_with_seams(rx, state_clone, false, event_tx, seams))
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

/// Build a one-card seam whose files live in `mount_dir`.
fn static_scan_seam(card: SdCardInfo) -> ScanCardsFn {
    Arc::new(move |_cancel, _progress| Ok(vec![card.clone()]))
}

/// Poll the published snapshot until `predicate` holds; panic on timeout.
fn wait_for_snapshot<F>(
    state: &Arc<ArcSwap<AppStateSnapshot>>,
    what: &str,
    predicate: F,
) -> AppStateSnapshot
where
    F: Fn(&AppStateSnapshot) -> bool,
{
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snapshot = state.load().as_ref().clone();
        if predicate(&snapshot) {
            return state.load().as_ref().clone();
        }
        if Instant::now() > deadline {
            panic!("Timeout waiting for {what}; state: is_playing={} plan_error={:?} cards={} jobs_offload_scan={:?} jobs_offload_copy={:?} applied_seq={} recovery={}",
                snapshot.is_playing, snapshot.offload.plan_error, snapshot.offload.cards.len(),
                snapshot.jobs.get(&JobKind::OffloadScan).map(|j| j.phase()),
                snapshot.jobs.get(&JobKind::OffloadCopy).map(|j| j.phase()),
                snapshot.applied_command_seq, snapshot.audio_recovery_attempts);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Create a tempdir whose lifetime outlives the engine thread by leaking it,
/// returning the plain path (tests never clean up; OS does at exit).
fn make_persistent_dir(tag: &str) -> PathBuf {
    let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("tempdir ({tag}): {e}"));
    let path = dir.path().to_path_buf();
    Box::leak(Box::new(dir));
    path
}

/// Hand-built card fixture pointing at real files on disk.
fn make_card(mount: &Path, device_name: &str, file_names: &[&str]) -> SdCardInfo {
    use std::fs;
    let mut files = Vec::new();
    for name in file_names {
        let path = mount.join(name);
        let contents = format!("fake-wav-payload:{name}").into_bytes();
        fs::write(&path, &contents).expect("write card file");
        files.push(OffloadFileInfo {
            path: path.clone(),
            name: (*name).to_string(),
            size_bytes: contents.len() as u64,
            modified: Some(chrono::Local::now()),
        });
    }
    let total_bytes = files.iter().map(|f| f.size_bytes).sum();
    SdCardInfo {
        mount: mount.to_path_buf(),
        volume_label: "TESTVOL".to_string(),
        device_name: device_name.to_string(),
        name_source: DeviceNameSource::Manual,
        media_file_count: files.len(),
        total_bytes,
        files,
        selected: Vec::new(),
        selected_count: 0,
        selected_bytes: 0,
        issues: Vec::new(),
        volume_dirty: None,
        identity: None,
    }
}

/// Serialize tests that touch the persisted offload-parent config. All
/// tests in this binary share one leaked `XDG_CONFIG_HOME` (see
/// `init_test_config`), and `SetParentFolder` persists the parent — so an
/// engine spawned afterwards seeds it and the no-parent guard never fires.
/// Tests that write the parent hold the lock for their whole body; the
/// guard test holds it and deletes the config file before spawning its
/// engines. (Under nextest each test runs in its own process, where the
/// shared dir cannot leak; this lock closes the `cargo test` window.)
static OFFLOAD_CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn take_offload_config_lock() -> std::sync::MutexGuard<'static, ()> {
    OFFLOAD_CONFIG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Remove the persisted converter config so a fresh engine seeds no
/// offload parent. Callers must hold [`OFFLOAD_CONFIG_LOCK`].
fn delete_persisted_offload_parent() {
    if let Ok(base) = std::env::var("XDG_CONFIG_HOME") {
        let _ = std::fs::remove_file(
            std::path::Path::new(&base)
                .join("ltc-timecode-generator")
                .join("converter_config.json"),
        );
    }
}

// ── Cancel decode → re-decode succeeds (stale-event gating end-to-end) ──
//
// The stale-event gate itself is unit-tested as `job_event_is_stale` in
// `engine.rs` (unreachable end-to-end by design: the spawn guard prevents
// same-kind job overlap). This test exercises the observable effect of the
// gate through public commands: after cancelling decode 1 and re-decoding,
// the second job's success must not be clobbered by the first job's
// terminal event.

#[test]
fn test_cancel_decode_then_redecode_succeeds() {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("stale-gate-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    // Use a real WAV so ParseLtcWavFile actually spawns a job
    let dir = tempfile::TempDir::new().unwrap();
    let path1 = dir.path().join("stale1.wav");
    let path2 = dir.path().join("stale2.wav");
    generate_wav(&path1, 25.0, false, 0.5, 48000);
    generate_wav(&path2, 25.0, false, 0.5, 48000);

    // Start decoding file 1
    tx.send(GuiCommand::ParseLtcWavFile(
        path1.to_string_lossy().to_string(),
    ))
    .unwrap();

    // Wait until Running
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snap = state.load();
        if snap.job(JobKind::LtcDecode).phase() == JobPhase::Running {
            break;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for first decode to start running");
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Cancel + wait for Idle/Failed (thread winds down)
    tx.send(GuiCommand::CancelDecode).unwrap();

    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snap = state.load();
        if snap.job(JobKind::LtcDecode).phase() != JobPhase::Running {
            break;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for cancel to take effect");
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Now start decoding file 2
    tx.send(GuiCommand::ParseLtcWavFile(
        path2.to_string_lossy().to_string(),
    ))
    .unwrap();

    // Wait until the second decode succeeds
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snap = state.load();
        if snap.job(JobKind::LtcDecode).phase() == JobPhase::Succeeded {
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "timeout waiting for second decode to succeed (phase: {:?})",
                snap.job(JobKind::LtcDecode).phase()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let snap = state.load();
    assert!(
        snap.job(JobKind::LtcDecode).phase() == JobPhase::Succeeded,
        "second decode must succeed"
    );
    assert!(
        snap.decode.result.is_some(),
        "second decode must have produced a result (not clobbered by the cancelled job's terminal event)"
    );
    assert!(
        snap.decode.error.is_none(),
        "second decode must not carry the cancelled job's error"
    );

    drop(tx);
    handle.join().expect("engine thread panicked");
}

// ── Duplicate spawn rejection guard ─────────────────────────────────────

#[test]
fn test_duplicate_decode_rejected_while_running() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("dup_test.wav");
    generate_wav(&path, 25.0, false, 0.5, 48000);

    let snapshot = run_engine(
        vec![
            GuiCommand::ParseLtcWavFile(path.to_string_lossy().to_string()),
            GuiCommand::ParseLtcWavFile(path.to_string_lossy().to_string()),
        ],
        false,
        |s| s.job(JobKind::LtcDecode).phase() == JobPhase::Succeeded,
    );

    assert_eq!(
        snapshot.job(JobKind::LtcDecode).phase(),
        JobPhase::Succeeded,
        "expected decode to succeed after two identical commands (second rejected by guard)",
    );
    assert!(
        snapshot.decode.result.is_some(),
        "decode should have produced a result",
    );
}

// ── Duplicate group decode rejection via run_engine ─────────────────────

// ── Duplicate ProbeFileDurations rejection via run_engine ───────────────

// ── WAV round-trip tests (various FPS) ──────────────────────────────────

#[test]
fn test_wav_roundtrip_25fps() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("test_25fps.wav");
    generate_wav(&path, 25.0, false, 2.0, 48000);
    let result = decode_ltc_from_wav(&path, 25.0, false, None).expect("LTC decode failed");
    assert!(
        matches!(result.status, LtcDecodeStatus::Success),
        "expected Success, got {:?} (valid={})",
        result.status,
        result.valid_frames
    );
    assert!(
        result.valid_frames >= 48,
        "expected ~50 frames, got {}",
        result.valid_frames
    );
}

#[test]
fn test_wav_roundtrip_2997_df() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("test_2997df.wav");
    generate_wav(&path, 29.97, true, 3.0, 48000);
    let result = decode_ltc_from_wav(&path, 29.97, true, None).expect("LTC decode failed");
    assert!(
        !matches!(result.status, LtcDecodeStatus::Error { .. }),
        "expected no Error, got {:?} (valid={})",
        result.status,
        result.valid_frames
    );
}

// ── Engine MPSC: ParseLtcWavFile ────────────────────────────────────────

#[test]
fn test_engine_mpsc_parse_ltc_command() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("test_parse.wav");
    generate_wav(&path, 25.0, false, 1.0, 48000);

    let snapshot = run_engine(
        vec![GuiCommand::ParseLtcWavFile(
            path.to_string_lossy().to_string(),
        )],
        false,
        |s| s.job(JobKind::LtcDecode).phase() != JobPhase::Running && s.decode.result.is_some(),
    );

    assert!(
        snapshot.decode.result.is_some(),
        "expected ltc_decode_result to be Some"
    );
    let result = snapshot.decode.result.as_ref().unwrap();
    assert!(
        matches!(result.status, LtcDecodeStatus::Success),
        "expected Success, got {:?}",
        result.status
    );
    assert!(result.valid_frames > 0, "expected valid_frames > 0");
    assert!(snapshot.job(JobKind::LtcDecode).phase() != JobPhase::Running);
    assert!(snapshot.decode.error.is_none());
    assert!(snapshot.decode.generation > 0);
}

#[test]
fn test_engine_mpsc_parse_invalid_file() {
    let snapshot = run_engine(
        vec![GuiCommand::ParseLtcWavFile(
            "/tmp/nonexistent_ltc_test_file.wav".to_string(),
        )],
        false,
        |s| s.job(JobKind::LtcDecode).phase() != JobPhase::Running && s.decode.error.is_some(),
    );

    assert!(snapshot.decode.result.is_none());
    assert!(snapshot.decode.error.is_some());
    assert!(snapshot.job(JobKind::LtcDecode).phase() != JobPhase::Running);
}

// ── Clap command integration ────────────────────────────────────────────

#[test]
fn test_engine_clap_creates_log_entry() {
    let snapshot = run_engine(vec![GuiCommand::Clap], false, |s| s.clapper.clap_seq == 1);

    assert_eq!(
        snapshot.clapper.clap_seq, 1,
        "clap_seq must bump once per clap"
    );
    assert_eq!(
        snapshot.clapper.logs.len(),
        1,
        "expected 1 log entry after Clap"
    );
    let log = &snapshot.clapper.logs[0];
    assert_eq!(log.note, "Scene 1");
    assert!(
        log.timecode.contains(':'),
        "expected timecode in log, got {}",
        log.timecode
    );
    assert_eq!(log.id, 1);
}

#[test]
fn test_engine_multiple_claps_accumulate_logs() {
    let snapshot = run_engine(
        vec![GuiCommand::Clap, GuiCommand::Clap, GuiCommand::Clap],
        false,
        |s| s.clapper.clap_seq == 3,
    );

    assert_eq!(
        snapshot.clapper.clap_seq, 3,
        "clap_seq must be monotonic across claps"
    );
    assert_eq!(
        snapshot.clapper.logs.len(),
        3,
        "expected 3 log entries after 3 Claps"
    );
    // take auto-increments 3 times from 1
    assert_eq!(
        snapshot.clapper.take, 4,
        "take should be 4 after 3 Claps starting from 1"
    );
}

// ── Engine shutdown ─────────────────────────────────────────────────────

#[test]
fn test_engine_shutdown_via_command() {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("gui-engine-shutdown-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    // Give engine time to start its tick loop
    std::thread::sleep(Duration::from_millis(50));

    tx.send(GuiCommand::Shutdown).unwrap();

    // Engine should exit within a reasonable time
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if handle.is_finished() {
            break;
        }
        if Instant::now() > deadline {
            panic!("Engine thread did not shut down within 3 seconds via Shutdown command");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn test_engine_shutdown_via_channel_drop() {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("gui-engine-drop-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    std::thread::sleep(Duration::from_millis(50));

    drop(tx);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if handle.is_finished() {
            break;
        }
        if Instant::now() > deadline {
            panic!("Engine thread did not shut down within 3 seconds via channel drop");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ── Stepper commands via engine ─────────────────────────────────────────

// ── FPS selection ──────────────────────────────────────────────────────

// ── Theme commands ──────────────────────────────────────────────────────

// ── Decode result generation tracking ───────────────────────────────────

// ── State mutation commands ─────────────────────────────────────────────

// ── LTC decode stream/channel selection ──────────────────────────────────

// ── File duration probe ──────────────────────────────────────────────────

#[test]
fn test_engine_probe_file_durations_wav() {
    let dir = tempfile::TempDir::new().unwrap();
    let path1 = dir.path().join("ch1.wav");
    let path2 = dir.path().join("ch2.wav");

    init_test_config();

    // Create two WAVs with known durations
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    {
        let mut w = hound::WavWriter::create(&path1, spec).unwrap();
        for _ in 0..96000 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
    }
    {
        let mut w = hound::WavWriter::create(&path2, spec).unwrap();
        for _ in 0..48000 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("gui-engine-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    tx.send(GuiCommand::ProbeFileDurations(vec![
        path1.clone(),
        path2.clone(),
    ]))
    .unwrap();

    // Poll until both durations appear in the snapshot
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let snapshot: AppStateSnapshot = state.load().as_ref().clone();
        if snapshot.file_durations.len() >= 2 {
            break;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for file durations");
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let snapshot: AppStateSnapshot = state.load().as_ref().clone();
    let dur1 = snapshot
        .file_durations
        .get(&path1)
        .expect("missing path1")
        .expect("path1 duration should be Some");
    let dur2 = snapshot
        .file_durations
        .get(&path2)
        .expect("missing path2")
        .expect("path2 duration should be Some");
    assert!(
        (dur1 - 2.0).abs() < 0.001,
        "expected 2.0s for path1, got {}",
        dur1
    );
    assert!(
        (dur2 - 1.0).abs() < 0.001,
        "expected 1.0s for path2, got {}",
        dur2
    );

    drop(tx);
    handle.join().expect("engine thread panicked");
}

#[test]
fn cancel_decode_clears_is_detecting() {
    let snapshot = run_engine(
        vec![
            GuiCommand::ParseLtcWavFile("/nonexistent/bogus_file_for_test.wav".to_string()),
            GuiCommand::CancelDecode,
        ],
        false,
        |s| {
            let phase = s.job(JobKind::LtcDecode).phase();
            phase != JobPhase::Running && s.decode.error.is_some()
        },
    );
    assert!(
        snapshot.job(JobKind::LtcDecode).phase() != JobPhase::Running,
        "CancelDecode should clear LtcDecode job phase"
    );
    assert!(
        matches!(
            snapshot.job(JobKind::LtcDecode).phase(),
            JobPhase::Idle | JobPhase::Cancelled,
        ),
        "cancelled single decode must end Idle (failed synchronously before spawning) or Cancelled"
    );
}

#[test]
fn cancel_decode_also_clears_group_detecting() {
    let snapshot = run_engine(
        vec![
            GuiCommand::DecodeLtcVideoGroup {
                paths: vec!["/nonexistent/bogus_clip_1.wav".to_string()],
                stream_index: 0,
                channel_index: 0,
            },
            GuiCommand::CancelDecode,
        ],
        false,
        // The group decode pre-populates a Running job status, so the eager
        // cancel deterministically lands in the Cancelled phase.
        |s| matches!(s.job(JobKind::LtcGroupDecode).phase(), JobPhase::Cancelled),
    );
    assert!(
        snapshot.job(JobKind::LtcGroupDecode).phase() != JobPhase::Running,
        "CancelDecode should clear LtcGroupDecode job phase"
    );
    assert!(
        snapshot.job(JobKind::LtcDecode).phase() != JobPhase::Running,
        "CancelDecode should clear LtcDecode job phase"
    );
    assert!(
        matches!(
            snapshot.job(JobKind::LtcGroupDecode).phase(),
            JobPhase::Idle | JobPhase::Cancelled,
        ),
        "cancelled group decode must end Idle or Cancelled, never Running/Failed/Succeeded"
    );
}

// ── Multi-chunk WAV decode progress ───────────────────────────────────────

#[test]
fn test_multi_chunk_decode_succeeds() {
    init_test_config();
    let dir = tempfile::TempDir::new().unwrap();
    // Generate a WAV large enough to span multiple decode chunks at default
    // DecodeConfig (50 MB / chunk).  At 48 kHz stereo 16-bit:
    //   bytes_per_mono = 4,  chunk_mono = 12.5 M
    //   310 s × 48000 = 14.88 M mono samples → 2 chunks
    let path = dir.path().join("multi_chunk_decode.wav");
    generate_wav(&path, 25.0, false, 310.0, 48000);

    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("gui-engine-multi-chunk-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    tx.send(GuiCommand::ParseLtcWavFile(
        path.to_string_lossy().to_string(),
    ))
    .unwrap();

    // Break on a terminal phase only: before the first publication
    // `job(kind)` returns an *idle* default, so `!= Running` alone would
    // false-pass inside the pre-start Idle window.
    let deadline = Instant::now() + Duration::from_secs(120);
    let (final_phase, final_fraction) = loop {
        let snapshot: AppStateSnapshot = state.load().as_ref().clone();
        let job = snapshot.job(JobKind::LtcDecode);
        if matches!(
            job.phase(),
            JobPhase::Succeeded | JobPhase::Failed | JobPhase::Cancelled
        ) {
            break (job.phase(), job.fraction());
        }
        if Instant::now() > deadline {
            panic!(
                "Timeout waiting for decode: phase={:?}, fraction={}",
                job.phase(),
                job.fraction(),
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    };

    assert_eq!(
        final_phase,
        JobPhase::Succeeded,
        "multi-chunk decode should succeed (final fraction={})",
        final_fraction,
    );

    drop(tx);
    handle.join().expect("engine thread panicked");
}
// ── Publish gating ──────────────────────────────────────────────────────

/// The engine's publish gate must store a new snapshot into the ArcSwap only
/// when the snapshot actually changed. If the gate ever degrades to an
/// unconditional store, the Arc pointer held by ArcSwap changes on every
/// 40 ms tick — which this test detects via `Arc::ptr_eq` between two
/// back-to-back loads during an idle phase.
#[test]
fn test_idle_engine_does_not_republish() {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("publish-gate-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    // Wait until the engine has published at least once (non-initial snapshot).
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            panic!("Timeout waiting for first publish");
        }
        // The FfmpegCapProbe finish (fake_probe) changes the snapshot, so a
        // published arc distinct from the initial one appears within a few
        // ticks. Detect "has published something" via the probe result.
        if state.load().ffmpeg_caps.is_some() {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // The two-stage probe keeps mutating state after the stage-1 publish:
    // the HwValidate job's terminal transition is the last guaranteed change,
    // so idleness can only be asserted once it has settled.
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            panic!("Timeout waiting for HwValidate job to settle");
        }
        if state
            .load()
            .jobs
            .get(&JobKind::HwValidate)
            .map(|j| {
                matches!(
                    j.phase(),
                    JobPhase::Succeeded | JobPhase::Cancelled | JobPhase::Failed
                )
            })
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Snapshot is now idle/static — several ticks must NOT store a new Arc.
    let before = state.load_full();
    std::thread::sleep(Duration::from_millis(150));
    let after = state.load_full();
    assert!(
        Arc::ptr_eq(&before, &after),
        "idle engine must skip stores when the snapshot is unchanged",
    );

    // A state change must publish again.
    tx.send(GuiCommand::Clap).unwrap();
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            panic!("Timeout waiting for republish after Clap");
        }
        if !Arc::ptr_eq(&before, &state.load_full()) {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    drop(tx);
    handle.join().expect("engine thread panicked");
}

// ── Applied-command ack counter ──────────────────────────────────────────

/// Every drained command bumps `applied_command_seq` and forces a publish —
/// including idempotent writes that would otherwise be gated by the
/// structural-PartialEq publish skip.
#[test]
fn test_applied_command_seq_counts_commands() {
    let snapshot = run_engine(
        vec![
            GuiCommand::SetFpsIndex(0),           // seq 1 — value change
            GuiCommand::SetLtcVolume(0.25),       // seq 2 — idempotent vs default 0.25
            GuiCommand::SetBeepFrequency(1234.0), // seq 3 — value change
        ],
        false,
        |s| {
            s.applied_command_seq >= 3
                && s.fps_index == 0
                && s.ltc_volume == 0.25
                && s.beep_frequency == 1234.0
        },
    );
    assert_eq!(snapshot.applied_command_seq, 3);
}

/// An idle engine (no commands) must keep `applied_command_seq` at zero and
/// never republish — the counter must not break the publish gate.
#[test]
fn test_applied_command_seq_stays_zero_when_idle() {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);

    let handle = std::thread::Builder::new()
        .name("idle-seq-test".into())
        .spawn(move || {
            let (event_tx, _event_rx) = mpsc::channel();
            engine_main_with_probe(rx, state_clone, false, event_tx, fake_probe);
        })
        .expect("failed to spawn engine thread");

    // Drop the sender right away: no commands are ever sent. Wait a few
    // ticks, then check the counter and pointer stability.
    std::thread::sleep(Duration::from_millis(150));
    let snapshot = state.load_full();
    assert_eq!(snapshot.applied_command_seq, 0);

    drop(tx);
    handle.join().expect("engine thread panicked");
}

// ── Publish-gate regression: idle ticks must not re-publish ────────────

// ── PR-1 canary: fake scan seam reaches the published snapshot ───────────

#[test]
fn fake_scan_reaches_snapshot() {
    let mount = make_persistent_dir("offload-canary-mount");
    let card = make_card(&mount, "TESTCAM", &["CLIP001.wav", "CLIP002.wav"]);
    let engine = spawn_engine_with_scan_seam(static_scan_seam(card));

    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    let snap = wait_for_snapshot(&engine.state, "OffloadScan to succeed", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });

    assert_eq!(snap.offload.cards.len(), 1, "fake card must reach snapshot");
    assert_eq!(snap.offload.cards[0].device_name, "TESTCAM");
    // on_offload_scan_finished applies the default (latest-day) selection.
    assert_eq!(
        snap.offload.cards[0].selected_count, 2,
        "default selection applied on scan finish"
    );
    engine.shutdown();
}

// ── PR-2: engine offload integration tests ───────────────────────────────

/// Build a card from files that already exist on disk (sizes from metadata).
fn card_for_existing_files(mount: &Path, device_name: &str, file_names: &[&str]) -> SdCardInfo {
    let mut files = Vec::new();
    for name in file_names {
        let path = mount.join(name);
        let meta =
            std::fs::metadata(&path).unwrap_or_else(|e| panic!("stat {}: {e}", path.display()));
        files.push(OffloadFileInfo {
            path: path.clone(),
            name: (*name).to_string(),
            size_bytes: meta.len(),
            modified: meta.modified().ok().map(|t| t.into()),
        });
    }
    let total_bytes = files.iter().map(|f| f.size_bytes).sum();
    SdCardInfo {
        mount: mount.to_path_buf(),
        volume_label: "TESTVOL".to_string(),
        device_name: device_name.to_string(),
        name_source: DeviceNameSource::Manual,
        media_file_count: files.len(),
        total_bytes,
        files,
        selected: Vec::new(),
        selected_count: 0,
        selected_bytes: 0,
        issues: Vec::new(),
        volume_dirty: None,
        identity: None,
    }
}

/// A panicking offload copy job surfaces as an engine-owned alert that
/// survives until the GUI dismisses it by id.
#[test]
fn panicking_offload_job_raises_alert_until_dismissed() {
    let _config_lock = take_offload_config_lock();
    let mount = make_persistent_dir("offload-panic-mount");
    let dest = make_persistent_dir("offload-panic-dest");
    let clip = mount.join("CLIP001.wav");
    generate_wav(&clip, 25.0, false, 0.2, 48000);
    let card = card_for_existing_files(&mount, "TESTCAM", &["CLIP001.wav"]);

    let engine = spawn_engine_with_seams(EngineSeams {
        ffmpeg_caps: Box::new(fake_probe),
        scan_cards: static_scan_seam(card),
        offload_copy: Arc::new(|_, _, _, _| panic!("probe panic")),
        ..EngineSeams::default()
    });
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    wait_for_snapshot(&engine.state, "OffloadScan success", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentFolder(
            dest.clone(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            0, true,
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();

    let expected = FaultKind::JobPanic {
        job: JobKind::OffloadCopy,
    };
    let snap = wait_for_snapshot(&engine.state, "JobPanic alert", |s| {
        s.alerts.iter().any(|a| a.kind == expected)
    });
    let alert = snap
        .alerts
        .iter()
        .find(|a| a.kind == expected)
        .expect("JobPanic alert is present");
    assert_eq!(alert.occurrences, 1);
    let id = alert.id;
    // The alert is still there on a later snapshot: nothing auto-clears it.
    let snap = wait_for_snapshot(&engine.state, "OffloadCopy failed", |s| {
        s.jobs
            .get(&JobKind::OffloadCopy)
            .map(|j| j.phase() == JobPhase::Failed)
            .unwrap_or(false)
    });
    assert!(snap.alerts.iter().any(|a| a.id == id));

    engine
        .tx
        .send(GuiCommand::Alert(AlertCommand::Dismiss(id)))
        .unwrap();
    wait_for_snapshot(&engine.state, "alerts dismissed", |s| s.alerts.is_empty());
    engine.shutdown();
}

#[test]
fn engine_start_raises_previous_crash_alert_from_config_dir() {
    init_test_config();
    let reports = gui_engine::crash_report::crash_reports_dir().expect("isolated config dir");
    std::fs::create_dir_all(&reports).expect("create crash-reports dir");
    // Unique name: the config temp directory is shared per test binary.
    let path = reports.join(format!(
        "crash-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::write(
        &path,
        "LTC Timecode Generator crash report\nversion: 0.0.0\nbuild: debug\nos: test test\n\
         time: 2026-12-27T10:00:00+00:00\nthread: gui-engine\nlocation: a.rs:1:2\n\
         message: integration probe\nbacktrace:\nframe 0\n",
    )
    .expect("plant crash report");
    let dismissed = path.with_file_name(format!(
        "{}.dismissed",
        path.file_name()
            .and_then(|n| n.to_str())
            .expect("planted name")
    ));

    let engine = spawn_engine_with_seams(EngineSeams {
        ffmpeg_caps: Box::new(fake_probe),
        ..EngineSeams::default()
    });
    let expected = FaultKind::PreviousCrash { path: path.clone() };
    let snap = wait_for_snapshot(&engine.state, "PreviousCrash alert", |s| {
        s.alerts.iter().any(|a| a.kind == expected)
    });
    let alert = snap
        .alerts
        .iter()
        .find(|a| a.kind == expected)
        .expect("PreviousCrash alert is present");
    assert_eq!(alert.occurrences, 1);
    assert!(alert.detail.contains("message: integration probe"));
    engine
        .tx
        .send(GuiCommand::Alert(AlertCommand::Dismiss(alert.id)))
        .unwrap();
    wait_for_snapshot(&engine.state, "alerts dismissed", |s| s.alerts.is_empty());
    engine.shutdown();

    assert!(dismissed.exists(), "the report was renamed");
    std::fs::remove_file(&dismissed).expect("clean up planted report");
}

#[test]
fn test_offload_happy_path_scan_select_copy() {
    let _config_lock = take_offload_config_lock();
    let mount = make_persistent_dir("offload-happy-mount");
    let dest = make_persistent_dir("offload-happy-dest");

    // Real (tiny) WAVs so the post-scan DurationProbe reports actual values.
    let p1 = mount.join("CLIP001.wav");
    let p2 = mount.join("CLIP002.wav");
    generate_wav(&p1, 25.0, false, 0.2, 48000);
    generate_wav(&p2, 25.0, false, 0.2, 48000);
    let card = card_for_existing_files(&mount, "TESTCAM", &["CLIP001.wav", "CLIP002.wav"]);

    let engine = spawn_engine_with_scan_seam(static_scan_seam(card));
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    let snap = wait_for_snapshot(&engine.state, "OffloadScan success", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    let version_before = snap.offload.last_offload_version;

    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentFolder(
            dest.clone(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentName(
            "day1".into(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            0, true,
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();

    let snap = wait_for_snapshot(&engine.state, "OffloadCopy success", |s| {
        s.jobs
            .get(&JobKind::OffloadCopy)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
            && s.offload.completed_devices.contains(&"TESTCAM".to_string())
    });

    // Destination layout: dest/<parent_name>/<device>/<filename>, byte-identical.
    let dev_dir = dest.join("day1").join("TESTCAM");
    for name in ["CLIP001.wav", "CLIP002.wav"] {
        let copied = dev_dir.join(name);
        let src = mount.join(name);
        assert!(copied.is_file(), "missing copy: {}", copied.display());
        assert_eq!(
            std::fs::read(&copied).unwrap(),
            std::fs::read(&src).unwrap(),
            "copied bytes differ for {name}"
        );
    }

    assert_eq!(snap.offload.completed_devices, vec!["TESTCAM".to_string()]);
    assert_eq!(
        snap.offload.last_offload_parent,
        Some(dev_dir.parent().unwrap().to_path_buf())
    );
    assert_eq!(
        snap.offload.last_offload_version,
        version_before + 1,
        "completion bumps the handoff version"
    );

    let totals = snap
        .offload
        .device_totals
        .iter()
        .find(|t| t.name == "TESTCAM")
        .expect("device totals for TESTCAM");
    assert_eq!(totals.files_total, 2);
    assert_eq!(totals.bytes_total, snap.offload.cards[0].selected_bytes);

    // DurationProbe items (spawned by on_offload_scan_finished) filled durations.
    wait_for_snapshot(&engine.state, "file durations populated", |s| {
        s.offload.file_durations.contains_key(&p1) && s.offload.file_durations.contains_key(&p2)
    });
    let snap = engine.state.load().as_ref().clone();
    assert!(
        snap.offload.file_durations[&p1].is_some(),
        "WAV duration should probe successfully"
    );
    assert!(snap.offload.file_durations[&p2].is_some());

    engine.shutdown();
}

#[test]
fn test_offload_copy_failure_completes_with_no_devices() {
    let _config_lock = take_offload_config_lock();
    // NOTE: a per-file copy failure does NOT fail the job — the job-level
    // contract is "Succeeded with the list of completed devices" (per-device
    // failure lives in the unit state). This test pins that contract: the
    // copy fails at read time, no device completes, nothing is version-bumped
    // into a "delivered" state, and the engine stays healthy.
    let mount = make_persistent_dir("offload-fail-mount");
    let dest = make_persistent_dir("offload-fail-dest");
    let card = make_card(&mount, "VANISH", &["gone1.wav", "gone2.wav"]);
    // The card snapshot retains sizes, so the plan builds fine — but the
    // sources are deleted before the copy starts.
    std::fs::remove_file(mount.join("gone1.wav")).unwrap();
    std::fs::remove_file(mount.join("gone2.wav")).unwrap();

    let engine = spawn_engine_with_scan_seam(static_scan_seam(card));
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    wait_for_snapshot(&engine.state, "scan success", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });

    let version_before = engine.state.load().offload.last_offload_version;
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentFolder(dest)))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            0, true,
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();

    let snap = wait_for_snapshot(&engine.state, "OffloadCopy terminal", |s| {
        matches!(
            s.jobs.get(&JobKind::OffloadCopy).map(|j| j.phase()),
            Some(JobPhase::Succeeded) | Some(JobPhase::Failed) | Some(JobPhase::Cancelled)
        )
    });

    assert!(
        snap.offload.completed_devices.is_empty(),
        "no device may complete when every file fails to copy"
    );
    // Desired: the offload→converter handoff only fires when the destination
    // actually received files. Zero completed devices = no handoff.
    assert_eq!(
        snap.offload.last_offload_version, version_before,
        "no handoff version bump when zero devices completed"
    );
    assert!(
        snap.offload.last_offload_parent.is_none(),
        "handoff must not point at an empty destination"
    );
    let dev_dir = snap
        .offload
        .parent_folder
        .as_ref()
        .unwrap()
        .join(&snap.offload.parent_name)
        .join("VANISH");
    assert!(
        !dev_dir.join("gone1.wav").exists(),
        "no partial file may survive as a deliverable"
    );

    // Engine alive and publishable afterwards: a no-op command is acked.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentName(
            "post-fail".into(),
        )))
        .unwrap();
    wait_for_snapshot(&engine.state, "engine alive after failure", |s| {
        s.offload.parent_name == "post-fail"
    });

    engine.shutdown();
}

#[test]
fn test_offload_cancel_during_scan() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mount = make_persistent_dir("offload-cancel-mount");
    let card = make_card(&mount, "TESTCAM", &["a.wav"]);

    // First scan blocks, polling the job's cancel token; the seam returns a
    // card only on the second scan. Avoids racing a real (too-fast) copy.
    let first_scan = AtomicBool::new(true);
    let seam: ScanCardsFn = Arc::new(move |cancel, _progress| {
        if first_scan.swap(false, Ordering::SeqCst) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !cancel.is_cancelled() {
                assert!(Instant::now() < deadline, "scan seam never cancelled");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err("aborted: cancelled".to_string())
        } else {
            Ok(vec![card.clone()])
        }
    });

    let engine = spawn_engine_with_scan_seam(seam);
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    wait_for_snapshot(&engine.state, "scan running", |s| {
        matches!(
            s.jobs.get(&JobKind::OffloadScan).map(|j| j.phase()),
            Some(JobPhase::Running) | Some(JobPhase::Indeterminate)
        )
    });

    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::CancelOffload))
        .unwrap();
    wait_for_snapshot(&engine.state, "scan cancelled", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Cancelled)
            .unwrap_or(false)
    });

    // A subsequent scan works again — no stale-supervisor lockout.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    let snap = wait_for_snapshot(&engine.state, "rescan after cancel succeeds", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    assert_eq!(snap.offload.cards.len(), 1);

    engine.shutdown();
}

#[test]
fn test_start_offload_guard_branches() {
    use gui_engine::offload::OffloadPlanError;

    let _config_lock = take_offload_config_lock();

    // (a) No cards → typed NoCards plan error.
    {
        delete_persisted_offload_parent();
        let engine = spawn_engine_with_scan_seam(Arc::new(|_c, _p| Ok(Vec::new())));
        engine
            .tx
            .send(GuiCommand::Offload(OffloadCommand::StartOffload))
            .unwrap();
        let snap = wait_for_snapshot(&engine.state, "no-cards guard", |s| {
            s.offload.plan_error.is_some()
        });
        assert_eq!(snap.offload.plan_error, Some(OffloadPlanError::NoCards));
        engine.shutdown();
    }

    // (b) Card present but no parent folder → typed NoParentFolder plan error.
    {
        delete_persisted_offload_parent();
        let mount = make_persistent_dir("offload-guard-mount");
        let card = make_card(&mount, "TESTCAM", &["a.wav"]);
        let engine = spawn_engine_with_scan_seam(static_scan_seam(card));
        engine
            .tx
            .send(GuiCommand::Offload(OffloadCommand::ScanCards))
            .unwrap();
        wait_for_snapshot(&engine.state, "scan success", |s| {
            s.jobs
                .get(&JobKind::OffloadScan)
                .map(|j| j.phase() == JobPhase::Succeeded)
                .unwrap_or(false)
        });
        engine
            .tx
            .send(GuiCommand::Offload(OffloadCommand::StartOffload))
            .unwrap();
        let snap = wait_for_snapshot(&engine.state, "no-parent guard", |s| {
            s.offload.plan_error == Some(OffloadPlanError::NoParentFolder)
        });
        assert_eq!(
            snap.offload.plan_error,
            Some(OffloadPlanError::NoParentFolder)
        );
        engine.shutdown();
    }
    // (c) Duplicate StartOffload while copy running is deliberately not
    // engine-tested: real copies of test-sized files finish faster than the
    // duplicate can be observed, and the spawn guard (supervisor.is_running)
    // is exercised by the other job kinds' duplicate tests.
}

// ── Offload progress/status correctness (plan 2026-11-06 phase 1) ─────────

use gui_engine::engine::OffloadCopyFn;
use gui_engine::job::{JobError, JobFinal};

/// Spawn the engine with the default seams except `scan_cards` and
/// `offload_copy` (the engine-level copy runner seam).
fn spawn_engine_with_copy_seam(scan_cards: ScanCardsFn, offload_copy: OffloadCopyFn) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-copy-seam-test".into())
        .spawn(move || {
            let seams = EngineSeams {
                ffmpeg_caps: Box::new(fake_probe),
                scan_cards,
                offload_copy,
                ..EngineSeams::default()
            };
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

/// scan → set parent folder/name → select all files → StartOffload.
fn start_offload_run(engine: &TestEngine, dest: &Path, parent_name: &str) {
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    wait_for_snapshot(&engine.state, "scan success", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentFolder(
            dest.to_path_buf(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentName(
            parent_name.into(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            0, true,
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();
}

/// A defect-A runner: run 1 completes instantly, run 2 stalls (polling the
/// job cancel token) until cancelled, then reports typed cancellation.
fn two_run_stall_runner(device: &str) -> OffloadCopyFn {
    let run = std::sync::atomic::AtomicUsize::new(0);
    let device = device.to_string();
    Arc::new(
        move |ctx: &gui_engine::job::JobContext, _plans, _names, _dest| {
            if run.swap(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Ok(JobFinal::OffloadCopy {
                    completed_devices: vec![device.clone()],
                    failures: Vec::new(),
                    warnings: Vec::new(),
                });
            }
            // Second run: stall mid-copy until cancelled.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !ctx.cancel.is_cancelled() {
                assert!(Instant::now() < deadline, "stall runner never cancelled");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(JobError::Cancelled)
        },
    )
}

/// Defect A: after a first offload ends, a second run must publish a fresh
/// Running status and clear the previous run's completion state — the GUIs
/// render `jobs[OffloadCopy]` verbatim, so a stale Succeeded snapshot *is*
/// the "100% / Completed while copying" display bug.
#[test]
fn offload_second_run_publishes_fresh_progress() {
    let _config_lock = take_offload_config_lock();
    let mount = make_persistent_dir("offload-a-mount");
    let dest = make_persistent_dir("offload-a-dest");
    let card = make_card(&mount, "TESTCAM", &["a.wav"]);
    let engine =
        spawn_engine_with_copy_seam(static_scan_seam(card), two_run_stall_runner("TESTCAM"));
    start_offload_run(&engine, &dest, "day1");

    // Run 1 completes (fake) and marks the session list.
    wait_for_snapshot(&engine.state, "run 1 succeeded", |s| {
        s.jobs
            .get(&JobKind::OffloadCopy)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
            && s.offload.completed_devices == vec!["TESTCAM".to_string()]
    });

    // Run 2 starts while the fake stalls mid-copy.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();
    let snap = wait_for_snapshot(&engine.state, "run 2 fresh running status", |s| {
        let copy = s.jobs.get(&JobKind::OffloadCopy);
        matches!(
            copy.map(|j| j.phase()),
            Some(JobPhase::Running) | Some(JobPhase::Indeterminate)
        ) && s.offload.completed_devices.is_empty()
            && copy.map(|j| j.fraction() < 1.0).unwrap_or(false)
            && s.offload.run_summary.is_none()
    });

    // Structural freshness facts, re-asserted on the observed snapshot.
    assert!(
        snap.offload.completed_devices.is_empty(),
        "StartOffload must clear the previous run's completed devices"
    );
    assert!(
        snap.offload.run_summary.is_none(),
        "StartOffload must clear the previous run's summary"
    );

    // Cancel ends the stalled run with a typed Cancelled phase.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::CancelOffload))
        .unwrap();
    wait_for_snapshot(&engine.state, "run 2 cancelled", |s| {
        s.jobs
            .get(&JobKind::OffloadCopy)
            .map(|j| j.phase() == JobPhase::Cancelled)
            .unwrap_or(false)
    });

    engine.shutdown();
}

/// Defect C: cancelling mid-copy must end the job in the Cancelled phase,
/// leave no `.offload_tmp` residue, not bump the converter handoff, and keep
/// devices that completed before the cancel visible as done.
#[test]
fn offload_cancel_ends_cancelled_and_cleans_up() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let _config_lock = take_offload_config_lock();
    let mount0 = make_persistent_dir("offload-c-mount0");
    let mount1 = make_persistent_dir("offload-c-mount1");
    let dest = make_persistent_dir("offload-c-dest");
    let card0 = make_card(&mount0, "DEV0", &["a.wav"]);
    let card1 = make_card(&mount1, "DEV1", &["b.wav"]);

    // Copy backend: first file copies for real; second file simulates an
    // in-flight copy (temp file present, final file absent) that blocks until
    // cancel, then fails with the typed CopyError::Cancelled. Built inside
    // the seam closure: `CopyFileFn` is a `&mut dyn FnMut` (not Send/Sync as
    // a trait object), so it cannot outlive the seam call.
    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled_seen = Arc::new(AtomicBool::new(false));
    let calls_for_seam = Arc::clone(&calls);
    let cancelled_for_seam = Arc::clone(&cancelled_seen);
    let copy_seam: OffloadCopyFn = Arc::new(move |ctx, plans, names, dest_parent| {
        let calls = Arc::clone(&calls_for_seam);
        let cancelled_seen = Arc::clone(&cancelled_for_seam);
        let mut copy = move |src: &Path,
                             dst: &Path,
                             cancel: &std::sync::atomic::AtomicBool,
                             on_progress: &mut dyn FnMut(u64)| {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    std::fs::copy(src, dst).map_err(|e| {
                        gui_engine::offload::CopyError::Io(format!("fake copy failed: {e}"))
                    })?;
                    on_progress(std::fs::metadata(src).map(|m| m.len()).unwrap_or(0));
                    Ok(())
                }
                _ => {
                    let tmp = dst.with_extension("offload_tmp");
                    std::fs::write(&tmp, b"in-flight").map_err(|e| {
                        gui_engine::offload::CopyError::Io(format!("tmp write failed: {e}"))
                    })?;
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !cancel.load(Ordering::Relaxed) {
                        assert!(Instant::now() < deadline, "copy seam never cancelled");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    cancelled_seen.store(true, Ordering::SeqCst);
                    // Mirror the real `copy_file` cancel semantics: remove
                    // the in-flight temp before reporting typed cancel.
                    let _ = std::fs::remove_file(&tmp);
                    Err(gui_engine::offload::CopyError::Cancelled)
                }
            }
        };
        gui_engine::offload::run_offload_copy_job_with(ctx, plans, names, dest_parent, &mut copy)
    });

    // Two cards → ScanCards seam must return both; build it here (the
    // static_scan_seam helper takes a single card).
    let both_cards: ScanCardsFn = {
        let c0 = card0.clone();
        let c1 = card1.clone();
        Arc::new(move |_cancel, _progress| Ok(vec![c0.clone(), c1.clone()]))
    };
    let engine = spawn_engine_with_copy_seam(both_cards, copy_seam);

    // Select both cards' files.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::ScanCards))
        .unwrap();
    wait_for_snapshot(&engine.state, "scan success", |s| {
        s.jobs
            .get(&JobKind::OffloadScan)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentFolder(
            dest.clone(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetParentName(
            "day1".into(),
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            0, true,
        )))
        .unwrap();
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::SetAllFilesSelected(
            1, true,
        )))
        .unwrap();
    let version_before = engine.state.load().offload.last_offload_version;
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::StartOffload))
        .unwrap();
    // Let the copy reach the in-flight gate (DEV1's temp file present)…
    wait_for_snapshot(&engine.state, "copy in flight", |_s| {
        dest.join("day1")
            .join("DEV1")
            .join("b.offload_tmp")
            .is_file()
    });
    // …then cancel.
    engine
        .tx
        .send(GuiCommand::Offload(OffloadCommand::CancelOffload))
        .unwrap();

    let snap = wait_for_snapshot(&engine.state, "copy cancelled", |s| {
        matches!(
            s.jobs.get(&JobKind::OffloadCopy).map(|j| j.phase()),
            Some(JobPhase::Cancelled) | Some(JobPhase::Succeeded)
        )
    });
    assert!(
        cancelled_seen.load(Ordering::SeqCst),
        "test reached the cancel gate (sanity)"
    );
    assert_eq!(
        snap.jobs.get(&JobKind::OffloadCopy).map(|j| j.phase()),
        Some(JobPhase::Cancelled),
        "a cancelled offload must publish the Cancelled phase, not Succeeded"
    );
    assert_eq!(
        snap.offload.last_offload_version, version_before,
        "cancel must not bump the converter handoff version"
    );
    assert!(
        snap.offload.last_offload_parent.is_none(),
        "cancel must not point the converter handoff at a partial destination"
    );

    // Devices completed before the cancel stay visible (unit Done + summary).
    let summary = snap
        .offload
        .run_summary
        .clone()
        .expect("run summary present");
    assert!(summary.cancelled);
    assert_eq!(summary.completed_devices, vec!["DEV0".to_string()]);
    assert!(summary.failed_devices.is_empty());
    assert!(
        snap.offload.completed_devices.contains(&"DEV0".to_string()),
        "device completed before cancel remains in the session list"
    );
    assert!(
        !snap.offload.completed_devices.contains(&"DEV1".to_string()),
        "in-flight device must not be listed as completed"
    );

    // No `.offload_tmp` residue anywhere under the destination.
    fn has_tmp(dir: &Path) -> bool {
        for entry in std::fs::read_dir(dir).expect("read_dir dest") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                if has_tmp(&path) {
                    return true;
                }
            } else if path
                .extension()
                .map(|e| e == "offload_tmp")
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }
    assert!(!has_tmp(&dest), "no .offload_tmp residue after cancel");
    assert!(
        !dest.join("day1").join("DEV1").join("b.wav").exists(),
        "in-flight file must not appear as a deliverable"
    );
    assert!(
        dest.join("day1").join("DEV0").join("a.wav").is_file(),
        "file copied before cancel remains"
    );

    engine.shutdown();
}

/// Defect D: a per-device verify failure must surface as a partial run —
/// completed and failed devices distinguishable in the snapshot — not as an
/// indistinguishable "all good" success.
#[test]
fn offload_partial_failure_reports_partial_summary() {
    use std::sync::atomic::AtomicUsize;

    let _config_lock = take_offload_config_lock();
    let mount0 = make_persistent_dir("offload-d-mount0");
    let mount1 = make_persistent_dir("offload-d-mount1");
    let dest = make_persistent_dir("offload-d-dest");
    let card0 = make_card(&mount0, "DEV0", &["a.wav"]);
    let card1 = make_card(&mount1, "DEV1", &["b.wav"]);

    // DEV0 copies fine; DEV1 produces a truncated copy so size verify fails.
    // Built inside the seam closure (see cancel-test note on CopyFileFn).
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_seam = Arc::clone(&calls);
    let copy_seam: OffloadCopyFn = Arc::new(move |ctx, plans, names, dest_parent| {
        let calls = Arc::clone(&calls_for_seam);
        let mut copy = move |src: &Path,
                             dst: &Path,
                             _cancel: &std::sync::atomic::AtomicBool,
                             on_progress: &mut dyn FnMut(u64)| {
            match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => {
                    std::fs::copy(src, dst).map_err(|e| {
                        gui_engine::offload::CopyError::Io(format!("fake copy failed: {e}"))
                    })?;
                    on_progress(std::fs::metadata(src).map(|m| m.len()).unwrap_or(0));
                    Ok(())
                }
                _ => {
                    let payload = std::fs::read(src).map_err(|e| {
                        gui_engine::offload::CopyError::Io(format!("src read failed: {e}"))
                    })?;
                    let truncated: &[u8] = if payload.len() > 2 {
                        &payload[..payload.len() / 2]
                    } else {
                        &payload[..1.min(payload.len())]
                    };
                    std::fs::write(dst, truncated).map_err(|e| {
                        gui_engine::offload::CopyError::Io(format!("dst write failed: {e}"))
                    })?;
                    on_progress(truncated.len() as u64);
                    Ok(())
                }
            }
        };
        gui_engine::offload::run_offload_copy_job_with(ctx, plans, names, dest_parent, &mut copy)
    });
    let both_cards: ScanCardsFn = {
        let c0 = card0.clone();
        let c1 = card1.clone();
        Arc::new(move |_cancel, _progress| Ok(vec![c0.clone(), c1.clone()]))
    };
    let engine = spawn_engine_with_copy_seam(both_cards, copy_seam);
    start_offload_run(&engine, &dest, "day1");

    wait_for_snapshot(&engine.state, "copy terminal", |s| {
        matches!(
            s.jobs.get(&JobKind::OffloadCopy).map(|j| j.phase()),
            Some(JobPhase::Succeeded) | Some(JobPhase::Failed)
        )
    });
    let snap = engine.state.load().as_ref().clone();
    let summary = snap
        .offload
        .run_summary
        .clone()
        .expect("run summary present");
    assert!(!summary.cancelled);
    assert_eq!(summary.completed_devices, vec!["DEV0".to_string()]);
    assert_eq!(
        summary.failed_devices,
        vec!["DEV1".to_string()],
        "the failed device must be named in the run summary"
    );
    assert!(
        snap.offload.completed_devices.contains(&"DEV0".to_string()),
        "completed device recorded"
    );
    assert!(
        !snap.offload.completed_devices.contains(&"DEV1".to_string()),
        "failed device must not be listed as completed"
    );

    engine.shutdown();
}

/// Defect B: the published fraction must stay below 1.0 while the last file
/// is still in flight (all bytes reported by the chunk callback but the copy
/// not yet durable) — the GUIs render the fraction verbatim.
#[test]
fn offload_fraction_stays_below_one_until_durable() {
    let _config_lock = take_offload_config_lock();
    let mount = make_persistent_dir("offload-b-mount");
    let dest = make_persistent_dir("offload-b-dest");
    let card = make_card(&mount, "TESTCAM", &["big.wav"]);

    // Gate held inside the copy backend after all bytes are reported. The
    // backend is built inside the runner seam closure: `CopyFileFn` is a
    // `&mut dyn FnMut`, which cannot be captured by a `Send + Sync` seam.
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_cell: Arc<std::sync::Mutex<Option<mpsc::Receiver<()>>>> =
        Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let copy_seam: OffloadCopyFn = Arc::new(move |ctx, plans, names, dest_parent| {
        let release_cell = Arc::clone(&release_cell);
        let mut copy = move |src: &Path,
                             dst: &Path,
                             cancel: &std::sync::atomic::AtomicBool,
                             on_progress: &mut dyn FnMut(u64)| {
            let total = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
            on_progress(total); // all bytes "written" — nothing durable yet
            let rx = release_cell
                .lock()
                .unwrap()
                .take()
                .expect("release receiver taken twice");
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(gui_engine::offload::CopyError::Cancelled);
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        assert!(Instant::now() < deadline, "copy gate never released");
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        panic!("test dropped the release sender without signalling");
                    }
                }
            }
            // Now make it durable: real copy + rename semantics.
            let tmp = dst.with_extension("offload_tmp");
            std::fs::copy(src, &tmp).map_err(|e| {
                gui_engine::offload::CopyError::Io(format!("fake copy failed: {e}"))
            })?;
            std::fs::rename(&tmp, dst)
                .map_err(|e| gui_engine::offload::CopyError::Io(format!("rename failed: {e}")))?;
            Ok(())
        };
        gui_engine::offload::run_offload_copy_job_with(ctx, plans, names, dest_parent, &mut copy)
    });
    let engine = spawn_engine_with_copy_seam(static_scan_seam(card), copy_seam);
    start_offload_run(&engine, &dest, "day1");

    // While the copy backend holds the gate after reporting all bytes, the
    // published overall fraction must still be below 1.0. The unit fraction
    // floor (> 0.9) proves the bytes were actually reported — without it the
    // predicate could race the pre-copy Running state at fraction 0.
    wait_for_snapshot(&engine.state, "in-flight fraction below 1.0", |s| {
        let copy_job = s.jobs.get(&JobKind::OffloadCopy);
        let unit_reported = copy_job
            .map(|j| j.units().iter().any(|u| u.fraction > 0.9))
            .unwrap_or(false);
        matches!(
            copy_job.map(|j| j.phase()),
            Some(JobPhase::Running) | Some(JobPhase::Indeterminate)
        ) && unit_reported
            && copy_job.map(|j| j.fraction() < 1.0).unwrap_or(false)
    });

    // Release the gate: the file becomes durable and the run completes.
    release_tx.send(()).unwrap();
    let snap = wait_for_snapshot(&engine.state, "copy succeeded", |s| {
        s.jobs
            .get(&JobKind::OffloadCopy)
            .map(|j| j.phase() == JobPhase::Succeeded)
            .unwrap_or(false)
    });
    let frac = snap
        .jobs
        .get(&JobKind::OffloadCopy)
        .map(|j| j.fraction())
        .unwrap_or(0.0);
    assert!(
        (frac - 1.0).abs() < 1e-6,
        "durable run ends at fraction 1.0, got {frac}"
    );
    assert!(
        dest.join("day1").join("TESTCAM").join("big.wav").is_file(),
        "durable file present after completion"
    );

    engine.shutdown();
    drop(release_tx);
}

// ── PR-3: SetDevice revert path ──────────────────────────────────────────

/// Regression-pin the SetDevice revert path: a selection for an id that is
/// not in `state.devices` is rejected by `try_init_device` before cpal is
/// ever touched, so this is deterministic on every host — headless CI and
/// audio-equipped dev machines alike. The failed selection must never stick.
///
/// Non-goal (documented per WP-4 §4/F-2, closed by WP-2.1): the deeper
/// `StreamDead`/`RecoveryNeeded` recovery ladder is now engine-tested via
/// the `EngineSeams.audio_events` injection seam (see the recovery-ladder
/// tests below) plus the pure `recovery_action` decision table in engine.rs.
/// What remains untested is the restart-while-playing *success* path of
/// `attempt_recovery` — it needs a real or fully faked audio output device
/// (an AudioCore trait abstraction; see WP-2.1 Out of Scope).
#[test]
fn test_set_device_bogus_id_does_not_stick() {
    const BOGUS: &str = "__ltc_test_nonexistent__";

    // RefreshDevices is real but enumeration-only (no stream opened).
    // The trailing SetFpsIndex is an ack marker: applied_command_seq >= 3
    // proves the engine fully processed SetDevice before the snapshot.
    let snapshot = run_engine(
        vec![
            GuiCommand::RefreshDevices,
            GuiCommand::SetDevice(BOGUS.to_string()),
            GuiCommand::SetFpsIndex(1),
        ],
        false,
        |s| s.applied_command_seq >= 3 && s.fps_index == 1,
    );

    assert_ne!(
        snapshot.selected_device.as_deref(),
        Some(BOGUS),
        "a bogus device id must never stick in the published state"
    );
    assert!(!snapshot.devices.iter().any(|d| d.id == BOGUS));

    // Engine survived the failed switch — proven by run_engine joining the
    // thread cleanly after the ack predicate (a panicked loop would poison
    // the join). On a deviceless host (CI) the bogus selection also cannot
    // have been replaced by anything: the selection stays as it was.
    if audio_core::list_audio_devices()
        .map(|d| d.is_empty())
        .unwrap_or(true)
    {
        assert_eq!(
            snapshot.selected_device, None,
            "on a deviceless host there is nothing to revert/fall back to"
        );
    }
}

// ── Recovery ladder (WP-2.1 event-injection seam) ─────────────────────────
//
// The ladder's branch logic is unit-tested as the pure `recovery_action`
// decision table in engine.rs. These tests drive the real engine loop with
// injected `AudioEvent`s through `EngineSeams.audio_events` and pin the
// published side effects with typed assertions only: the soft ladder counts
// up to MAX_RECOVERY_ATTEMPTS and then exhausts, `StreamDead` hard-resets
// without consuming a soft attempt, and every event is forwarded to the
// GUI event channel.

type EventQueue = Arc<std::sync::Mutex<std::collections::VecDeque<AudioEvent>>>;

/// Spawn the engine with an injectable audio-event queue. Events pushed to
/// the queue are drained by the engine once per tick, exactly like
/// AudioCore's own event queue.
fn spawn_engine_with_event_seam(queue: EventQueue) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-event-seam-test".into())
        .spawn(move || {
            let seams = EngineSeams {
                ffmpeg_caps: Box::new(fake_probe),
                audio_events: Box::new(move |_core| queue.lock().unwrap().drain(..).collect()),
                init_output: Box::new(|_, _, _, _, _| {
                    Err("test: audio init forced to fail".to_string())
                }),
                ..EngineSeams::default()
            };
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

/// Mirrors `MAX_RECOVERY_ATTEMPTS` in engine.rs (kept private there).
const MAX_SOFT_RECOVERY_ATTEMPTS: u8 = 3;

/// Poll the engine→GUI event channel until the injected `RecoveryNeeded`
/// arrives. Failed inits emit their own `StreamError`s on this channel —
/// skip those; only the injected events are asserted on.
fn wait_for_forwarded_recovery_needed(eng: &TestEngine, what: &str) {
    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        match eng.event_rx.recv_timeout(POLL_INTERVAL) {
            Ok(e) => {
                if matches!(e, AudioEvent::RecoveryNeeded { .. }) {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            Err(e) => panic!("timeout waiting for {what}: {e}"),
        }
    }
}

#[test]
fn test_recovery_needed_event_increments_published_counter() {
    let queue: EventQueue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let eng = spawn_engine_with_event_seam(Arc::clone(&queue));

    queue.lock().unwrap().push_back(AudioEvent::RecoveryNeeded {
        kind: gui_engine::AudioStreamKind::Ltc,
        reason: "seam test".to_string(),
    });

    let snap = wait_for_snapshot(&eng.state, "published recovery counter to reach 1", |s| {
        s.audio_recovery_attempts == 1
    });
    assert_eq!(snap.audio_recovery_attempts, 1);

    // The event must also be forwarded to the GUI event channel.
    wait_for_forwarded_recovery_needed(&eng, "the injected RecoveryNeeded to be forwarded");

    eng.shutdown();
}

#[test]
fn test_recovery_attempts_exhaust_at_max() {
    let queue: EventQueue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let eng = spawn_engine_with_event_seam(Arc::clone(&queue));

    // MAX + 1 soft events: the first MAX count up, the last one exhausts.
    {
        let mut q = queue.lock().unwrap();
        for _ in 0..=MAX_SOFT_RECOVERY_ATTEMPTS {
            q.push_back(AudioEvent::RecoveryNeeded {
                kind: gui_engine::AudioStreamKind::Ltc,
                reason: "exhaust".to_string(),
            });
        }
    }

    let snap = wait_for_snapshot(&eng.state, "recovery counter to reach MAX", |s| {
        s.audio_recovery_attempts == MAX_SOFT_RECOVERY_ATTEMPTS
    });
    assert_eq!(snap.audio_recovery_attempts, MAX_SOFT_RECOVERY_ATTEMPTS);

    // One more event: the exhausted branch must consume it (forward it to
    // the GUI), freeze the counter at MAX, and stop playback.
    queue.lock().unwrap().push_back(AudioEvent::RecoveryNeeded {
        kind: gui_engine::AudioStreamKind::Ltc,
        reason: "past max".to_string(),
    });
    wait_for_forwarded_recovery_needed(&eng, "the past-max RecoveryNeeded to be forwarded");
    // Ack marker: a command sent after the past-max event is processed in a
    // strictly later tick, so satisfying this predicate proves the snapshot
    // postdates the past-max event's tick.
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    let snap = wait_for_snapshot(
        &eng.state,
        "counter frozen at MAX with playback stopped after exhaustion",
        |s| {
            s.applied_command_seq >= 1
                && s.fps_index == 2
                && s.audio_recovery_attempts == MAX_SOFT_RECOVERY_ATTEMPTS
                && !s.is_playing
        },
    );
    assert_eq!(snap.audio_recovery_attempts, MAX_SOFT_RECOVERY_ATTEMPTS);
    assert!(!snap.is_playing, "the exhausted branch must stop playback");

    eng.shutdown();
}

#[test]
fn test_stream_dead_hard_reset_does_not_bump_counter() {
    let queue: EventQueue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let eng = spawn_engine_with_event_seam(Arc::clone(&queue));

    queue.lock().unwrap().push_back(AudioEvent::StreamDead {
        kind: gui_engine::AudioStreamKind::Ltc,
    });
    // Ack marker: proves the StreamDead event was processed (commands drain
    // before events within a tick, so the ack snapshot postdates the event).
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the ack marker after StreamDead", |s| {
        s.applied_command_seq >= 1 && s.fps_index == 2
    });
    assert_eq!(
        snap.audio_recovery_attempts, 0,
        "the hard-reset path must never consume a soft attempt"
    );

    // A following soft event counts from 1 — proving the two paths differ.
    queue.lock().unwrap().push_back(AudioEvent::RecoveryNeeded {
        kind: gui_engine::AudioStreamKind::Ltc,
        reason: "after hard reset".to_string(),
    });
    let snap = wait_for_snapshot(
        &eng.state,
        "counter to count from 1 after the hard reset",
        |s| s.audio_recovery_attempts == 1,
    );
    assert_eq!(snap.audio_recovery_attempts, 1);

    eng.shutdown();
}

// ── Real-audio two-stream behaviour (WP1 step 11, loud-skip gated) ────────

/// Serializes the real-audio tests: two concurrent cpal opens of the same
/// device can transiently fail (audio-init retry budget exhausted) or wedge
/// ALSA device enumeration, so the real-device tests must never contend.
/// Fake-seam tests are unaffected and run in parallel as usual.
static AUDIO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acquire the real-audio lock; poisoned guards are adopted (a panicked
/// prior test must not wedge every later real-audio test).
fn audio_test_lock() -> std::sync::MutexGuard<'static, ()> {
    AUDIO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// SD1 byte-identical default: with no beep device selected, init and clap
/// behave exactly as the single-stream engine did — typed snapshot checks.
#[test]
fn real_audio_default_beep_path_stays_shared_with_ltc() {
    let _audio_guard = audio_test_lock();
    if !audio_available() {
        eprintln!(
            "--- SKIPPED: default beep path test needs a real audio output device (deviceless host)"
        );
        return;
    }
    let eng = spawn_default_engine();
    eng.tx.send(GuiCommand::RefreshDevices).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(1)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "device enumeration to land", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 1
    });
    if snap.devices.is_empty() {
        eprintln!("--- SKIPPED: default beep path test needs at least one audio device");
        eng.shutdown();
        return;
    }
    eng.tx.send(GuiCommand::InitAudio).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "audio init with shared beep", |s| {
        s.applied_command_seq >= 4 && s.fps_index == 2
    });
    if !snap.audio_initialized {
        eprintln!("--- SKIPPED: audio output could not be initialized on this host");
        eng.shutdown();
        return;
    }
    assert_eq!(
        snap.beep_selected_device, None,
        "default beep selection is None (same as LTC)"
    );
    assert_eq!(
        snap.beep_stream,
        gui_engine::state::BeepStreamStatus::SharedWithLtc,
        "the default path opens exactly one shared stream (SD1)"
    );

    // The clap path is unchanged on the shared output (typed: seq + logs).
    eng.tx.send(GuiCommand::Clap).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the clap to land", |s| {
        s.applied_command_seq >= 6 && s.fps_index == 3 && s.clapper.clap_seq == 1
    });
    assert_eq!(snap.clapper.clap_seq, 1);
    assert_eq!(snap.clapper.logs.len(), 1);

    eng.shutdown();
}

/// Two real devices: a dedicated beep switch while LTC is playing must
/// never drop playback (SD3 end-to-end on real streams).
#[test]
fn real_audio_dedicated_beep_switch_keeps_ltc_playing() {
    let _audio_guard = audio_test_lock();
    if !audio_available() {
        eprintln!(
            "--- SKIPPED: two-device beep test needs a real audio output device (deviceless host)"
        );
        return;
    }
    let eng = spawn_default_engine();
    eng.tx.send(GuiCommand::RefreshDevices).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(1)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "device enumeration to land", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 1
    });
    if snap.devices.len() < 2 {
        eprintln!(
            "--- SKIPPED: two-device beep test needs at least two audio output devices, found {}",
            snap.devices.len()
        );
        eng.shutdown();
        return;
    }
    let ltc_id = snap.devices[0].id.clone();
    let beep_id = snap.devices[1].id.clone();

    eng.tx.send(GuiCommand::SetDevice(ltc_id.clone())).unwrap();
    eng.tx.send(GuiCommand::SetLtcVolume(0.0)).unwrap();
    eng.tx.send(GuiCommand::StartLtc).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "LTC to start playing", |s| {
        s.applied_command_seq >= 6 && s.fps_index == 2 && s.is_playing
    });
    assert!(snap.audio_initialized);

    // Switch the beep to the second device while LTC runs.
    eng.tx
        .send(GuiCommand::SetBeepDevice(Some(beep_id.clone())))
        .unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the beep switch to land", |s| {
        s.applied_command_seq >= 8 && s.fps_index == 3
    });
    assert!(
        snap.is_playing,
        "SD3: switching the beep device must never interrupt running LTC"
    );
    if snap.beep_stream == gui_engine::state::BeepStreamStatus::Running {
        assert_eq!(
            snap.beep_selected_device,
            Some(beep_id),
            "a successful dedicated open must publish the selection"
        );
    } else {
        eprintln!(
            "--- NOTE: the second device did not accept a second stream on this host (status {:?}); the SD3 floor (LTC kept playing) still holds",
            snap.beep_stream
        );
    }

    // Cleanup: switch the beep back to shared so the successful switch's
    // persisted selection does not leak into other tests through the shared
    // test config home (the engine seeds beep_selected_device from it).
    eng.tx.send(GuiCommand::SetBeepDevice(None)).unwrap();
    eng.tx.send(GuiCommand::StopLtc).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(4)).unwrap();
    wait_for_snapshot(&eng.state, "the beep cleanup to land", |s| {
        s.applied_command_seq >= 11
            && s.fps_index == 4
            && s.beep_selected_device.is_none()
            && !s.is_playing
    });

    eng.shutdown();
}

// ── Beep recovery ladder end-to-end (WP1 step 10) ─────────────────────────

#[test]
fn beep_recovery_ladder_counts_independently_and_never_stops_ltc() {
    let queue: EventQueue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let eng = spawn_engine_with_event_seam(Arc::clone(&queue));

    // MAX + 1 Beep-kind soft events: the first MAX count up, the last exhausts.
    {
        let mut q = queue.lock().unwrap();
        for _ in 0..=MAX_SOFT_RECOVERY_ATTEMPTS {
            q.push_back(AudioEvent::RecoveryNeeded {
                kind: gui_engine::AudioStreamKind::Beep,
                reason: "beep ladder".to_string(),
            });
        }
    }

    let snap = wait_for_snapshot(&eng.state, "the beep counter to reach MAX", |s| {
        s.beep_recovery_attempts == MAX_SOFT_RECOVERY_ATTEMPTS
    });
    assert_eq!(snap.beep_recovery_attempts, MAX_SOFT_RECOVERY_ATTEMPTS);
    assert_eq!(
        snap.audio_recovery_attempts, 0,
        "a Beep-kind ladder must never touch the LTC counter (SD2)"
    );

    // The exhausting event freezes the beep counter at MAX and publishes
    // Failed; playback state is untouched (there is none on this fake core,
    // and the exhausted branch must not stop it).
    let snap = wait_for_snapshot(&eng.state, "the beep ladder to exhaust into Failed", |s| {
        matches!(
            s.beep_stream,
            gui_engine::state::BeepStreamStatus::Failed(_)
        )
    });
    assert_eq!(
        snap.beep_recovery_attempts, MAX_SOFT_RECOVERY_ATTEMPTS,
        "the exhausted branch must freeze the beep counter at MAX"
    );
    assert!(!snap.is_playing);

    eng.shutdown();
}

// ── Two-stream beep-device behaviour (WP1 step 10, injected fakes) ────────

/// Call-recording init seams: the typed proof of which streams a command
/// (re)opened. `ltc_calls` records (ltc device, resolved beep device) of
/// every AudioInitFn call; `beep_calls` records every BeepInitFn call.
/// Recorded LTC init calls: (ltc device id, resolved beep device id).
type LtcCallLog = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;
/// Recorded dedicated beep init calls (device ids).
type BeepCallLog = Arc<std::sync::Mutex<Vec<String>>>;

#[derive(Clone)]
struct CountingInits {
    ltc_calls: LtcCallLog,
    beep_calls: BeepCallLog,
    /// `(id, k)`: calls for `id` fail from its k-th occurrence on (1-based).
    /// `k == 1` = the id always fails.
    fail_beep_from: Vec<(String, usize)>,
}

impl CountingInits {
    fn new(fail_beep_ids: Vec<String>) -> Self {
        Self {
            ltc_calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            beep_calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_beep_from: fail_beep_ids.into_iter().map(|id| (id, 1)).collect(),
        }
    }

    /// Fail `id` from its `k`-th call on.
    fn with_fail_from(mut self, id: &str, k: usize) -> Self {
        self.fail_beep_from.push((id.to_string(), k));
        self
    }

    fn ltc_call_count(&self) -> usize {
        self.ltc_calls.lock().unwrap().len()
    }

    fn ltc_calls(&self) -> Vec<(String, Option<String>)> {
        self.ltc_calls.lock().unwrap().clone()
    }

    fn beep_calls(&self) -> Vec<String> {
        self.beep_calls.lock().unwrap().clone()
    }

    fn seams(&self) -> EngineSeams {
        let ltc_calls = Arc::clone(&self.ltc_calls);
        let beep_calls = Arc::clone(&self.beep_calls);
        let fail_from = self.fail_beep_from.clone();
        EngineSeams {
            ffmpeg_caps: Box::new(fake_probe),
            init_output: Box::new(move |_core, id, beep, _rate, _buf| {
                ltc_calls
                    .lock()
                    .unwrap()
                    .push((id.to_string(), beep.map(|s| s.to_string())));
                Ok(48000)
            }),
            init_beep_output: Box::new(move |_core, id, _rate, _buf| {
                let occurrences = {
                    let mut calls = beep_calls.lock().unwrap();
                    calls.push(id.to_string());
                    calls.iter().filter(|c| *c == id).count()
                };
                if fail_from.iter().any(|(f, k)| f == id && occurrences >= *k) {
                    Err(format!(
                        "fake beep open failure for {id} (call #{occurrences})"
                    ))
                } else {
                    Ok(48000)
                }
            }),
            ..EngineSeams::default()
        }
    }
}

fn spawn_engine_with_inits(inits: &CountingInits) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let seams = inits.seams();
    let handle = std::thread::Builder::new()
        .name("gui-engine-beep-switch-test".into())
        .spawn(move || {
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

#[test]
fn beep_device_switch_in_both_directions_never_reinitialises_ltc() {
    let inits = CountingInits::new(vec![]);
    let eng = spawn_engine_with_inits(&inits);

    // Init audio (fake LTC open), then switch the beep to a dedicated device.
    eng.tx.send(GuiCommand::InitAudio).unwrap();
    let snap = wait_for_snapshot(&eng.state, "audio to be initialized", |s| {
        s.audio_initialized
    });
    assert_eq!(
        snap.beep_stream,
        gui_engine::state::BeepStreamStatus::SharedWithLtc,
        "default beep rides the LTC stream (SD1)"
    );
    let ltc_calls_after_init = inits.ltc_call_count();
    assert!(ltc_calls_after_init >= 1);

    eng.tx
        .send(GuiCommand::SetBeepDevice(Some("beep-device".to_string())))
        .unwrap();
    wait_for_snapshot(&eng.state, "the beep device to switch to Running", |s| {
        s.beep_selected_device == Some("beep-device".to_string())
            && s.beep_stream == gui_engine::state::BeepStreamStatus::Running
    });
    assert_eq!(
        inits.beep_calls(),
        vec!["beep-device".to_string()],
        "only the beep unit is opened for a beep switch (SD3)"
    );
    assert_eq!(
        inits.ltc_call_count(),
        ltc_calls_after_init,
        "the LTC init call count must never advance on a beep switch (SD3)"
    );

    // Switch back to shared.
    eng.tx.send(GuiCommand::SetBeepDevice(None)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the beep to flip back to shared", |s| {
        s.beep_selected_device.is_none()
            && s.beep_stream == gui_engine::state::BeepStreamStatus::SharedWithLtc
    });
    assert_eq!(
        inits.beep_calls(),
        vec!["beep-device".to_string()],
        "shared-direction switch opens no stream (dedicated unit is closed)"
    );
    assert_eq!(
        inits.ltc_call_count(),
        ltc_calls_after_init,
        "the LTC stream is never re-initialised in either direction (SD3)"
    );
    assert!(
        !snap.is_playing,
        "playback state is untouched by beep switches"
    );

    eng.shutdown();
}

#[test]
fn set_beep_device_to_rejected_device_reverts_to_shared_and_survives() {
    let inits = CountingInits::new(vec!["bad-beep".to_string()]);
    let eng = spawn_engine_with_inits(&inits);

    eng.tx.send(GuiCommand::InitAudio).unwrap();
    wait_for_snapshot(&eng.state, "audio to be initialized", |s| {
        s.audio_initialized
    });

    eng.tx
        .send(GuiCommand::SetBeepDevice(Some("bad-beep".to_string())))
        .unwrap();
    // Ack marker: the trailing SetFpsIndex is processed in a strictly later
    // tick, so satisfying this predicate proves SetBeepDevice already ran
    // (the initial snapshot also matches "None + SharedWithLtc").
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the reverted shared route to publish", |s| {
        s.applied_command_seq >= 3
            && s.fps_index == 2
            && s.beep_selected_device.is_none()
            && s.beep_stream == gui_engine::state::BeepStreamStatus::SharedWithLtc
    });
    assert!(
        snap.audio_initialized,
        "SD4: the LTC stream must survive a failed beep open"
    );
    assert_eq!(
        inits.beep_calls(),
        vec!["bad-beep".to_string()],
        "exactly one beep attempt — no second attempt, and never the LTC device id"
    );
    assert!(
        !inits
            .ltc_calls()
            .iter()
            .any(|(_, beep)| beep.as_deref() == Some("bad-beep") || beep.is_some()),
        "no LTC init call ever carried a beep target (no silent fallback, SD4)"
    );
    // Exactly one failure notification reached the GUI channel.
    let mut beep_failures = 0;
    let deadline = Instant::now() + POLL_TIMEOUT;
    while Instant::now() < deadline {
        match eng.event_rx.recv_timeout(POLL_INTERVAL) {
            Ok(AudioEvent::StreamError {
                kind: gui_engine::AudioStreamKind::Beep,
                ..
            }) => beep_failures += 1,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(e) => panic!("event channel closed: {e}"),
        }
    }
    assert_eq!(
        beep_failures, 1,
        "exactly one GUI notification for the failed switch (SD4)"
    );

    eng.shutdown();
}

#[test]
fn set_beep_device_double_failure_publishes_failed_and_survives() {
    // New device rejected AND the reverted-to dedicated device cannot be
    // re-opened: no working beep route remains, so Failed is the real state.
    // bad-beep always fails; beep1 fails from its SECOND call (the revert)
    // so the first dedicated switch succeeds.
    let inits = CountingInits::new(vec!["bad-beep".to_string()]).with_fail_from("beep1", 2);
    let eng = spawn_engine_with_inits(&inits);

    eng.tx.send(GuiCommand::InitAudio).unwrap();
    wait_for_snapshot(&eng.state, "audio to be initialized", |s| {
        s.audio_initialized
    });

    // First a successful dedicated switch, then the double failure.
    eng.tx
        .send(GuiCommand::SetBeepDevice(Some("beep1".to_string())))
        .unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    wait_for_snapshot(&eng.state, "the dedicated beep route to come up", |s| {
        s.applied_command_seq >= 3
            && s.fps_index == 2
            && s.beep_stream == gui_engine::state::BeepStreamStatus::Running
    });

    eng.tx
        .send(GuiCommand::SetBeepDevice(Some("bad-beep".to_string())))
        .unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
    let snap = wait_for_snapshot(&eng.state, "the genuine Failed state to publish", |s| {
        s.applied_command_seq >= 5
            && s.fps_index == 3
            && matches!(
                s.beep_stream,
                gui_engine::state::BeepStreamStatus::Failed(_)
            )
    });
    assert!(
        snap.audio_initialized,
        "SD4: the LTC stream must survive even a double beep failure"
    );
    assert!(!snap.is_playing);
    assert_eq!(
        snap.beep_selected_device,
        Some("beep1".to_string()),
        "the selection still reverts to the user's previous choice"
    );
    assert_eq!(
        inits.beep_calls(),
        vec![
            "beep1".to_string(),
            "bad-beep".to_string(),
            "beep1".to_string()
        ],
        "the revert attempts the previous id once — never the LTC device id"
    );
    assert!(
        !inits
            .beep_calls()
            .iter()
            .any(|id| id == "default" || id.is_empty()),
        "no fallback target beyond the previous id (SD4)"
    );
    // Two notifications: the switch failure AND the failed revert — the user
    // must be told the beep is now genuinely unavailable.
    let mut beep_failures = 0;
    let deadline = Instant::now() + POLL_TIMEOUT;
    while Instant::now() < deadline {
        match eng.event_rx.recv_timeout(POLL_INTERVAL) {
            Ok(AudioEvent::StreamError {
                kind: gui_engine::AudioStreamKind::Beep,
                ..
            }) => beep_failures += 1,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(e) => panic!("event channel closed: {e}"),
        }
    }
    assert_eq!(
        beep_failures, 2,
        "one notification per failure transition (switch + failed revert)"
    );

    // Cleanup: the first switch persisted Some("beep1") in the shared test
    // config home; reset it so later tests seed a clean selection.
    eng.tx.send(GuiCommand::SetBeepDevice(None)).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(4)).unwrap();
    wait_for_snapshot(&eng.state, "the beep cleanup to land", |s| {
        s.applied_command_seq >= 6 && s.fps_index == 4 && s.beep_selected_device.is_none()
    });

    eng.shutdown();
}

fn hw_caps_with_vaapi() -> FfmpegCapabilities {
    FfmpegCapabilities {
        has_ffmpeg: true,
        available_encoders: BTreeSet::from([
            "libx264".to_string(),
            "pcm_s24le".to_string(),
            "hevc_vaapi".to_string(),
        ]),
        available_formats: BTreeSet::from([
            "mov".to_string(),
            "matroska".to_string(),
            "mp4".to_string(),
            "mxf".to_string(),
        ]),
        error_message: None,
        hw: HwDeviceCapabilities {
            vaapi_device: Some("/dev/dri/renderD128".to_string()),
            vulkan_available: false,
        },
        ffmpeg_version: None,
    }
}

fn spawn_engine_with_caps_and_hw_validate(
    caps: FfmpegCapabilities,
    hw_validate: impl FnOnce(FfmpegCapabilities) -> FfmpegCapabilities + Send + 'static,
) -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-hw-validate-test".into())
        .spawn(move || {
            let seams = EngineSeams {
                ffmpeg_caps: Box::new(move || caps),
                hw_validate: Box::new(hw_validate),
                ..EngineSeams::default()
            };
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

#[test]
fn test_stage1_withholds_unvalidated_hw_encoders_until_stage2_finishes() {
    init_test_config();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let eng = spawn_engine_with_caps_and_hw_validate(hw_caps_with_vaapi(), move |caps| {
        let _ = release_rx.recv(); // stage 2 gated until the test has observed stage 1
        caps // hevc_vaapi passes its test encode
    });

    // Stage 1 published: software encoders visible…
    wait_for_snapshot(&eng.state, "stage-1 caps to publish", |s| {
        s.ffmpeg_caps
            .as_ref()
            .map(|c| c.available_encoders.contains("libx264"))
            .unwrap_or(false)
    });

    // …but the bounded observation window must not show the unvalidated HW
    // encoder in ANY published snapshot before stage 2 finishes.
    let window_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < window_deadline {
        let snapshot = eng.state.load().as_ref().clone();
        let caps = snapshot
            .ffmpeg_caps
            .as_ref()
            .expect("stage-1 caps already published");
        assert!(
            !caps.available_encoders.contains("hevc_vaapi"),
            "no snapshot before the HwValidate job finishes may contain an unvalidated HW encoder"
        );
        std::thread::sleep(POLL_INTERVAL);
    }

    // Release stage 2: the passing HW encoder must appear.
    release_tx.send(()).expect("stage-2 gate receiver alive");
    let snapshot = wait_for_snapshot(
        &eng.state,
        "stage-2 reconciliation to publish hevc_vaapi",
        |s| {
            s.jobs.get(&JobKind::HwValidate).map(|j| j.phase()) == Some(JobPhase::Succeeded)
                && s.ffmpeg_caps
                    .as_ref()
                    .map(|c| c.available_encoders.contains("hevc_vaapi"))
                    .unwrap_or(false)
        },
    );
    assert!(
        snapshot
            .ffmpeg_caps
            .as_ref()
            .unwrap()
            .available_encoders
            .contains("hevc_vaapi"),
        "after stage 2, passing HW encoders must be present"
    );

    eng.shutdown();
}

#[test]
fn test_stage2_finish_upgrades_default_when_user_untouched() {
    init_test_config();
    // Stage 1 withholds hevc_vaapi → h265 unavailable → default h264.
    // Stage 2 validates hevc_vaapi → h265 available → the untouched-latch
    // upgrade must re-pick the best combination (h265).
    let eng = spawn_engine_with_caps_and_hw_validate(hw_caps_with_vaapi(), |caps| caps);

    let snapshot = wait_for_snapshot(&eng.state, "stage-2 default upgrade to h265", |s| {
        s.jobs.get(&JobKind::HwValidate).map(|j| j.phase()) == Some(JobPhase::Succeeded)
            && s.converter.settings.video_encoder == "h265"
    });
    assert_eq!(snapshot.converter.settings.video_encoder, "h265");
    assert_eq!(snapshot.converter.settings.container, "mov");

    eng.shutdown();
}

#[test]
fn test_set_video_codec_before_stage2_blocks_default_upgrade() {
    init_test_config();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let eng = spawn_engine_with_caps_and_hw_validate(hw_caps_with_vaapi(), move |caps| {
        let _ = release_rx.recv();
        caps
    });

    // User explicitly picks the video codec BEFORE stage 2 runs.
    eng.tx
        .send(GuiCommand::Converter(ConverterCommand::SetVideoCodec(
            "h264".to_string(),
        )))
        .expect("engine alive");

    // Wait until the command was acked (and stage 1 published) before releasing.
    wait_for_snapshot(&eng.state, "SetVideoCodec to be acked", |s| {
        s.applied_command_seq >= 1 && s.ffmpeg_caps.is_some()
    });
    release_tx.send(()).expect("stage-2 gate receiver alive");

    let snapshot = wait_for_snapshot(
        &eng.state,
        "stage-2 to finish with the user's codec intact",
        |s| s.jobs.get(&JobKind::HwValidate).map(|j| j.phase()) == Some(JobPhase::Succeeded),
    );
    assert_eq!(
        snapshot.converter.settings.video_encoder, "h264",
        "an explicit user codec choice must never be overridden by the stage-2 upgrade"
    );

    eng.shutdown();
}

#[test]
fn test_cache_vouch_publishes_hw_encoder_at_stage1_and_reconciles() {
    use gui_engine::hw_cache::{
        cache_dir, load_hw_cache, save_hw_cache, validate_hw_encoders_cached_with,
        HwValidationCache,
    };

    init_test_config();
    let mut caps = hw_caps_with_vaapi();
    caps.ffmpeg_version = Some("phase3-cache-engine-test-v1".to_string());
    let key = gui_engine::cache_key_for(&caps).expect("fixture has a version");
    let dir = cache_dir().expect("test config dir exists");

    // Pre-seed a matching-key cache that vouches for hevc_vaapi.
    save_hw_cache(
        &dir,
        &HwValidationCache {
            key: key.clone(),
            passed: BTreeSet::from(["hevc_vaapi".to_string()]),
        },
    );

    // Stage 2 runs the real cached-reconcile path with a probe that FAILS
    // for hevc_vaapi: the cache-vouched pass must be pruned from the caps
    // and from the persisted cache (stale pass dies within one session).
    let job_dir = dir.clone();
    let eng = spawn_engine_with_caps_and_hw_validate(caps, move |caps| {
        validate_hw_encoders_cached_with(
            caps,
            &mut |name: &str, _hw: Option<gui_engine::HwFramePath>, _dev: Option<&str>| {
                name != "hevc_vaapi"
            },
            &mut || load_hw_cache(&job_dir),
            &mut |c| save_hw_cache(&job_dir, c),
        )
    });

    // Stage 1: the cache-vouched encoder is published immediately.
    wait_for_snapshot(&eng.state, "cache-vouched encoder at stage 1", |s| {
        s.ffmpeg_caps
            .as_ref()
            .map(|c| c.available_encoders.contains("hevc_vaapi"))
            .unwrap_or(false)
    });

    // Stage 2: the reconciliation prunes it.
    let snapshot = wait_for_snapshot(&eng.state, "stage-2 pruning of the stale cache pass", |s| {
        s.jobs.get(&JobKind::HwValidate).map(|j| j.phase()) == Some(JobPhase::Succeeded)
    });
    assert!(
        !snapshot
            .ffmpeg_caps
            .as_ref()
            .unwrap()
            .available_encoders
            .contains("hevc_vaapi"),
        "a cache-vouched encoder that fails its stage-2 test encode must be removed"
    );
    let saved = load_hw_cache(&dir).expect("write-back must have persisted a cache");
    assert!(
        !saved.passed.contains("hevc_vaapi"),
        "the stale pass must be pruned from the persisted cache"
    );
    assert_eq!(saved.key, key);

    eng.shutdown();
}

// ── Transport resume semantics (Q4 — backlog phase 2) ────────────────────
//
// Q4: StartLtc resumes from the frozen current_timecode; any start-TC
// mutation while NOT playing also moves the resume position to the new
// start TC; Reset is unchanged. Floors and monotonicity only — no
// success ceilings (Test Quality Rules).

/// Field-wise tuple comparison — Timecode has no `PartialOrd` impl and a
/// short test never wraps midnight, so lexicographic field order is safe.
fn tc_ge(a: gui_engine::Timecode, b: gui_engine::Timecode) -> bool {
    (a.hours, a.minutes, a.seconds, a.frames) >= (b.hours, b.minutes, b.seconds, b.frames)
}

fn tc_gt(a: gui_engine::Timecode, b: gui_engine::Timecode) -> bool {
    (a.hours, a.minutes, a.seconds, a.frames) > (b.hours, b.minutes, b.seconds, b.frames)
}

fn audio_available() -> bool {
    // Enumeration alone is not enough: cpal's ALSA host exposes
    // pseudo-devices on deviceless CI, so the gate must actually build an
    // output stream (and drop it) to prove playback can be initialized.
    audio_core::default_output_stream_available()
}

/// Engine with default seams except the ffmpeg probe (fake). The audio
/// init seam is the real one, so transport tests exercise actual playback
/// on audio-equipped machines.
fn spawn_default_engine() -> TestEngine {
    init_test_config();
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(ArcSwap::new(Arc::new(AppStateSnapshot::initial())));
    let state_clone = Arc::clone(&state);
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gui-engine-transport-test".into())
        .spawn(move || {
            let seams = EngineSeams {
                ffmpeg_caps: Box::new(fake_probe),
                ..EngineSeams::default()
            };
            engine_main_with_seams(rx, state_clone, false, event_tx, seams);
        })
        .expect("failed to spawn engine thread");
    TestEngine {
        tx,
        state,
        handle,
        event_rx,
    }
}

/// Q4 rule (deviceless-safe): a start-TC mutation while stopped must move
/// the resume position (current_timecode) to the new start TC, so the next
/// Start begins there.
#[test]
fn start_tc_edit_while_stopped_moves_resume_position() {
    let eng = spawn_default_engine();
    let edited = gui_engine::Timecode {
        hours: 2,
        minutes: 34,
        seconds: 56,
        frames: 12,
    };

    // SetStartTimecode + two steppers, then an ack marker in a later tick.
    eng.tx.send(GuiCommand::SetStartTimecode(edited)).unwrap();
    eng.tx.send(GuiCommand::MinuteUp).unwrap();
    eng.tx.send(GuiCommand::FrameDown).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(1)).unwrap();

    let snap = wait_for_snapshot(&eng.state, "start-TC edits to be applied", |s| {
        s.applied_command_seq >= 4
            && s.fps_index == 1
            && s.start_timecode
                == gui_engine::Timecode {
                    hours: 2,
                    minutes: 35,
                    seconds: 56,
                    frames: 11,
                }
    });
    assert_eq!(
        snap.current_timecode, snap.start_timecode,
        "a start-TC edit while stopped must move the resume position to the new start TC"
    );

    // The plain-stop variant of the rule: after Stop, editing start TC
    // still syncs the resume position (engine is not playing here either,
    // but exercise the post-Stop state explicitly).
    eng.tx.send(GuiCommand::StartLtc).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(2)).unwrap();
    wait_for_snapshot(&eng.state, "start command to be applied", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 2
    });
    if audio_available() {
        eng.tx.send(GuiCommand::StopLtc).unwrap();
        eng.tx.send(GuiCommand::SecondUp).unwrap();
        eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
        let snap = wait_for_snapshot(&eng.state, "post-stop start-TC edit to land", |s| {
            s.applied_command_seq >= 3 && s.fps_index == 3 && !s.is_playing
        });
        assert_eq!(
            snap.current_timecode, snap.start_timecode,
            "a start-TC edit after a stop must move the resume position to the new start TC"
        );
    } else {
        eprintln!(
            "--- SKIPPED: post-stop edit variant needs a real audio output device (deviceless host)"
        );
    }

    eng.shutdown();
}

/// Q4: start → let TC advance → stop → start resumes at or beyond the
/// frozen position and stays monotonic. Floor-only assertions.
#[test]
fn start_resumes_from_frozen_timecode_after_stop() {
    if !audio_available() {
        eprintln!("--- SKIPPED: resume test needs a real audio output device (deviceless host)");
        return;
    }
    let eng = spawn_default_engine();
    eng.tx.send(GuiCommand::SetLtcVolume(0.0)).unwrap();
    eng.tx.send(GuiCommand::StartLtc).unwrap();

    // Let the TC actually advance past the start point.
    let advanced = wait_for_snapshot(&eng.state, "timecode to advance while playing", |s| {
        s.is_playing && tc_gt(s.current_timecode, s.start_timecode)
    });

    // Stop and freeze; the ack marker proves the snapshot postdates Stop.
    eng.tx.send(GuiCommand::StopLtc).unwrap();
    // Ack marker: 3 differs from the initial fps_index (1) and from the
    // restart marker below, so matching proves the snapshot postdates Stop.
    eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
    let stopped = wait_for_snapshot(&eng.state, "stop to land with frozen position", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 3 && !s.is_playing
    });
    let frozen = stopped.current_timecode;
    assert!(
        tc_ge(frozen, advanced.current_timecode),
        "the frozen position must be at or beyond the last advanced position"
    );

    // Restart: playback must resume at or beyond the frozen position —
    // restarting from start_timecode (the pre-Q4 bug) would land below it.
    eng.tx.send(GuiCommand::StartLtc).unwrap();
    eng.tx.send(GuiCommand::SetFpsIndex(4)).unwrap();
    let resumed = wait_for_snapshot(&eng.state, "resumed playback at or beyond frozen TC", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 4 && s.is_playing
    });
    assert!(
        tc_ge(resumed.current_timecode, frozen),
        "Start after a stop must resume at or beyond the frozen timecode (got {:?}, frozen {:?})",
        resumed.current_timecode,
        frozen
    );

    // Monotonic from there: later samples never go backwards.
    let mut last = resumed.current_timecode;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let s = eng.state.load().as_ref().clone();
        if s.is_playing {
            assert!(
                tc_ge(s.current_timecode, last),
                "timecode must stay monotonic after resume"
            );
            last = s.current_timecode;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    eng.shutdown();
}

/// Reset is unchanged: while playing, it jumps the position back to the
/// start TC and playback continues (monotonic from the reset point).
#[test]
fn reset_while_playing_jumps_back_to_start_and_continues() {
    if !audio_available() {
        eprintln!("--- SKIPPED: reset test needs a real audio output device (deviceless host)");
        return;
    }
    let eng = spawn_default_engine();
    eng.tx.send(GuiCommand::SetLtcVolume(0.0)).unwrap();
    eng.tx.send(GuiCommand::StartLtc).unwrap();

    // Run at least one full second past the start TC so "back inside the
    // start second" after Reset can only mean a genuine jump backwards.
    wait_for_snapshot(&eng.state, "timecode to advance past one second", |s| {
        s.is_playing && s.current_timecode.seconds >= 1
    });

    eng.tx.send(GuiCommand::Reset).unwrap();
    // Ack marker: 3 differs from the initial fps_index (1), so satisfying
    // this predicate proves the snapshot postdates the Reset's tick.
    eng.tx.send(GuiCommand::SetFpsIndex(3)).unwrap();
    let reset = wait_for_snapshot(&eng.state, "reset to jump back to start TC", |s| {
        s.applied_command_seq >= 2 && s.fps_index == 3 && s.is_playing
    });
    assert!(
        (reset.current_timecode.hours, reset.current_timecode.minutes, reset.current_timecode.seconds)
            == (
                reset.start_timecode.hours,
                reset.start_timecode.minutes,
                reset.start_timecode.seconds
            ),
        "Reset while playing must jump the position back into the start second (got {:?}, start {:?})",
        reset.current_timecode,
        reset.start_timecode
    );
    assert!(
        tc_ge(reset.current_timecode, reset.start_timecode),
        "the reset position must be at or beyond the start TC"
    );

    // Playback continues: monotonic non-decreasing afterwards.
    let mut last = reset.current_timecode;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let s = eng.state.load().as_ref().clone();
        if s.is_playing {
            assert!(
                tc_ge(s.current_timecode, last),
                "timecode must stay monotonic after reset"
            );
            last = s.current_timecode;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    eng.shutdown();
}
