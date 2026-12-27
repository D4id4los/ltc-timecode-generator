use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use audio_core::LtcDecodeError;
use audio_core::{
    AudioCore, AudioDeviceInfo, AudioEvent, AudioStreamKind, DecodeConfig, LtcDetectionResult,
};
use log::{error, info, warn};

use crate::command::{ConverterCommand, GuiCommand};
use crate::config;
use crate::converter::{
    apply_available_defaults, duplicate_output_names, duplicate_output_warning, evaluate_readiness,
    ltc_source_guard, output_collision_warning, preview_output_files, query_ffmpeg_capabilities,
    select_best_combination, spawn_conversion_job, ChannelMap, ConversionPipeline,
    ConverterSettings, FfmpegCapabilities, LtcSourceGuardInput, LtcSourceIssue, ReadinessInput,
    RecordingType,
};
use crate::fault::{AlertList, FaultKind, PayloadStage, MAX_DETAIL_CHARS};
use crate::ffprobe::VideoAudioProbe;
use crate::hw_cache;
use crate::job::CancelToken;
use crate::job::{
    self, spawn_job, JobEvent, JobFinal, JobItem, JobKind, JobOutcome, JobStatus, JobSupervisor,
};
use crate::offload::{run_offload_scan_job_with, DeviceNameSource, ScanProgress, SdCardInfo};
use crate::state::{AppStateSnapshot, BeepStreamStatus, ClapLogItem, ClipDecodeState};
use crate::timecode;

const TICK_INTERVAL: Duration = Duration::from_millis(40);
const MAX_RECOVERY_ATTEMPTS: u8 = 3;
const MAX_CLAP_LOGS: usize = 1000;
const BUFFER_SIZE: u32 = 0;
/// While a session is active and LTC is playing, the last-emitted TC is
/// persisted every this many ticks (~60 s at 40 ms ticks). A field on
/// `EngineLoopState` (initialised from this const) so tests can shrink it
/// for deterministic coverage of the periodic persist — no wall-clock.
const SESSION_PERSIST_EVERY_TICKS: u64 = 1500;

pub fn engine_main(
    cmd_rx: Receiver<GuiCommand>,
    state: Arc<ArcSwap<AppStateSnapshot>>,
    use_libltc: bool,
    event_tx: Sender<AudioEvent>,
) {
    engine_main_with_probe(
        cmd_rx,
        state,
        use_libltc,
        event_tx,
        query_ffmpeg_capabilities,
    )
}

/// Injectable I/O sources for the engine loop (the project's `_with` seam
/// convention). Every field has a production default; tests replace only
/// the seams they exercise.
pub type ScanCardsFn = Arc<
    dyn Fn(&CancelToken, Option<&ScanProgress>) -> Result<Vec<SdCardInfo>, String> + Send + Sync,
>;

/// Offload copy runner for `StartOffload` jobs. Mirrors
/// [`crate::offload::run_offload_copy_job`]'s signature so tests can inject
/// a fake runner (full replacement) or a `run_offload_copy_job_with`
/// delegation with an injectable copy backend. May block and poll
/// `ctx.cancel`.
pub type OffloadCopyFn = Arc<
    dyn Fn(
            &crate::job::JobContext,
            Vec<Vec<crate::offload::CopyPlanItem>>,
            Vec<String>,
            std::path::PathBuf,
        ) -> Result<crate::job::JobFinal, crate::job::JobError>
        + Send
        + Sync,
>;

/// Audio-event source drained once per engine tick. The default is
/// AudioCore's own event queue; tests inject a queue they can push to.
pub type AudioEventsFn = Box<dyn Fn(&AudioCore) -> Vec<AudioEvent> + Send>;

/// Audio output initializer. The default calls `AudioCore::init_output`;
/// tests inject a failure so the recovery ladder behaves identically on
/// audio-equipped dev machines and deviceless CI (a successful re-init
/// resets the recovery counter, which would make it environment-dependent).
pub type AudioInitFn =
    Box<dyn Fn(&AudioCore, &str, Option<&str>, u32, u32) -> Result<u32, String> + Send>;

/// Dedicated beep-stream opener (WP1 step 6). The default calls
/// `AudioCore::init_beep_stream`; tests inject fakes so a beep switch is
/// provably isolated from the LTC stream (SD3).
pub type BeepInitFn = Box<dyn Fn(&AudioCore, &str, u32, u32) -> Result<u32, String> + Send>;

/// Stage-2 HW-encoder validation: takes the full (unvalidated) stage-1 caps
/// and returns the reconciled caps after test-encoding every HW candidate.
pub type HwValidateFn = Box<dyn FnOnce(FfmpegCapabilities) -> FfmpegCapabilities + Send>;

pub struct EngineSeams {
    /// ffmpeg capability probe (the `engine_main_with_probe` seam).
    pub ffmpeg_caps: Box<dyn FnOnce() -> FfmpegCapabilities + Send>,
    /// Stage-2 HW-encoder validation + cache reconciliation. The default is
    /// `hw_cache::default_hw_validate`; tests inject an immediate or
    /// channel-gated fake (mirrors the `fake_probe()` precedent).
    pub hw_validate: HwValidateFn,
    /// Card-detection source for offload `ScanCards` jobs. The real
    /// implementation walks `/proc/mounts` / `/sys/class/block`; tests
    /// hand-build `SdCardInfo` values. May block and poll `cancel`.
    pub scan_cards: ScanCardsFn,
    /// Offload copy runner for `StartOffload` jobs. The default is the real
    /// `offload::run_offload_copy_job`; tests inject fakes (stalling
    /// runners, cancel gates, per-device failures). May block and poll
    /// `ctx.cancel`.
    pub offload_copy: OffloadCopyFn,
    /// Audio-event source drained once per engine tick (the recovery-ladder
    /// seam). The default drains AudioCore's own event queue; tests inject
    /// a shared queue they can push `AudioEvent`s into.
    pub audio_events: AudioEventsFn,
    /// Audio output initializer used by `ensure_audio_init` /
    /// `try_init_device`. The default is the real `AudioCore::init_output`.
    pub init_output: AudioInitFn,
    /// Dedicated beep-stream opener used by `cmd_set_beep_device` and the
    /// beep recovery arm. The default is the real `AudioCore::init_beep_stream`.
    pub init_beep_output: BeepInitFn,
}

impl Default for EngineSeams {
    fn default() -> Self {
        EngineSeams {
            ffmpeg_caps: Box::new(query_ffmpeg_capabilities),
            scan_cards: Arc::new(|_cancel, progress| {
                Ok(crate::offload::detect_cards_with_progress(progress))
            }),
            offload_copy: Arc::new(|ctx, plans, names, dest| {
                crate::offload::run_offload_copy_job(ctx, plans, names, dest)
            }),
            audio_events: Box::new(|core| core.drain_events()),
            init_output: Box::new(|core, device_id, beep_device, sample_rate, buffer_size| {
                core.init_outputs(device_id, beep_device, sample_rate, buffer_size)
            }),
            init_beep_output: Box::new(|core, device_id, sample_rate, buffer_size| {
                core.init_beep_stream(device_id, sample_rate, buffer_size)
            }),
            hw_validate: Box::new(hw_cache::default_hw_validate),
        }
    }
}

/// Run the engine loop with injectable I/O seams (testing entry point).
pub fn engine_main_with_seams(
    cmd_rx: Receiver<GuiCommand>,
    state: Arc<ArcSwap<AppStateSnapshot>>,
    use_libltc: bool,
    event_tx: Sender<AudioEvent>,
    seams: EngineSeams,
) {
    engine_main_loop(cmd_rx, state, use_libltc, event_tx, seams)
}

/// Loop-carried mutable state of the engine thread. Owned by
/// [`engine_main_with_probe`] and passed as `&mut` to command/event
/// handlers. The job supervisor deliberately stays outside: many handlers
/// need `&mut` access to both it and `self.current`, which is only possible
/// through disjoint field borrows of separate bindings.
struct EngineLoopState {
    current: AppStateSnapshot,
    last_tick: Instant,
    recovery_attempts: u8,
    /// Dedicated beep stream's soft-recovery attempt counter (SD2:
    /// independent of `recovery_attempts`).
    beep_recovery_attempts: u8,
    log_id_counter: u64,
    last_device_id: Option<String>,
    previous_device: Option<String>,
    /// Last beep device the engine successfully initialised (beep recovery
    /// and revert target); `None` = shared with LTC.
    last_beep_device_id: Option<String>,
    /// Beep selection before the in-flight switch (revert target on
    /// failure, SD3 shape).
    previous_beep_device: Option<String>,
    /// Engine-internal auto-apply latches — user un-ticks survive decode re-runs
    last_auto_applied_ltc_gen: u64,
    last_auto_applied_group_ltc_gen: u64,
    /// Deferred SelectRecording while a folder scan is still in flight
    /// (set by SelectRecording, cleared by SelectFolder, applied when the
    /// scan result arrives).
    pending_recording: Option<usize>,
    /// Engine-owned fault alerts (see `fault.rs`); mirrored into
    /// `current.alerts` by `sync_alerts` right before publication.
    alerts: AlertList,
    /// Publish-gating: last snapshot stored into the ArcSwap.  Idle ticks
    /// produce a byte-identical snapshot, so the clone + store is
    /// skipped until something actually changes.
    last_published: Option<Arc<AppStateSnapshot>>,
    /// Command ack counter — bumped once per drained command and mirrored
    /// into the published snapshot so GUIs can confirm their edits landed
    /// (see `AppStateSnapshot.applied_command_seq`).  The GUI is the sole
    /// producer on the channel, so this matches the sender's seq 1:1.
    applied_command_seq: u64,
    /// Card-detection seam for offload `ScanCards` jobs (default = real
    /// detector; tests inject hand-built cards).
    scan_cards: ScanCardsFn,
    /// Offload copy runner seam (default = real `run_offload_copy_job`;
    /// tests inject fakes through `EngineSeams`).
    offload_copy: OffloadCopyFn,
    /// Audio-output initializer (default = real `AudioCore::init_output`;
    /// tests inject failure for deterministic recovery-ladder behavior).
    audio_init: AudioInitFn,
    /// Dedicated beep-stream opener (default = real `AudioCore::init_beep_stream`;
    /// tests inject fakes to prove beep switches never touch the LTC stream).
    init_beep_output: BeepInitFn,
    /// Stage-2 HW-encoder validation seam, taken once when the stage-1 caps
    /// finish triggers the `HwValidate` job spawn.
    hw_validate: Option<HwValidateFn>,
    /// Untouched-latch (Item 2d): armed by any user command touching
    /// container/encoder/audio-encoder; once armed, the stage-2 arrival
    /// never auto-upgrades the default combination this session.
    encoder_touched: bool,
    /// All persisted sessions (loaded at startup, upserted on create/load).
    sessions: Vec<config::SessionRecord>,
    /// The active session record; mirrored into the snapshot as
    /// `AppStateSnapshot::session` (view). `None` = no active session.
    active_session: Option<config::SessionRecord>,
    /// Tick counter of the playing-state session persist (reset when not
    /// playing or after a persist).
    session_progress_ticks: u64,
    /// Persist interval for the playing-state session persist in ticks
    /// (initialised from `SESSION_PERSIST_EVERY_TICKS`; tests shrink it).
    session_persist_every_ticks: u64,
}

impl EngineLoopState {
    fn new(initial: AppStateSnapshot) -> Self {
        EngineLoopState {
            current: initial,
            alerts: AlertList::new(),
            last_tick: Instant::now(),
            recovery_attempts: 0,
            beep_recovery_attempts: 0,
            log_id_counter: 0,
            last_device_id: None,
            previous_device: None,
            last_beep_device_id: None,
            previous_beep_device: None,
            last_auto_applied_ltc_gen: 0,
            last_auto_applied_group_ltc_gen: 0,
            pending_recording: None,
            last_published: None,
            applied_command_seq: 0,
            scan_cards: Arc::new(|_cancel, progress| {
                Ok(crate::offload::detect_cards_with_progress(progress))
            }),
            offload_copy: Arc::new(|ctx, plans, names, dest| {
                crate::offload::run_offload_copy_job(ctx, plans, names, dest)
            }),
            audio_init: Box::new(|core, device_id, beep_device, sample_rate, buffer_size| {
                core.init_outputs(device_id, beep_device, sample_rate, buffer_size)
            }),
            init_beep_output: Box::new(|core, device_id, sample_rate, buffer_size| {
                core.init_beep_stream(device_id, sample_rate, buffer_size)
            }),
            hw_validate: None,
            encoder_touched: false,
            sessions: Vec::new(),
            active_session: None,
            session_progress_ticks: 0,
            session_persist_every_ticks: SESSION_PERSIST_EVERY_TICKS,
        }
    }
}

/// Like [`engine_main`] but accepts an injectable capability-probe function
/// for testing.
pub fn engine_main_with_probe<F>(
    cmd_rx: Receiver<GuiCommand>,
    state: Arc<ArcSwap<AppStateSnapshot>>,
    use_libltc: bool,
    event_tx: Sender<AudioEvent>,
    probe_fn: F,
) where
    F: FnOnce() -> FfmpegCapabilities + Send + 'static,
{
    engine_main_with_seams(
        cmd_rx,
        state,
        use_libltc,
        event_tx,
        EngineSeams {
            ffmpeg_caps: Box::new(probe_fn),
            ..EngineSeams::default()
        },
    )
}

/// Shared engine loop body, parameterised on the injectable seams.
fn engine_main_loop(
    cmd_rx: Receiver<GuiCommand>,
    state: Arc<ArcSwap<AppStateSnapshot>>,
    use_libltc: bool,
    event_tx: Sender<AudioEvent>,
    seams: EngineSeams,
) {
    let mut initial = AppStateSnapshot::initial();

    // Seed persisted paths into the engine snapshot (output folder,
    // offload parent dir). Input folder is restored by the GUI sending
    // SelectFolder during startup.
    let saved_cfg = config::load();
    config::seed_snapshot_from_config(&mut initial, &saved_cfg);

    let core = AudioCore::new();
    let mut els = EngineLoopState::new(initial);
    raise_previous_crashes(
        &mut els,
        crate::crash_report::crash_reports_dir().as_deref(),
    );
    // Sessions are never auto-activated at startup (restart keeps the
    // reset-to-default behaviour) — only listed for the Continue picker.
    els.sessions = config::load_sessions();
    // Session-conversion defaults profile: persisted, loaded once at
    // startup; setters re-persist on change.
    els.current.session_conversion.defaults = crate::session_conversion::load_session_defaults();
    sync_session_state(&mut els);
    els.scan_cards = seams.scan_cards;
    els.offload_copy = seams.offload_copy;
    els.audio_init = seams.init_output;
    els.init_beep_output = seams.init_beep_output;
    els.hw_validate = Some(seams.hw_validate);
    let audio_events = seams.audio_events;

    // Job supervisor — single channel for all async task result events
    let mut supervisor = JobSupervisor::new();

    // Spawn the ffmpeg capability probe on a background thread (via job supervisor)
    {
        let spec = job::JobSpec {
            kind: JobKind::FfmpegCapProbe,
            name: "ffmpeg-probe",
            units: Vec::new(),
        };
        spawn_job::<JobFinal, _>(&mut supervisor, spec, move |ctx| {
            ctx.progress.set_indeterminate(true);
            let caps = (seams.ffmpeg_caps)();
            Ok(JobFinal::FfmpegCaps { caps: Some(caps) })
        });
    }

    'engine: loop {
        let now = Instant::now();
        els.last_tick = now;

        // 1. Drain all pending commands.  Every successfully received
        //    command bumps the ack counter before dispatch so the
        //    snapshot published at the end of this tick carries it.
        //    `process_command` is the single dispatch site for every
        //    command except Shutdown (which must break this loop).
        loop {
            match cmd_rx.try_recv() {
                Ok(GuiCommand::Shutdown) => {
                    persist_session_progress_if_playing(&mut els);
                    let _ = core.stop_ltc();
                    let _ = core.stop_output();
                    info!("Engine shutdown via Shutdown command");
                    break 'engine;
                }
                Ok(cmd) => {
                    els.applied_command_seq += 1;
                    els.current.applied_command_seq = els.applied_command_seq;
                    process_command(cmd, &core, use_libltc, &event_tx, &mut els, &mut supervisor);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    info!("Engine shutdown via channel disconnect");
                    persist_session_progress_if_playing(&mut els);
                    let _ = core.stop_ltc();
                    let _ = core.stop_output();
                    break 'engine;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }

        // 1.4 Poll supervisor for finished jobs and drain events — unified dispatcher
        //     for all async job results that were started via spawn_job.
        sync_job_statuses(&mut els, &mut supervisor);
        for event in supervisor.drain() {
            if job_event_is_stale(&supervisor.latest_job, &event) {
                continue;
            }
            handle_job_event(&mut els, &mut supervisor, event);
        }

        // 2. Poll current timecode if playing
        if els.current.is_playing {
            els.current.current_timecode = core.current_timecode();
        }
        // 2.1 Session progress: periodically persist the last-emitted TC
        //     while a session is active and playing (tick-counter driven).
        maybe_persist_session_progress(&mut els);

        // 3. Drain events from AudioCore and deliver them to the GUI
        // through the audio-event channel.  Events are a one-shot mailbox,
        // not state — they must not ride in the snapshot (which is also
        // publish-gated: an empty-events tick must compare equal).
        for event in audio_events(&core) {
            handle_event(event, &core, &event_tx, &mut els);
        }

        // 4. Publish state — only when the snapshot actually changed.
        //    (Clap animation is GUI-local since Phase 5: the engine only
        //    bumps `clapper.clap_seq` in `cmd_clap`; no per-tick decay.)
        els.current.audio_recovery_attempts = els.recovery_attempts;
        els.current.beep_recovery_attempts = els.beep_recovery_attempts;
        sync_alerts(&mut els);
        publish_if_changed(&mut els, &state);

        // 5. Sleep until next tick
        let next_tick = els.last_tick + TICK_INTERVAL;
        if let Some(sleep_dur) = next_tick.checked_duration_since(Instant::now()) {
            std::thread::sleep(sleep_dur);
        }
    }

    supervisor.shutdown(Duration::from_secs(2));
}

/// Poll the supervisor for progress snapshots and publish them into the
/// snapshot's job-status map. Only overwrites a job status when the current
/// phase is not terminal (Succeeded/Cancelled/Failed): the poll snapshot
/// always shows Running; the terminal phase comes from the Finished event
/// which apply_outcome sets, and must not be clobbered if the thread hasn't
/// finished yet but the event already arrived.
fn sync_job_statuses(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    let progress_snapshots = supervisor.poll();
    for (_id, kind, snap) in &progress_snapshots {
        let is_terminal = els
            .current
            .jobs
            .get(kind)
            .map(|s| {
                matches!(
                    s.phase(),
                    job::JobPhase::Succeeded | job::JobPhase::Cancelled | job::JobPhase::Failed
                )
            })
            .unwrap_or(false);
        if !is_terminal {
            els.current
                .jobs
                .insert(*kind, JobStatus::from_progress(snap));
        }
    }
}

/// Publish the snapshot only when it differs from the last-published one.
/// Compares against the last-published snapshot *before* cloning: the common
/// idle tick then costs one structural PartialEq and no allocation/deep
/// clone at all.
fn publish_if_changed(els: &mut EngineLoopState, state: &Arc<ArcSwap<AppStateSnapshot>>) {
    let changed = els
        .last_published
        .as_ref()
        .is_none_or(|p| p.as_ref() != &els.current);
    if changed {
        let next = Arc::new(els.current.clone());
        state.store(next.clone());
        els.last_published = Some(next);
    }
}

fn process_command(
    cmd: GuiCommand,
    core: &AudioCore,
    use_libltc: bool,
    event_tx: &Sender<AudioEvent>,
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
) {
    match cmd {
        GuiCommand::StartLtc => cmd_start_ltc(core, els, event_tx),

        GuiCommand::Alert(cmd) => handle_alert_command(cmd, els),

        GuiCommand::StopLtc => {
            // Stamp the emitted TC while is_playing still holds true (the
            // persist helper gates on it), then stop.
            persist_session_progress_if_playing(els);
            let _ = core.stop_ltc();
            els.current.is_playing = false;
            els.current.status.set_audio("Stopped");
        }

        GuiCommand::Reset => {
            let _ = core.reset_ltc(els.current.start_timecode);
            els.current.current_timecode = els.current.start_timecode;
            els.current.status.set_audio("Reset");
        }

        GuiCommand::ToggleLock => {
            els.current.is_locked = !els.current.is_locked;
        }

        GuiCommand::Clap => cmd_clap(core, els),

        GuiCommand::SetStartTimecode(tc) => {
            els.current.start_timecode = tc;
            sync_resume_position(&mut els.current);
        }

        GuiCommand::SetFpsIndex(index) => {
            if index < timecode::FPS_OPTIONS.len() {
                els.current.fps_index = index;
            }
        }

        GuiCommand::SetSampleRate(rate) => {
            els.current.sample_rate = rate;
        }

        GuiCommand::SetDevice(device_id) => cmd_set_ltc_device(core, els, event_tx, device_id),
        GuiCommand::SetBeepDevice(dev) => cmd_set_beep_device(core, els, event_tx, dev),

        GuiCommand::RefreshDevices => cmd_refresh_devices(els),

        GuiCommand::InitAudio => {
            ensure_audio_init(core, els, event_tx);
        }

        GuiCommand::SetLtcChannel(ch) => {
            els.current.ltc_channel = ch;
        }
        GuiCommand::SetBeepChannel(ch) => {
            els.current.beep_channel = ch;
        }
        GuiCommand::SetLtcVolume(vol) => {
            els.current.ltc_volume = vol;
        }
        GuiCommand::SetBeepVolume(vol) => {
            els.current.beep_volume = vol;
        }
        GuiCommand::SetBeepFrequency(freq) => {
            els.current.beep_frequency = freq;
        }
        GuiCommand::SetBeepDuration(dur) => {
            els.current.beep_duration = dur;
        }
        GuiCommand::SetScene(scene) => {
            els.current.clapper.scene = scene;
        }
        GuiCommand::SetTake(take) => {
            els.current.clapper.take = take;
        }
        GuiCommand::SetRoll(roll) => {
            els.current.clapper.roll = roll;
        }
        GuiCommand::SetAutoIncrement(val) => {
            els.current.clapper.auto_increment_take = val;
        }
        GuiCommand::SetTheme(dark) => {
            els.current.is_dark_theme = dark;
        }
        GuiCommand::ToggleTheme => {
            els.current.is_dark_theme = !els.current.is_dark_theme;
        }
        GuiCommand::SetTextScale(percent) => {
            els.current.text_scale_percent = percent.clamp(50, 400);
            crate::config::save_text_scale(els.current.text_scale_percent);
        }
        GuiCommand::ClearLogs => {
            els.current.clapper.logs.clear();
        }

        GuiCommand::SetDecodeFpsIndex(index) => {
            if let Some(opt) = timecode::FPS_OPTIONS.get(index) {
                els.current.decode.fps_index = index;
                info!("Decode FPS set to: {} (index={})", opt.name, index);
            }
        }

        GuiCommand::CancelDecode => cmd_cancel_decode(els, supervisor),

        GuiCommand::DecodeLtcVideoGroup {
            paths,
            stream_index,
            channel_index,
        } => {
            cmd_decode_ltc_video_group(
                els,
                supervisor,
                &paths,
                stream_index,
                channel_index,
                use_libltc,
            );
        }

        GuiCommand::ClearRecordingDecodeState => cmd_clear_recording_decode_state(els, supervisor),

        GuiCommand::ProbeVideo(path) => {
            cmd_probe_video(els, supervisor, path);
        }

        GuiCommand::ParseLtcVideo(path, stream_index, channel_index) => {
            cmd_parse_ltc_video(
                els,
                supervisor,
                &path,
                stream_index,
                channel_index,
                use_libltc,
            );
        }

        GuiCommand::SetLtcDecodeStream(idx) => {
            els.current.decode.selected_stream = idx;
        }

        GuiCommand::SetLtcDecodeChannel(idx) => {
            els.current.decode.selected_channel = idx;
        }

        GuiCommand::ParseLtcWavFile(path) => {
            cmd_parse_ltc_wav_file(els, supervisor, &path, use_libltc);
        }

        GuiCommand::SceneUp => {
            els.current.clapper.scene = els.current.clapper.scene.saturating_add(1);
        }
        GuiCommand::SceneDown => {
            els.current.clapper.scene = els.current.clapper.scene.saturating_sub(1);
        }
        GuiCommand::TakeUp => {
            els.current.clapper.take = els.current.clapper.take.saturating_add(1);
        }
        GuiCommand::TakeDown => {
            els.current.clapper.take = els.current.clapper.take.saturating_sub(1);
        }
        GuiCommand::HourUp => {
            stepper_hour(&mut els.current, 1);
        }
        GuiCommand::HourDown => {
            stepper_hour(&mut els.current, -1);
        }
        GuiCommand::MinuteUp => {
            stepper_minute(&mut els.current, 1);
        }
        GuiCommand::MinuteDown => {
            stepper_minute(&mut els.current, -1);
        }
        GuiCommand::SecondUp => {
            stepper_second(&mut els.current, 1);
        }
        GuiCommand::SecondDown => {
            stepper_second(&mut els.current, -1);
        }
        GuiCommand::FrameUp => {
            stepper_frame(&mut els.current, 1);
        }
        GuiCommand::FrameDown => {
            stepper_frame(&mut els.current, -1);
        }

        GuiCommand::ProbeFileDurations(paths) => {
            cmd_probe_file_durations(els, supervisor, paths);
        }

        GuiCommand::Converter(cmd) => {
            handle_converter_command(cmd, els, supervisor);
        }

        GuiCommand::Offload(cmd) => {
            handle_offload_command(cmd, els, supervisor);
        }

        GuiCommand::Session(cmd) => {
            handle_session_command(cmd, core, els);
        }

        GuiCommand::SessionConversion(cmd) => {
            handle_session_conversion_command(cmd, els, supervisor);
        }

        GuiCommand::Shutdown => {
            // Handled in the engine loop's command drain (it must break the
            // tick loop, which a handler function cannot do). Reaching this
            // arm would mean the drain loop's early dispatch was bypassed.
            warn!("GuiCommand::Shutdown reached process_command — ignored");
        }
    }
}

// ── Transport / audio-device command handlers ──────────────────────────

fn cmd_start_ltc(core: &AudioCore, els: &mut EngineLoopState, event_tx: &Sender<AudioEvent>) {
    ensure_audio_init(core, els, event_tx);
    if !els.current.audio_initialized {
        els.current
            .status
            .set_audio("Cannot start — audio not initialized");
        return;
    }
    let state = &mut els.current;
    // Q4: start from the frozen resume position (current_timecode), not
    // from start_timecode — a plain stop keeps the position so Start
    // resumes. Start-TC edits while stopped re-sync the position (see
    // `sync_resume_position`); Reset returns to start_timecode.
    match core.start_ltc(
        state.current_timecode,
        state.fps(),
        state.drop_frame(),
        state.ltc_channel,
        state.ltc_volume,
    ) {
        Ok(()) => {
            state.is_playing = true;
            state.status.set_audio("Streaming LTC");
        }
        Err(e) => {
            error!("Failed to start LTC: {}", e);
            state.status.set_audio(format!("Start failed: {}", e));
        }
    }
}

/// The clap status decision, extracted pure: the missing-beep branch is
/// keyed **only** on whether the `play_beep` call itself succeeded. A
/// working beep route therefore never reports "no beep" — even a stale
/// `Failed` status cannot trigger it while `play_beep` succeeded. `None` =
/// normal clap status; `Some(reason)` = clap without beep, reason typed off
/// the published status.
fn clap_missing_beep_reason(beep_ok: bool, beep_stream: &BeepStreamStatus) -> Option<String> {
    if beep_ok {
        return None;
    }
    Some(match beep_stream {
        BeepStreamStatus::Failed(e) => e.clone(),
        _ => "audio not initialized".to_string(),
    })
}

fn cmd_clap(core: &AudioCore, els: &mut EngineLoopState) {
    let state = &mut els.current;
    // Beep synthesis runs at the beep output's own actual rate (F4). An
    // unavailable beep (dedicated open failed — SD4, or no audio at all)
    // keeps every clap bookkeeping step and only reports honestly.
    let beep_ok = core
        .play_beep(
            state.beep_frequency,
            state.beep_duration,
            state.beep_volume,
            state.beep_channel,
        )
        .is_ok();
    // Clap animation is GUI-local: only the monotonic trigger counter and
    // the clap log/take/status move here.
    state.clapper.clap_seq = state.clapper.clap_seq.wrapping_add(1);

    let tc_str = timecode::timecode_to_string(state.current_timecode, state.drop_frame());
    let ms_str = timecode::timecode_to_ms_string(state.current_timecode, state.fps());
    els.log_id_counter += 1;
    let ts = timecode::chrono_now_string();
    let note = format!("Scene {}", state.clapper.scene);

    state.clapper.logs.push(ClapLogItem {
        id: els.log_id_counter,
        timestamp: ts,
        timecode: tc_str,
        milliseconds: ms_str,
        note,
    });
    while state.clapper.logs.len() > MAX_CLAP_LOGS {
        state.clapper.logs.remove(0);
    }

    if state.clapper.auto_increment_take {
        state.clapper.take = state.clapper.take.saturating_add(1);
    }
    match clap_missing_beep_reason(beep_ok, &state.beep_stream) {
        None => state.status.set_audio("Clap!"),
        // SD4: the status line says the beep is unavailable, typed off
        // state.beep_stream — no string matching.
        Some(reason) => {
            state
                .status
                .set_audio(format!("Clap! (no beep: {})", reason));
        }
    }
}

fn cmd_set_ltc_device(
    core: &AudioCore,
    els: &mut EngineLoopState,
    event_tx: &Sender<AudioEvent>,
    device_id: String,
) {
    let old_ltc_id = els.current.selected_device.clone().unwrap_or_default();

    if els.current.is_playing {
        let _ = core.stop_ltc();
        els.current.is_playing = false;
    }

    let _ = core.stop_output();
    els.current.audio_initialized = false;

    els.previous_device = els.current.selected_device.clone();
    els.current.selected_device = Some(device_id);

    if !try_init_device(core, els) {
        // Revert to previous device
        els.current.selected_device = els.previous_device.take();
        if try_init_device(core, els) {
            els.current
                .status
                .set_audio("Device selection reverted to previous");
        } else {
            // Previous selection may have been automatic (None);
            // fall back to the default/first device.
            ensure_audio_init(core, els, event_tx);
        }
        return;
    }

    // WP1 step 8: re-resolve the beep unit against the new LTC device.
    let new_ltc_id = els.current.selected_device.clone().unwrap_or_default();
    let re_resolved =
        ltc_switch_beep_re_resolution(&els.current.beep_selected_device, &old_ltc_id, &new_ltc_id);
    if re_resolved != els.current.beep_selected_device {
        els.current.beep_selected_device = re_resolved;
    }
    let beep_now = els.current.beep_selected_device.clone();
    let dedicated = match &beep_now {
        Some(id) => !id.is_empty() && *id != new_ltc_id,
        None => false,
    };
    if dedicated {
        let id = beep_now.unwrap_or_default();
        let sample_rate = els.current.sample_rate;
        if (els.init_beep_output)(core, &id, sample_rate, BUFFER_SIZE).is_ok() {
            els.current.beep_stream = BeepStreamStatus::Running;
            els.last_beep_device_id = Some(id);
        } else {
            els.current.beep_stream =
                BeepStreamStatus::Failed(format!("beep device '{}' failed to re-open", id));
        }
    } else if els.last_beep_device_id.is_some() {
        // The beep was dedicated and now resolves shared (pinned id followed
        // the new LTC device): drop the dedicated unit.
        core.close_beep_stream();
        els.current.beep_stream = BeepStreamStatus::SharedWithLtc;
        els.last_beep_device_id = None;
    }
}

/// Select the beep output device (`None` = same as LTC, SD1). A
/// dedicated-direction change opens/replaces only the beep unit; a
/// shared-direction change (`None`, empty, or the LTC device id) closes the
/// dedicated unit and routes the beep back into the LTC stream's shared
/// ring. In both directions `is_playing` is never cleared and the LTC
/// stream is never re-initialised (SD3/F2).
///
/// On a failed open (SD4, "revert and show the real state"): the routing
/// and selection revert to the previous setting and the published status
/// then reflects the ACTUAL route — `SharedWithLtc`/`Running` when the
/// revert re-established a working beep route, `Failed` only when the
/// revert itself cannot re-open the previous dedicated device (no working
/// route left). Never any fallback to the LTC device or any other device.
///
/// Notification policy: exactly one `StreamError { kind: Beep }` per
/// failure transition — the switch failure always notifies; a failed
/// revert notifies again (the user must be told the beep is now genuinely
/// unavailable; the persistent Settings note keeps that visible).
fn cmd_set_beep_device(
    core: &AudioCore,
    els: &mut EngineLoopState,
    event_tx: &Sender<AudioEvent>,
    device: Option<String>,
) {
    let ltc_device_id = els.current.selected_device.clone().unwrap_or_default();
    let shared_direction = match &device {
        None => true,
        Some(id) => id.is_empty() || *id == ltc_device_id,
    };

    if shared_direction {
        els.previous_beep_device = els.current.beep_selected_device.clone();
        els.current.beep_selected_device = device.clone();
        // F2: dropping the dedicated unit only re-routes play_beep into the
        // shared ring — the LTC stream keeps running and playing.
        core.close_beep_stream();
        els.current.beep_stream = BeepStreamStatus::SharedWithLtc;
        els.last_beep_device_id = None;
        config::save_beep_device(device.as_deref());
        els.current.status.set_audio("Beep output: same as LTC");
        return;
    }

    let id = device.unwrap_or_default();
    let sample_rate = els.current.sample_rate;
    els.previous_beep_device = els.current.beep_selected_device.clone();
    els.current.beep_selected_device = Some(id.clone());

    match (els.init_beep_output)(core, &id, sample_rate, BUFFER_SIZE) {
        Ok(_) => {
            // The dedicated unit opened (typed outcome of the seam call) —
            // the beep is Running; the unit's own rate lives in audio-core.
            els.current.beep_stream = BeepStreamStatus::Running;
            els.last_beep_device_id = Some(id.clone());
            config::save_beep_device(Some(&id));
            els.current.status.set_audio(format!("Beep output: {}", id));
        }
        Err(e) => {
            // SD4, "revert and show the real state": the failure itself is
            // reported by exactly one notification; the published status is
            // then whatever route the revert actually re-established.
            warn!("Beep device '{}' failed to open: {}", id, e);
            let _ = event_tx.send(AudioEvent::StreamError {
                kind: AudioStreamKind::Beep,
                message: format!("Beep device '{}' failed to open ({})", id, e),
            });
            els.current.beep_selected_device = els.previous_beep_device.take();
            let prev = els.current.beep_selected_device.clone();
            let prev_dedicated = match &prev {
                Some(p) => !p.is_empty() && *p != ltc_device_id,
                None => false,
            };
            if prev_dedicated {
                let prev = prev.unwrap_or_default();
                match (els.init_beep_output)(core, &prev, sample_rate, BUFFER_SIZE) {
                    Ok(_) => {
                        // Working dedicated route restored: publish the real
                        // state, never Failed.
                        els.current.beep_stream = BeepStreamStatus::Running;
                        els.last_beep_device_id = Some(prev.clone());
                        els.current
                            .status
                            .set_audio(format!("Beep output: {}", prev));
                    }
                    Err(revert_err) => {
                        // No working route left — Failed is the real state,
                        // and the failed revert notifies on its own.
                        warn!(
                            "Beep device '{}' also failed to re-open: {}",
                            prev, revert_err
                        );
                        els.current.beep_stream = BeepStreamStatus::Failed(revert_err.clone());
                        let _ = event_tx.send(AudioEvent::StreamError {
                            kind: AudioStreamKind::Beep,
                            message: format!(
                                "Beep device '{}' also failed to open — clap has no beep ({})",
                                prev, revert_err
                            ),
                        });
                        els.current
                            .status
                            .set_audio("Beep unavailable — clap has no beep");
                    }
                }
            } else {
                // Shared route restored (close is infallible): real state.
                core.close_beep_stream();
                els.last_beep_device_id = None;
                els.current.beep_stream = BeepStreamStatus::SharedWithLtc;
                els.current.status.set_audio("Beep output: same as LTC");
            }
        }
    }
}

fn cmd_refresh_devices(els: &mut EngineLoopState) {
    match audio_core::list_audio_devices() {
        Ok(devices) => {
            els.current.devices = devices;
            // Drop the selection if the chosen device vanished;
            // the next init falls back to the default/first device.
            if let Some(ref id) = els.current.selected_device {
                if !els.current.devices.iter().any(|d| &d.id == id) {
                    els.current.selected_device = None;
                }
            }
            els.current
                .status
                .set_audio(format!("{} devices found", els.current.devices.len()));
        }
        Err(e) => {
            error!("Failed to list devices: {}", e);
            els.current
                .status
                .set_audio(format!("Device scan failed: {}", e));
        }
    }
}

fn cmd_cancel_decode(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    let state = &mut els.current;
    supervisor.cancel(JobKind::LtcDecode);
    supervisor.cancel(JobKind::LtcGroupDecode);
    if let Some(status) = state.jobs.get_mut(&JobKind::LtcDecode) {
        status.progress.phase = job::JobPhase::Cancelled;
        status.progress.message = "Canceled by user".to_string();
    }
    if let Some(status) = state.jobs.get_mut(&JobKind::LtcGroupDecode) {
        status.progress.phase = job::JobPhase::Cancelled;
        status.progress.message = "Canceled by user".to_string();
    }
    state.status.set_decode("Decode canceled by user");
}

fn cmd_clear_recording_decode_state(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    let state = &mut els.current;
    state.decode.result = None;
    state.decode.error = None;
    state.decode.probe = None;
    supervisor.cancel(JobKind::LtcDecode);
    state
        .jobs
        .insert(JobKind::LtcDecode, job::JobStatus::idle());
    state.decode.generation = state.decode.generation.wrapping_add(1);
    state.decode.group_paths = Vec::new();
    state.decode.group_results = Vec::new();
    supervisor.cancel(JobKind::LtcGroupDecode);
    state
        .jobs
        .insert(JobKind::LtcGroupDecode, job::JobStatus::idle());
    state.decode.group_generation = state.decode.group_generation.wrapping_add(1);
}

// ── Converter command handling ─────────────────────────────────────────

/// Apply a converter command. Commands that are simple field assignments go
/// through [`apply_simple_converter_setting`]; commands with additional
/// side-effects get their own handler.
fn handle_converter_command(
    cmd: ConverterCommand,
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
) {
    use ConverterCommand as C;
    // Untouched-latch (Item 2d): an explicit user choice of container or
    // encoder arms the latch — the stage-2 default upgrade never overrides it.
    match cmd {
        C::SetContainer(_) | C::SetVideoCodec(_) | C::SetAudioEncoder(_) => {
            els.encoder_touched = true;
        }
        _ => {}
    }
    match cmd {
        C::SelectFolder(path) => cmd_select_folder(els, supervisor, path),
        C::SetFileSelected {
            group,
            path,
            selected,
        } => {
            if els.current.converter.selected_group_idx == Some(group) {
                let files: Vec<PathBuf> = els
                    .current
                    .converter
                    .groups
                    .get(group)
                    .map(|g| g.files.clone())
                    .unwrap_or_default();
                // Absent entry means "all selected"; the first toggle
                // materializes the full set so the edit is a delta on it.
                let entry = els
                    .current
                    .converter
                    .group_file_selection
                    .entry(group)
                    .or_insert_with(|| files.iter().cloned().collect());
                if selected {
                    entry.insert(path);
                } else {
                    entry.remove(&path);
                }
                // Normalize: a set equal to the full file list is the
                // default and is stored as such (no entry).
                if files.iter().all(|f| entry.contains(f)) {
                    els.current.converter.group_file_selection.remove(&group);
                }
                recompute_converter_derived(&mut els.current);
            } else {
                warn!(
                    "SetFileSelected ignored — group {} is not the selected recording",
                    group
                );
            }
        }
        C::SetAllGroupFiles { group, selected } => {
            if els.current.converter.selected_group_idx == Some(group) {
                if selected {
                    // Absent entry = all selected (the default representation).
                    els.current.converter.group_file_selection.remove(&group);
                } else {
                    // Deselect everything: an empty set (the empty selection
                    // engages the NoFilesSelected blocker).
                    els.current
                        .converter
                        .group_file_selection
                        .insert(group, std::collections::BTreeSet::new());
                }
                recompute_converter_derived(&mut els.current);
            } else {
                warn!(
                    "SetAllGroupFiles ignored — group {} is not the selected recording",
                    group
                );
            }
        }
        C::SelectRecording(idx) => {
            if supervisor.is_running(JobKind::FolderScan) {
                info!(
                    "SelectRecording({}) deferred — folder scan still in progress",
                    idx,
                );
                els.pending_recording = Some(idx);
            } else {
                apply_recording_selection(els, supervisor, idx);
            }
        }
        C::SetContainer(container) => {
            els.current.converter.settings.container = container;
            // Re-select best defaults for the new container
            if let Some(ref caps) = els.current.ffmpeg_caps {
                apply_available_defaults(
                    &mut els.current.converter.settings.container,
                    &mut els.current.converter.settings.video_encoder,
                    &mut els.current.converter.settings.audio_encoder,
                    caps,
                );
            }
            recompute_converter_derived(&mut els.current);
        }
        C::SwapChannelMapCells(row, col) => {
            els.current.converter.settings.channel_map.swap(row, col);
            recompute_converter_derived(&mut els.current);
        }
        C::SetOutputFolder(folder) => apply_set_output_folder(&mut els.current, folder),
        C::StartConversion => cmd_start_conversion(els, supervisor),
        C::CancelConversion => cmd_cancel_conversion(els, supervisor),
        other => {
            if apply_simple_converter_setting(&mut els.current.converter.settings, &other) {
                recompute_converter_derived(&mut els.current);
            } else {
                warn!("Unhandled converter command: {:?}", other);
                let fault = FaultKind::UnhandledCommand {
                    module: "converter",
                };
                raise_fault(els, fault.clone(), fault.summary(), format!("{other:?}"));
            }
        }
    }
}

/// Try to apply `cmd` as a simple "assign one settings field" converter
/// command. Returns false for commands with side-effects beyond a field
/// assignment (`SetContainer`, `SwapChannelMapCells`, `SetOutputFolder`,
/// `SelectFolder`, `SelectRecording`, `StartConversion`, `CancelConversion`)
/// — those have dedicated arms in [`handle_converter_command`].
fn apply_simple_converter_setting(
    settings: &mut crate::state::ConverterUserSettings,
    cmd: &ConverterCommand,
) -> bool {
    use ConverterCommand as C;
    match cmd {
        C::SetMetadataOnly(v) => settings.metadata_only = *v,
        C::SetGenerateSyntheticVideo(v) => settings.generate_synthetic_video = *v,
        C::SetCopyVideo(v) => settings.copy_video = *v,
        C::SetSplitTracks(v) => settings.split_tracks = *v,
        C::SetDropLtcTrack(v) => settings.drop_ltc_track = *v,
        C::SetConcatAudio(v) => settings.concat_audio = *v,
        C::SetStartFromLtc(v) => settings.set_start_from_ltc = *v,
        C::SetEmbedCameraMetadata(v) => settings.embed_camera_metadata = *v,
        C::SetLtcFileIndex(v) => settings.ltc_file_idx = *v,
        C::SetVideoCodec(c) => settings.video_encoder = c.clone(),
        C::SetAudioEncoder(e) => settings.audio_encoder = e.clone(),
        C::SetFilenamePrefix(p) => settings.filename_prefix = p.clone(),
        C::SetAudioSuffixTemplate(t) => settings.audio_suffix_template = t.clone(),
        C::SetVideoSuffixTemplate(t) => settings.video_suffix_template = t.clone(),
        _ => return false,
    }
    true
}

fn cmd_select_folder(els: &mut EngineLoopState, supervisor: &mut JobSupervisor, path: PathBuf) {
    let current = &mut els.current;
    current.converter.groups.clear();
    current.converter.groups_folder = Some(path.clone());
    els.pending_recording = None; // new scan invalidates any deferred selection
    current.converter.selected_group_idx = None;
    current.converter.probes.clear();
    current.converter.probes_generation = 0;
    // A fresh scan invalidates all per-group file selections.
    current.converter.group_file_selection.clear();
    current
        .jobs
        .entry(JobKind::Conversion)
        .or_insert_with(JobStatus::idle);
    current
        .jobs
        .entry(JobKind::FolderScan)
        .or_insert_with(JobStatus::idle);
    current
        .jobs
        .entry(JobKind::ClipProbe)
        .or_insert_with(JobStatus::idle);
    // Fresh scan — reset user-set flag so the next recording
    // selection re-defaults output_folder to the record's
    // parent dir.
    current.converter.settings.output_folder_user_set = false;
    // Persist input folder
    config::save_input_folder(&path);
    let scan_path = path.clone();
    let spec = job::JobSpec {
        kind: JobKind::FolderScan,
        name: "folder-scan",
        units: Vec::new(),
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        ctx.progress.set_indeterminate(true);
        let groups = crate::file_pattern::match_files_all_patterns(&scan_path);
        info!(
            "Folder scan complete: {} — {} group(s) matched",
            scan_path.display(),
            groups.len(),
        );
        Ok(JobFinal::FolderScan {
            path: scan_path,
            groups,
        })
    });
    recompute_converter_derived(current);
}

fn cmd_start_conversion(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    if els.current.job(JobKind::Conversion).phase() == job::JobPhase::Running {
        warn!("Conversion already in progress — ignoring duplicate StartConversion");
        return;
    }
    let Some(settings) = assemble_converter_settings(&els.current) else {
        let msg = "Cannot start conversion — no recording group selected or settings incomplete"
            .to_string();
        els.current.status.set_converter(msg.clone());
        warn!("{}", msg);
        return;
    };
    if settings.input_files.is_empty() {
        let msg = "Cannot start conversion — no files selected";
        els.current.status.set_converter(msg);
        warn!("{}", msg);
        return;
    }
    let caps = els.current.ffmpeg_caps.clone();
    // Cancel any previous conversion job first
    supervisor.cancel(JobKind::Conversion);
    let spec = job::JobSpec {
        kind: JobKind::Conversion,
        name: "conversion",
        units: vec![job::UnitSpec {
            weight: 1.0,
            label: "conversion".into(),
        }],
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        spawn_conversion_job(ctx, settings, caps)
    });
    // Immediately reflect running state in snapshot
    els.current.jobs.insert(
        JobKind::Conversion,
        JobStatus::running("Conversion started…"),
    );
    els.current.status.set_converter("Conversion started…");
    info!("Conversion started via engine StartConversion command (job-based)");
}

fn cmd_cancel_conversion(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    supervisor.cancel(JobKind::Conversion);
    if let Some(status) = els.current.jobs.get_mut(&JobKind::Conversion) {
        status.progress.phase = job::JobPhase::Cancelled;
        status.error = Some("Cancelled by user".to_string());
    }
    els.current.status.set_converter("Conversion canceled");
    info!("Conversion cancel signaled via engine CancelConversion command (job-based)");
}

fn cmd_probe_file_durations(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    paths: Vec<PathBuf>,
) {
    if supervisor.is_running(JobKind::DurationProbe) {
        info!("Duration probe already in progress — ignoring duplicate ProbeFileDurations");
        return;
    }
    els.current.file_durations.clear();
    let spec = job::JobSpec {
        kind: JobKind::DurationProbe,
        name: "duration-probe",
        units: vec![job::UnitSpec {
            weight: 1.0,
            label: "duration probe".into(),
        }],
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        ctx.progress.set_indeterminate(true);
        for path in paths {
            if ctx.cancel.is_cancelled() {
                return Ok(JobFinal::DurationsDone);
            }
            let secs = crate::duration::file_duration_secs(&path);
            ctx.emit(JobItem::DurationResult { path, secs });
        }
        Ok(JobFinal::DurationsDone)
    });
}

fn cmd_probe_video(els: &mut EngineLoopState, supervisor: &mut JobSupervisor, path: String) {
    if supervisor.is_running(JobKind::VideoProbe) {
        info!("Video probe already in progress — ignoring duplicate ProbeVideo");
        return;
    }
    info!(
        "Probing video file for audio streams (async via job): {}",
        path
    );
    els.current.decode.probe = None;
    els.current.decode.error = None;
    els.current
        .status
        .set_decode(format!("Probing video: {}", path));
    let path_clone = path.clone();
    let spec = job::JobSpec {
        kind: JobKind::VideoProbe,
        name: "video-probe",
        units: Vec::new(),
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        ctx.progress.set_indeterminate(true);
        let result =
            crate::ffprobe::probe_video_audio(Path::new(&path_clone)).map_err(|e| e.to_string());
        Ok(JobFinal::VideoProbe { result })
    });
}

// ── Decode command handlers ────────────────────────────────────────────

fn cmd_decode_ltc_video_group(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    paths: &[String],
    stream_index: usize,
    channel_index: usize,
    use_libltc: bool,
) {
    if paths.is_empty() {
        return;
    }
    if supervisor.is_running(JobKind::LtcGroupDecode) {
        info!("LTC group decode already in progress — ignoring duplicate DecodeLtcVideoGroup");
        return;
    }
    let total = paths.len();
    let decoder_name = if use_libltc { "libltc" } else { "builtin" };
    info!(
        "LTC group decode requested: {} clip(s), stream={}, channel={}, decoder={}, fps={}",
        total,
        stream_index,
        channel_index,
        decoder_name,
        els.current.decode_fps(),
    );

    // Reset group decode state with new generation
    let state = &mut els.current;
    state.decode.group_generation = state.decode.group_generation.wrapping_add(1);
    state.decode.group_paths = paths.iter().map(PathBuf::from).collect();
    state.decode.group_results = vec![ClipDecodeState::Pending; total];
    // Pre-populate job status so CancelDecode can eager-cancel before poll()
    state.jobs.insert(
        JobKind::LtcGroupDecode,
        JobStatus::running(format!("Decoding LTC group: 0/{} clips", total)),
    );
    state
        .status
        .set_decode(format!("Decoding LTC group: 0/{} clips", total));

    let capture_gen = state.decode.group_generation;
    let decode_fps = state.decode_fps();
    let decode_drop_frame = state.decode_drop_frame();

    let paths: Vec<String> = paths.to_vec();
    let spec = job::JobSpec {
        kind: JobKind::LtcGroupDecode,
        name: "ltc-group-decode",
        units: (0..total)
            .map(|_| job::UnitSpec {
                weight: 1.0 / total as f32,
                label: "clip".into(),
            })
            .collect(),
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        let cancel = ctx.cancel.inner().clone();
        for (idx, path) in paths.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                info!("LTC group decode canceled at clip {}/{}", idx, total);
                return Err(job::JobError::Cancelled);
            }

            let clip_unit = ctx.progress.unit(idx);
            let clip_name = path
                .rsplit('/')
                .next()
                .or_else(|| path.rsplit('\\').next())
                .unwrap_or(path);
            clip_unit.set_label(clip_name.to_string());
            clip_unit.set_message(format!("Clip {}/{}", idx + 1, total));

            info!(
                "LTC group decode clip {}/{} started: {}",
                idx + 1,
                total,
                path
            );
            let result = crate::decode::decode_video_channel(
                crate::decode::VideoDecodeRequest {
                    path: Path::new(path),
                    stream_index,
                    channel_index,
                    use_libltc,
                    decode_fps,
                    decode_drop_frame,
                    cancel: Some(&cancel),
                },
                capture_gen,
                &|_| {},
                Some(clip_unit),
            )
            .map(Box::new)
            .map_err(|e| e.to_string());
            if ctx.cancel.is_cancelled() {
                return Err(job::JobError::Cancelled);
            }
            ctx.progress.unit(idx).finish();

            info!(
                "LTC group decode clip {}/{} finished: {} — {}",
                idx + 1,
                total,
                path,
                if result.is_ok() { "OK" } else { "FAILED" },
            );

            ctx.emit(JobItem::ClipLtcResult { index: idx, result });
        }
        info!(
            "LTC group decode thread finished — all {} clips processed",
            total
        );
        Ok(JobFinal::NoPayload)
    });
}

fn cmd_parse_ltc_video(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    path: &str,
    stream_index: usize,
    channel_index: usize,
    use_libltc: bool,
) {
    if supervisor.is_running(JobKind::LtcDecode) {
        info!("LTC decode already in progress — ignoring duplicate ParseLtcVideo");
        return;
    }
    let decoder_name = if use_libltc { "libltc" } else { "builtin" };
    info!(
        "LTC video decode requested: {} (stream={}, channel={}, decoder={}, fps={})",
        path,
        stream_index,
        channel_index,
        decoder_name,
        els.current.decode_fps(),
    );

    let state = &mut els.current;
    state.decode.result = None;
    state.decode.error = None;
    state.decode.generation = state.decode.generation.wrapping_add(1);
    let msg = format!(
        "Extracting audio from: {} stream={} ch={}",
        path, stream_index, channel_index,
    );
    state.status.set_decode(msg.clone());
    state
        .jobs
        .insert(JobKind::LtcDecode, JobStatus::running(msg));

    let capture_gen = state.decode.generation;
    let decode_fps = state.decode_fps();
    let decode_drop_frame = state.decode_drop_frame();

    // Hardening: validate the selection against the probe data so a
    // stale or out-of-range GUI state fails fast with a clear message
    // instead of invoking ffmpeg on a nonexistent stream.
    if let Some(ref probe) = state.decode.probe {
        if let Err(e) = validate_stream_channel_selection(probe, stream_index, channel_index) {
            let available: Vec<usize> = probe.streams.iter().map(|s| s.stream_index).collect();
            let msg = match &e {
                StreamSelectionError::MissingStream { stream } => format!(
                    "Stream {stream} not found in '{path}' (available audio streams: {available:?})"
                ),
                StreamSelectionError::ChannelOutOfRange { channel, channels } => format!(
                    "Channel {channel} out of range for stream {stream_index} in '{path}' ({channels} channels available)"
                ),
            };
            error!("LTC video decode rejected: {}", msg);
            if let Some(status) = state.jobs.get_mut(&JobKind::LtcDecode) {
                status.progress.phase = job::JobPhase::Failed;
                status.error = Some(msg.clone());
            }
            state.decode.error = Some(msg.clone());
            state.status.set_decode(format!("Parse failed: {}", msg));
            return;
        }
    }

    let path_job = path.to_string();
    let spec = job::JobSpec {
        kind: JobKind::LtcDecode,
        name: "ltc-video-decode",
        units: vec![
            job::UnitSpec {
                weight: 0.5,
                label: "extract".into(),
            },
            job::UnitSpec {
                weight: 0.5,
                label: "decode".into(),
            },
        ],
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        let cancel = ctx.cancel.inner().clone();
        let extract_unit = ctx.progress.unit(0);
        extract_unit.set_message("extracting audio…");
        let on_extract = |frac: f32| {
            extract_unit.set_fraction(frac);
        };

        let decode_unit = ctx.progress.unit(1);
        decode_unit.set_message("decoding LTC…");

        let result = crate::decode::decode_video_channel(
            crate::decode::VideoDecodeRequest {
                path: Path::new(&path_job),
                stream_index,
                channel_index,
                use_libltc,
                decode_fps,
                decode_drop_frame,
                cancel: Some(&cancel),
            },
            capture_gen,
            &on_extract,
            Some(decode_unit),
        );
        extract_unit.set_fraction(1.0);

        match result {
            Ok(r) => Ok(JobFinal::Decode {
                result: Ok(r),
                path: PathBuf::from(&path_job),
            }),
            Err(LtcDecodeError::Cancelled) => Err(job::JobError::Cancelled),
            Err(e) => Ok(JobFinal::Decode {
                result: Err(e),
                path: PathBuf::from(&path_job),
            }),
        }
    });
}

/// Why a stream/channel selection cannot be decoded from a probed video
/// file. Internal to the engine; call sites render the user-facing message
/// (including path and available-stream context) into the snapshot strings.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamSelectionError {
    MissingStream { stream: usize },
    ChannelOutOfRange { channel: usize, channels: usize },
}

impl std::fmt::Display for StreamSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamSelectionError::MissingStream { stream } => {
                write!(f, "Stream {stream} not found")
            }
            StreamSelectionError::ChannelOutOfRange { channel, channels } => {
                write!(
                    f,
                    "Channel {channel} out of range ({channels} channels available)"
                )
            }
        }
    }
}

/// Validate a stream/channel selection against a video probe. Returns a
/// typed error when the selection cannot be decoded, `Ok(())` when the
/// selection is valid.
fn validate_stream_channel_selection(
    probe: &VideoAudioProbe,
    stream_index: usize,
    channel_index: usize,
) -> Result<(), StreamSelectionError> {
    match probe
        .streams
        .iter()
        .find(|s| s.stream_index == stream_index)
    {
        None => Err(StreamSelectionError::MissingStream {
            stream: stream_index,
        }),
        Some(s) if channel_index >= s.channels => Err(StreamSelectionError::ChannelOutOfRange {
            channel: channel_index,
            channels: s.channels,
        }),
        Some(_) => Ok(()),
    }
}

fn cmd_parse_ltc_wav_file(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    path: &str,
    use_libltc: bool,
) {
    // Allow a re-decode once the published phase is terminal: the Finished
    // event already arrived, but the supervisor reaps the finished thread in
    // the next tick's poll, so `is_running` stays true for one tick. During
    // that window a user's cancel-then-redecode command must not be silently
    // ignored (the stale-event gate discards the old job's late events).
    let decode_phase_terminal = els
        .current
        .jobs
        .get(&JobKind::LtcDecode)
        .map(|s| {
            matches!(
                s.phase(),
                job::JobPhase::Succeeded | job::JobPhase::Cancelled | job::JobPhase::Failed
            )
        })
        .unwrap_or(false);
    if supervisor.is_running(JobKind::LtcDecode) && !decode_phase_terminal {
        info!("LTC decode already in progress — ignoring duplicate ParseLtcWavFile");
        return;
    }
    let decoder_name = if use_libltc { "libltc" } else { "builtin" };
    info!(
        "LTC decode requested for: {} (decoder: {}, fps: {})",
        path,
        decoder_name,
        els.current.decode_fps()
    );

    // Quick open to calculate chunk count
    let config = DecodeConfig::default();
    let chunk_count = match audio_core::count_chunks_in_wav(Path::new(path), &config) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to open WAV for chunked decode: {}", e);
            let state = &mut els.current;
            state.decode.error = Some(e.clone());
            state.status.set_decode(format!("Parse failed: {}", e));
            if let Some(status) = state.jobs.get_mut(&JobKind::LtcDecode) {
                status.progress.phase = job::JobPhase::Failed;
                status.error = Some(e.clone());
            }
            return;
        }
    };

    let state = &mut els.current;
    state.decode.result = None;
    state.decode.error = None;
    state.decode.generation = state.decode.generation.wrapping_add(1);
    let msg = format!(
        "Decoding LTC from: {} [{}] at {:.2} fps ({} chunks)",
        path,
        decoder_name,
        state.decode_fps(),
        chunk_count
    );
    state.status.set_decode(msg.clone());
    state
        .jobs
        .insert(JobKind::LtcDecode, JobStatus::running(msg));

    let decode_fps = state.decode_fps();
    let decode_drop_frame = state.decode_drop_frame();

    info!(
        "Spawning chunked decode ({} chunks, decoder={}, fps={})",
        chunk_count, decoder_name, decode_fps
    );

    let path_job = path.to_string();
    let spec = job::JobSpec {
        kind: JobKind::LtcDecode,
        name: "ltc-wav-decode",
        units: vec![job::UnitSpec {
            weight: 1.0,
            label: "decode".into(),
        }],
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        crate::decode::run_wav_decode_job_with(
            ctx,
            PathBuf::from(&path_job),
            chunk_count,
            &mut |dp| {
                crate::decode::decode_wav_core(
                    Path::new(&path_job),
                    crate::decode::WavDecodeParams {
                        use_libltc,
                        single_pass: false,
                        decode_fps,
                        decode_drop_frame,
                    },
                    Some(chunk_count),
                    Some(&dp.cancel_flag),
                    Some(dp),
                )
                .map(|outcome| outcome.result)
            },
        )
    });
}

// ── Stepper helpers ─────────────────────────────────────────────────────

/// Q4 resume rule: any start-TC mutation while NOT playing also moves the
/// resume position (`current_timecode`) to the new start TC, so the next
/// `StartLtc` begins there. While playing the steppers are locked in the
/// GUIs and the position is owned by the running stream — never touched.
fn sync_resume_position(state: &mut AppStateSnapshot) {
    if !state.is_playing {
        state.current_timecode = state.start_timecode;
    }
}

fn stepper_hour(state: &mut AppStateSnapshot, delta: i32) {
    let mut tc = state.start_timecode;
    tc.hours = (tc.hours as i32 + delta).rem_euclid(24) as u32;
    state.start_timecode = tc;
    sync_resume_position(state);
}

fn stepper_minute(state: &mut AppStateSnapshot, delta: i32) {
    let mut tc = state.start_timecode;
    tc.minutes = (tc.minutes as i32 + delta).rem_euclid(60) as u32;
    state.start_timecode = tc;
    sync_resume_position(state);
}

fn stepper_second(state: &mut AppStateSnapshot, delta: i32) {
    let mut tc = state.start_timecode;
    tc.seconds = (tc.seconds as i32 + delta).rem_euclid(60) as u32;
    state.start_timecode = tc;
    sync_resume_position(state);
}

fn stepper_frame(state: &mut AppStateSnapshot, delta: i32) {
    let mut tc = state.start_timecode;
    let max_frame = (state.fps().round() as u32).saturating_sub(1);
    tc.frames = (tc.frames as i32 + delta).rem_euclid(max_frame as i32 + 1) as u32;
    state.start_timecode = tc;
    sync_resume_position(state);
}

// ── Audio init ──────────────────────────────────────────────────────────

/// Pure beep-device resolution for init (WP1 step 5): `Some(id)` only when
/// `id` exists in `devices` **and** differs from the LTC device id;
/// anything else routes the beep shared with LTC (SD1). The stored
/// selection itself is never modified here.
fn resolve_beep_device(
    selected: &Option<String>,
    devices: &[AudioDeviceInfo],
    ltc_device_id: &str,
) -> Option<String> {
    match selected {
        Some(id) if !devices.iter().any(|d| &d.id == id) => None,
        Some(id) if id == ltc_device_id => None,
        other => other.clone(),
    }
}

/// Pure re-resolution of the beep selection after a successful LTC device
/// switch (WP1 step 8): a beep id pinned to the *old* LTC device follows
/// the new one; a genuinely distinct device keeps its own id; shared stays
/// shared.
fn ltc_switch_beep_re_resolution(
    beep_selected: &Option<String>,
    old_ltc: &str,
    new_ltc: &str,
) -> Option<String> {
    match beep_selected {
        Some(id) if id == old_ltc && id != new_ltc => Some(new_ltc.to_string()),
        other => other.clone(),
    }
}

/// Map audio-core's typed post-init beep state onto the published
/// [`BeepStreamStatus`] (SD4).
fn beep_stream_status(state: audio_core::BeepOutputState) -> BeepStreamStatus {
    match state {
        audio_core::BeepOutputState::SharedWithLtc => BeepStreamStatus::SharedWithLtc,
        audio_core::BeepOutputState::Dedicated { .. } => BeepStreamStatus::Running,
        audio_core::BeepOutputState::Unavailable(e) => BeepStreamStatus::Failed(e),
    }
}

fn ensure_audio_init(
    core: &AudioCore,
    els: &mut EngineLoopState,
    event_tx: &Sender<AudioEvent>,
) -> bool {
    let state = &mut els.current;
    if state.audio_initialized {
        return true;
    }

    let device_id = match &state.selected_device {
        Some(id) if state.devices.iter().any(|d| &d.id == id) => id.clone(),
        _ if !state.devices.is_empty() => {
            let fallback = state.devices[0].id.clone();
            state.selected_device = Some(fallback.clone());
            fallback
        }
        _ => String::new(),
    };

    let max_attempts = 3;
    let mut last_error = String::new();
    let beep_device = resolve_beep_device(&state.beep_selected_device, &state.devices, &device_id);

    for attempt in 1..=max_attempts {
        match (els.audio_init)(
            core,
            &device_id,
            beep_device.as_deref(),
            state.sample_rate,
            BUFFER_SIZE,
        ) {
            Ok(actual_rate) => {
                state.sample_rate = actual_rate;
                state.audio_initialized = true;
                state.sample_format_name = core.sample_format_name();
                els.last_device_id = Some(device_id.clone());
                els.last_beep_device_id = beep_device.clone();
                els.recovery_attempts = 0;
                // Publish the beep-output state the init produced (SD4): a
                // failed dedicated beep open lands in Failed here while the
                // LTC stream is up.
                state.beep_stream = beep_stream_status(core.beep_status());
                info!(
                    "Audio initialized at {} Hz on device {}",
                    actual_rate, device_id
                );
                return true;
            }
            Err(e) => {
                last_error = e;
                if audio_core::is_permanent_device_error(&last_error) {
                    error!("Permanent audio error: {}", last_error);
                    break;
                }
                if attempt < max_attempts {
                    let delay = Duration::from_millis(50 * (1 << (attempt - 1)));
                    warn!(
                        "Audio init attempt {}/{} failed ({}), retrying in {:?}",
                        attempt, max_attempts, last_error, delay
                    );
                    std::thread::sleep(delay);
                }
            }
        }
    }

    error!(
        "Audio init failed after {} attempts: {}",
        max_attempts, last_error
    );
    state
        .status
        .set_audio(format!("Audio init failed: {}", last_error));
    let _ = event_tx.send(AudioEvent::StreamError {
        kind: audio_core::AudioStreamKind::Ltc,
        message: last_error.clone(),
    });
    false
}

fn try_init_device(core: &AudioCore, els: &mut EngineLoopState) -> bool {
    let state = &mut els.current;
    let device_id = match &state.selected_device {
        Some(id) if state.devices.iter().any(|d| &d.id == id) => id.clone(),
        _ => return false,
    };

    let beep_device = resolve_beep_device(&state.beep_selected_device, &state.devices, &device_id);
    match (els.audio_init)(
        core,
        &device_id,
        beep_device.as_deref(),
        state.sample_rate,
        BUFFER_SIZE,
    ) {
        Ok(actual_rate) => {
            state.sample_rate = actual_rate;
            state.audio_initialized = true;
            state.sample_format_name = core.sample_format_name();
            els.last_device_id = Some(device_id);
            els.last_beep_device_id = beep_device;
            els.recovery_attempts = 0;
            state.beep_stream = beep_stream_status(core.beep_status());
            info!("Device switched, audio at {} Hz", actual_rate);
            true
        }
        Err(e) => {
            error!("Device init failed: {}", e);
            state.audio_initialized = false;
            false
        }
    }
}

// ── Event handling ──────────────────────────────────────────────────────

/// The recovery ladder's decision, extracted from `handle_event` as a pure
/// function (unit-tested as a decision table). `handle_event` executes the
/// returned action.
#[derive(Clone, Debug, PartialEq)]
enum RecoveryAction {
    /// Full teardown-and-recreate (`StreamDead`) — never consumes a soft
    /// attempt: the scheduler watchdog has already exhausted its own soft
    /// attempts before emitting `StreamDead`.
    HardReset,
    /// A soft recovery attempt: bump the counter to `next` and re-init.
    Attempt { next: u8 },
    /// Soft attempts exhausted — stop playback, freeze the counter.
    Exhausted,
}

fn recovery_action(event: &AudioEvent, attempts: u8) -> Option<RecoveryAction> {
    match event {
        AudioEvent::StreamDead { .. } => Some(RecoveryAction::HardReset),
        AudioEvent::RecoveryNeeded { .. } | AudioEvent::StreamDied => {
            if attempts < MAX_RECOVERY_ATTEMPTS {
                Some(RecoveryAction::Attempt { next: attempts + 1 })
            } else {
                Some(RecoveryAction::Exhausted)
            }
        }
        _ => None,
    }
}

fn handle_event(
    event: AudioEvent,
    core: &AudioCore,
    event_tx: &Sender<AudioEvent>,
    els: &mut EngineLoopState,
) {
    let event_str = match &event {
        AudioEvent::StreamError { message: msg, .. } => {
            format!("Audio stream error: {}", msg)
        }
        AudioEvent::StreamDied => "Audio stream died".to_string(),
        AudioEvent::StreamRecovering { attempt } => {
            format!("Stream recovering (attempt {})", attempt)
        }
        AudioEvent::StreamDead { .. } => "Audio stream permanently dead".to_string(),
        AudioEvent::RecoveryNeeded { reason, .. } => {
            format!("Recovery needed: {}", reason)
        }
        AudioEvent::Underrun { .. } => "Audio underrun".to_string(),
        AudioEvent::FramesDropped { total } => format!("{} frames dropped", total),
    };

    warn!("{}", event_str);

    // SD2: one decision table, kind-aware routing — the counter consumed
    // (and the recovery executed) belong to the stream the event names.
    let kind = event.stream_kind();
    let attempts = match kind {
        AudioStreamKind::Ltc => els.recovery_attempts,
        AudioStreamKind::Beep => els.beep_recovery_attempts,
    };
    match recovery_action(&event, attempts) {
        Some(RecoveryAction::HardReset) => {
            // Full teardown-and-recreate: drop the orphaned cpal::Stream,
            // wait for OS driver cleanup, then re-init and restart if playing.
            // The scheduler watchdog already exhausted 3 soft-recovery attempts
            // before emitting StreamDead, so this is the final hard reset.
            els.current
                .status
                .set_audio("Stream dead — performing hard reset");
            attempt_recovery(core, els, event_tx, kind);
        }
        Some(RecoveryAction::Attempt { next }) => {
            match kind {
                AudioStreamKind::Ltc => els.recovery_attempts = next,
                AudioStreamKind::Beep => els.beep_recovery_attempts = next,
            }
            els.current.status.set_audio(format!(
                "Recovery attempt {}/{}",
                next, MAX_RECOVERY_ATTEMPTS
            ));
            attempt_recovery(core, els, event_tx, kind);
        }
        Some(RecoveryAction::Exhausted) => {
            match kind {
                AudioStreamKind::Ltc => {
                    els.current.is_playing = false;
                    els.current.status.set_audio("Recovery exhausted");
                }
                // SD2/SD4: beep exhaustion must never take LTC playback down;
                // the published beep status turns Failed (clap has no beep).
                AudioStreamKind::Beep => {
                    els.current.beep_stream = BeepStreamStatus::Failed(
                        "dedicated beep stream recovery exhausted".to_string(),
                    );
                    els.current
                        .status
                        .set_audio("Beep recovery exhausted — clap has no beep");
                }
            }
        }
        None => {}
    }

    let _ = event_tx.send(event);
}

fn attempt_recovery(
    core: &AudioCore,
    els: &mut EngineLoopState,
    event_tx: &Sender<AudioEvent>,
    kind: AudioStreamKind,
) {
    match kind {
        // Beep arm: cycle only the beep unit — the LTC stream and its
        // attached shared ring are untouched (SD2/F2).
        AudioStreamKind::Beep => {
            core.close_beep_stream();
            let Some(id) = els.last_beep_device_id.clone() else {
                // No dedicated beep device configured — nothing to recover.
                els.current.beep_stream = BeepStreamStatus::SharedWithLtc;
                return;
            };
            let sample_rate = els.current.sample_rate;
            els.current.beep_stream =
                match (els.init_beep_output)(core, &id, sample_rate, BUFFER_SIZE) {
                    Ok(_) => BeepStreamStatus::Running,
                    Err(e) => {
                        warn!("Beep stream recovery failed for '{}': {}", id, e);
                        BeepStreamStatus::Failed(e)
                    }
                };
        }
        // Ltc arm: today's full teardown-and-recreate. The subsequent
        // ensure_audio_init re-derives the beep device from snapshot state,
        // so the beep routing is rebuilt identically in both modes (F2).
        AudioStreamKind::Ltc => {
            let was_playing = els.current.is_playing;
            let stored_tc = els.current.current_timecode;

            let _ = core.stop_ltc();
            let _ = core.stop_output();
            els.current.audio_initialized = false;
            els.current.is_playing = false;

            // Allow 150ms for the OS audio driver to release the hardware lock
            // (ALSA/PulseAudio/PipeWire cleanup after dropping the cpal::Stream)
            std::thread::sleep(Duration::from_millis(150));

            if ensure_audio_init(core, els, event_tx) && was_playing {
                let _ = core.reset_ltc(stored_tc);
                match core.start_ltc(
                    stored_tc,
                    els.current.fps(),
                    els.current.drop_frame(),
                    els.current.ltc_channel,
                    els.current.ltc_volume,
                ) {
                    Ok(()) => {
                        els.current.is_playing = true;
                        els.current.current_timecode = stored_tc;
                        info!("Recovery succeeded");
                    }
                    Err(e) => {
                        error!("Recovery start_ltc failed: {}", e);
                    }
                }
            }
        }
    }
}

/// Apply an ffmpeg capability probe result to the current snapshot.
fn apply_ffmpeg_probe_result(current: &mut AppStateSnapshot, caps: FfmpegCapabilities) {
    current.ffmpeg_caps = Some(caps.clone());
    info!(
        "ffmpeg capability probe complete: {} encoder(s), {} format(s), hw_vaapi={}, hw_vulkan={}",
        caps.available_encoders.len(),
        caps.available_formats.len(),
        caps.hw.vaapi_device.is_some(),
        caps.hw.vulkan_available,
    );
    // Repair user settings defaults now that caps are available
    apply_available_defaults(
        &mut current.converter.settings.container,
        &mut current.converter.settings.video_encoder,
        &mut current.converter.settings.audio_encoder,
        &caps,
    );
    recompute_converter_derived(current);
}

// ── Job-event dispatch ──────────────────────────────────────────────────

/// Dispatch a (non-stale) job event to its per-kind handler. The outer
/// match is on `JobKind` — a closed enum with no wildcard arm, so adding a
/// new `JobKind` without a handler is a compile error. Payload mismatches
/// within a kind are logged and raised as engine-owned alerts, never
/// silently dropped.
/// Record a job's internal failure as an engine-owned alert. Worker
/// failures are shown through the job status and raise nothing; only a
/// panic or an invariant violation (typed through `JobFailureCause`) is the
/// app's own fault.
fn note_job_failure(els: &mut EngineLoopState, kind: JobKind, outcome: &JobOutcome) {
    let (fault, detail) = match outcome {
        JobOutcome::Failed {
            cause: job::JobFailureCause::Panic,
            log,
            ..
        } => (FaultKind::JobPanic { job: kind }, log.clone()),
        JobOutcome::Failed {
            cause: job::JobFailureCause::Invariant,
            error,
            ..
        } => (FaultKind::JobInvariant { job: kind }, error.clone()),
        _ => return,
    };
    raise_fault(els, fault.clone(), fault.summary(), detail);
}

/// A `JobFinal` that does not belong to its `JobKind`: by the job system's
/// own design always a bug. Keeps the log line and raises an alert; the
/// caller keeps deciding how to proceed.
fn report_unexpected_payload(
    els: &mut EngineLoopState,
    kind: JobKind,
    stage: PayloadStage,
    payload: &JobFinal,
) {
    warn!(
        "JobKind::{kind:?} {stage:?} with unexpected payload: {:?}",
        payload
    );
    let fault = FaultKind::PayloadMismatch { job: kind, stage };
    raise_fault(els, fault.clone(), fault.summary(), format!("{payload:?}"));
}

/// Raise an engine-owned alert (aggregating per `FaultKind`) and log it.
fn raise_fault(els: &mut EngineLoopState, kind: FaultKind, summary: String, detail: String) -> u64 {
    let detail = detail.chars().take(MAX_DETAIL_CHARS).collect::<String>();
    let id = els
        .alerts
        .raise(kind.clone(), summary, detail, std::time::SystemTime::now());
    error!("Fault alert {id} raised: {kind}");
    id
}

/// Mirror the alert list into the snapshot (right before publication).
fn sync_alerts(els: &mut EngineLoopState) {
    els.current.alerts = els.alerts.alerts().to_vec();
}

/// Newest previous-crash reports listed at start, one alert each.
const MAX_PREVIOUS_CRASH_ALERTS: usize = 3;
/// Header lines of a crash report quoted into the alert `detail`.
const CRASH_DETAIL_LINES: usize = 15;

/// Raise one `PreviousCrash` alert per pending crash report in `dir`
/// (newest first, at most [`MAX_PREVIOUS_CRASH_ALERTS`]). `None` raises
/// nothing. Runs once at engine start, before the first tick.
fn raise_previous_crashes(els: &mut EngineLoopState, dir: Option<&std::path::Path>) {
    use crate::crash_report as crash;
    let Some(dir) = dir else {
        return;
    };
    for path in crash::pending_crash_reports(dir)
        .into_iter()
        .take(MAX_PREVIOUS_CRASH_ALERTS)
    {
        let detail = match crash::load_crash_report(&path) {
            Ok(_) => crash::report_head(&path, CRASH_DETAIL_LINES),
            Err(e) => e.to_string(),
        };
        let fault = FaultKind::PreviousCrash { path: path.clone() };
        raise_fault(els, fault.clone(), fault.summary(), detail);
    }
}

/// Mark the file behind every dismissed `PreviousCrash` alert as
/// dismissed, so it is not listed again on the next start.
fn retire_previous_crashes(kinds: impl IntoIterator<Item = FaultKind>) {
    for kind in kinds {
        if let FaultKind::PreviousCrash { path } = kind {
            if let Err(e) = crate::crash_report::mark_dismissed(&path) {
                warn!("Previous crash report not marked as dismissed: {e}");
            }
        }
    }
}

fn handle_alert_command(cmd: crate::command::AlertCommand, els: &mut EngineLoopState) {
    use crate::command::AlertCommand;
    match cmd {
        AlertCommand::Dismiss(id) => {
            if let Some(kind) = els.alerts.dismiss(id) {
                retire_previous_crashes([kind]);
            }
        }
        AlertCommand::DismissAll => {
            retire_previous_crashes(els.alerts.dismiss_all());
        }
    }
    sync_alerts(els);
}

/// True when `event` belongs to a superseded job: its JobId does not match
/// the most recently spawned job for that kind (tracked in
/// `JobSupervisor.latest_job`). Events from jobs whose kind was never
/// spawned are also stale (defensive). Stale-result gating: without this,
/// a cancelled job's late Finished event would clobber the state written
/// by its replacement.
fn job_event_is_stale(
    latest_job: &std::collections::HashMap<JobKind, job::JobId>,
    event: &JobEvent,
) -> bool {
    let (event_job, event_kind) = match event {
        JobEvent::Finished { job, kind, .. } => (*job, *kind),
        JobEvent::Item { job, kind, .. } => (*job, *kind),
    };
    latest_job.get(&event_kind) != Some(&event_job)
}

fn handle_job_event(els: &mut EngineLoopState, supervisor: &mut JobSupervisor, event: JobEvent) {
    match event {
        JobEvent::Finished {
            kind,
            outcome,
            payload,
            ..
        } => {
            note_job_failure(els, kind, &outcome);
            match kind {
                JobKind::Conversion => on_conversion_finished(els, outcome, payload),
                JobKind::FfmpegCapProbe => {
                    on_ffmpeg_caps_finished(els, supervisor, outcome, payload)
                }
                JobKind::HwValidate => on_hw_validate_finished(els, outcome, payload),
                JobKind::FolderScan => on_folder_scan_finished(els, supervisor, outcome, payload),
                JobKind::VideoProbe => on_video_probe_finished(els, outcome, payload),
                JobKind::OffloadScan => on_offload_scan_finished(els, supervisor, outcome, payload),
                JobKind::DurationProbe => on_duration_probe_finished(els, outcome, payload),
                JobKind::OffloadCopy => on_offload_copy_finished(els, outcome, payload),
                JobKind::LtcDecode => on_ltc_decode_finished(els, outcome, payload),
                JobKind::LtcGroupDecode => on_group_decode_finished(els, outcome, payload),
                JobKind::ClipProbe => on_clip_probes_finished(els, outcome, payload),
                JobKind::SessionPreflight => on_session_preflight_finished(els, outcome, payload),
                JobKind::SessionConversion => on_session_conversion_finished(els, outcome, payload),
            }
        }
        JobEvent::Item { kind, item, .. } => match (kind, item) {
            (JobKind::DurationProbe, JobItem::DurationResult { path, secs }) => {
                on_duration_result(els, path, secs);
            }
            (JobKind::LtcGroupDecode, JobItem::ClipLtcResult { index, result }) => {
                on_group_clip_result(els, index, result);
            }
            (kind, item) => {
                warn!("Unhandled job item event for kind {:?}: {:?}", kind, item);
                let fault = FaultKind::UnhandledItem { job: kind };
                raise_fault(els, fault.clone(), fault.summary(), format!("{item:?}"));
            }
        },
    }
}

fn on_conversion_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::Conversion) {
        status.apply_outcome(&outcome);
    }
    // A `JobFinal::Conversion` payload only rides success (failure paths
    // emit `NoPayload` by design), so the payload is decoded per outcome.
    let payload_encoder_used = match (&outcome, payload) {
        (JobOutcome::Succeeded { .. }, JobFinal::Conversion { encoder_used, .. }) => {
            info!("Conversion finished: encoder_used={:?}", encoder_used);
            Some(encoder_used)
        }
        (JobOutcome::Succeeded { .. }, other) => {
            report_unexpected_payload(els, JobKind::Conversion, PayloadStage::Succeeded, &other);
            None
        }
        _ => None,
    };
    match (payload_encoder_used, outcome) {
        (Some(encoder_used), JobOutcome::Succeeded { .. }) => {
            recompute_converter_derived(&mut els.current);
            match encoder_used {
                Some(enc) => els
                    .current
                    .status
                    .set_converter(format!("Conversion completed — video encoder: {}", enc)),
                None => els.current.status.set_converter("Conversion completed"),
            }
            info!("Engine-owned conversion completed successfully (job)");
        }
        (None, JobOutcome::Succeeded { .. }) => {
            // Outcome applied, but the payload was not the expected one —
            // do not fabricate a completion message.
            recompute_converter_derived(&mut els.current);
        }
        (_, JobOutcome::Cancelled { .. }) => {
            recompute_converter_derived(&mut els.current);
            els.current.status.set_converter("Conversion canceled");
            info!("Engine-owned conversion cancelled (job)");
        }
        (_, JobOutcome::Failed { error, .. }) => {
            if let Some(status) = els.current.jobs.get_mut(&JobKind::Conversion) {
                status.error = Some(error.clone());
            }
            recompute_converter_derived(&mut els.current);
            els.current
                .status
                .set_converter(format!("Conversion failed: {}", error));
            warn!("Engine-owned conversion failed: {}", error);
        }
    }
}

fn on_ffmpeg_caps_finished(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    outcome: JobOutcome,
    payload: JobFinal,
) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::FfmpegCapProbe) {
        status.apply_outcome(&outcome);
    }
    match payload {
        JobFinal::FfmpegCaps {
            caps: Some(full_caps),
        } => {
            // Stage 1: publish the caps with all HW encoders withheld, except
            // those vouched for by a key-matching validation cache. No codec's
            // encoder chain empties without its HW candidates (every codec has
            // a software fallback), so no readiness blocker appears.
            let cache = hw_cache::cache_dir().and_then(|dir| hw_cache::load_hw_cache(&dir));
            let published = hw_cache::publish_stage1_caps(&full_caps, cache.as_ref());
            let withheld = full_caps
                .available_encoders
                .len()
                .saturating_sub(published.available_encoders.len());
            info!(
                "stage-1 caps published: {} encoder(s) ({} HW encoder(s) withheld pending validation)",
                published.available_encoders.len(),
                withheld,
            );
            apply_ffmpeg_probe_result(&mut els.current, published);
            // Stage 2: validate every HW candidate in the background and
            // reconcile the result (and the cache) when it lands.
            spawn_hw_validate_job(els, supervisor, full_caps);
        }
        JobFinal::FfmpegCaps { caps: None } => {
            warn!("FFmpeg capability probe returned no caps");
            recompute_converter_derived(&mut els.current);
        }
        other => {
            report_unexpected_payload(els, JobKind::FfmpegCapProbe, PayloadStage::Finished, &other);
        }
    }
}

/// Spawn the stage-2 `HwValidate` job: runs the (cache-reconciling) full
/// HW-encoder validation over the full stage-1 encoder list on a background
/// thread. Single-job-at-a-time per kind plus the stale-event gate drops a
/// late stage-2 finish from a superseded probe.
fn spawn_hw_validate_job(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    full_caps: FfmpegCapabilities,
) {
    let Some(hw_validate) = els.hw_validate.take() else {
        warn!("no hw_validate seam available — skipping stage-2 HW validation");
        return;
    };
    let spec = job::JobSpec {
        kind: JobKind::HwValidate,
        name: "hw-validate",
        units: Vec::new(),
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        ctx.progress.set_indeterminate(true);
        let caps = hw_validate(full_caps);
        Ok(JobFinal::FfmpegCaps { caps: Some(caps) })
    });
}

fn on_hw_validate_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::HwValidate) {
        status.apply_outcome(&outcome);
    }
    match payload {
        JobFinal::FfmpegCaps { caps: Some(caps) } => {
            info!(
                "stage-2 HW validation reconciled caps: {} encoder(s)",
                caps.available_encoders.len(),
            );
            apply_ffmpeg_probe_result(&mut els.current, caps.clone());
            // Item 2d — untouched-latch default upgrade: while the user has
            // not touched container/encoder settings this session, re-pick
            // the best combination so a newly validated HW encoder can
            // become the default. Encoder choices are not persisted across
            // sessions, so the flip cannot survive a restart.
            if !els.encoder_touched {
                let (container, video_encoder, audio_encoder) = select_best_combination(&caps);
                let settings = &mut els.current.converter.settings;
                if settings.container != container
                    || settings.video_encoder != video_encoder
                    || settings.audio_encoder != audio_encoder
                {
                    info!(
                        "stage-2 default upgrade: container={} video={} audio={} (user untouched)",
                        container, video_encoder, audio_encoder,
                    );
                    settings.container = container;
                    settings.video_encoder = video_encoder;
                    settings.audio_encoder = audio_encoder;
                }
            }
        }
        JobFinal::FfmpegCaps { caps: None } => {
            warn!("HW validation returned no caps");
        }
        other => {
            report_unexpected_payload(els, JobKind::HwValidate, PayloadStage::Finished, &other);
        }
    }
}

fn on_folder_scan_finished(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    outcome: JobOutcome,
    payload: JobFinal,
) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::FolderScan) {
        status.apply_outcome(&outcome);
    }
    match payload {
        JobFinal::FolderScan { path, groups } => {
            if Some(&path) == els.current.converter.groups_folder.as_ref() {
                els.current.converter.groups = groups;
                info!(
                    "Folder scan complete: {} group(s)",
                    els.current.converter.groups.len()
                );
                if let Some(idx) = els.pending_recording.take() {
                    info!(
                        "Applying deferred SelectRecording({}) after folder scan",
                        idx
                    );
                    apply_recording_selection(els, supervisor, idx);
                }
            } else {
                warn!("Discarding stale supervisor folder scan result (path mismatch)");
            }
        }
        other => {
            report_unexpected_payload(els, JobKind::FolderScan, PayloadStage::Finished, &other);
        }
    }
}

fn on_video_probe_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::VideoProbe) {
        status.apply_outcome(&outcome);
    }
    match payload {
        JobFinal::VideoProbe { result } => match result {
            Ok(probe) => {
                els.current.decode.probe = Some(probe.clone());
                els.current.decode.selected_stream = 0;
                els.current.decode.selected_channel = 0;
                els.current.decode.error = None;
                els.current.status.set_decode(format!(
                    "Video probed: {} audio stream(s), {} total channel(s)",
                    probe.streams.len(),
                    probe.total_audio_channels,
                ));
                info!(
                    "Video probe succeeded (job): {} streams, {} channels",
                    probe.streams.len(),
                    probe.total_audio_channels
                );
            }
            Err(e) => {
                els.current.decode.probe = None;
                els.current.decode.error = Some(e.clone());
                els.current
                    .status
                    .set_decode(format!("Video probe failed: {}", e));
                error!("Video probe failed (job): {}", e);
            }
        },
        other => {
            report_unexpected_payload(els, JobKind::VideoProbe, PayloadStage::Finished, &other);
        }
    }
}

fn on_offload_scan_finished(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    outcome: JobOutcome,
    payload: JobFinal,
) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::OffloadScan) {
        status.apply_outcome(&outcome);
    }
    let mut cards = match payload {
        JobFinal::OffloadScan { cards } => cards,
        other => {
            report_unexpected_payload(els, JobKind::OffloadScan, PayloadStage::Finished, &other);
            return;
        }
    };
    // Apply default selection (latest recording day) to each card.
    let file_paths: Vec<PathBuf> = cards
        .iter()
        .flat_map(|c| c.files.iter().map(|f| f.path.clone()))
        .collect();
    for card in &mut cards {
        let sel = crate::offload::default_selection(&card.files);
        crate::offload::apply_selection(card, sel);
    }
    els.current.offload.cards = cards;
    // Explain the day-filter default: which recording day the pre-selection
    // covers (selection-defect E in the phase-1 plan — a partial 0/N
    // pre-selection is otherwise unexplained in the tab).
    els.current.offload.selected_day = els
        .current
        .offload
        .cards
        .iter()
        .flat_map(|c| c.files.iter())
        .filter_map(|f| f.modified)
        .map(|dt| dt.date_naive())
        .max()
        .map(|d| d.format("%Y-%m-%d").to_string());
    els.current.offload.file_durations.clear();
    els.current.offload.durations_version = els.current.offload.durations_version.wrapping_add(1);

    if els.current.offload.cards.is_empty() {
        info!(
            "Offload card scan complete: 0 cards — if your card reader \
             is connected, check that the card is mounted and has \
             video/audio files"
        );
    } else {
        info!(
            "Offload card scan complete: {} card(s)",
            els.current.offload.cards.len()
        );
        // Spawn async duration probe for all scanned files
        let spec = job::JobSpec {
            kind: JobKind::DurationProbe,
            name: "offload-dur-probe",
            units: Vec::new(),
        };
        spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
            ctx.progress.set_indeterminate(true);
            for path in file_paths {
                if ctx.cancel.is_cancelled() {
                    break;
                }
                let secs = crate::duration::file_duration_secs(&path);
                ctx.emit(job::JobItem::DurationResult { path, secs });
            }
            Ok(JobFinal::DurationsDone)
        });
    }
}

fn on_duration_result(els: &mut EngineLoopState, path: PathBuf, secs: Option<f64>) {
    // Write to converter file_durations
    els.current.file_durations.insert(path.clone(), secs);
    // Write to offload file_durations
    els.current.offload.file_durations.insert(path, secs);
    els.current.offload.durations_version = els.current.offload.durations_version.wrapping_add(1);
}

fn on_duration_probe_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::DurationProbe) {
        status.apply_outcome(&outcome);
    }
    match payload {
        JobFinal::DurationsDone => info!("Duration probe complete"),
        other => {
            report_unexpected_payload(els, JobKind::DurationProbe, PayloadStage::Finished, &other);
        }
    }
}

fn on_offload_copy_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    let cancelled = matches!(outcome, JobOutcome::Cancelled { .. });
    let (completed_devices, failed_devices, cancelled, payload_failures, mut warnings) = {
        let status = match els.current.jobs.get_mut(&JobKind::OffloadCopy) {
            Some(status) => status,
            None => return,
        };
        status.apply_outcome(&outcome);
        // Compose the run summary from the unit states — the per-device
        // state machine is the source of truth. On cancellation the payload
        // is `NoPayload` (typed cancellation, job.rs), so the Done units are
        // the only record of devices that finished before the cancel.
        let units = status.units().to_vec();
        let completed_from_units: Vec<String> = units
            .iter()
            .filter(|u| u.state == job::UnitState::Done)
            .map(|u| u.label.clone())
            .collect();
        let failed: Vec<String> = units
            .iter()
            .filter(|u| u.state == job::UnitState::Failed)
            .map(|u| u.label.clone())
            .collect();
        let (completed, payload_failures, payload_warnings) = match &payload {
            JobFinal::OffloadCopy {
                completed_devices,
                failures,
                warnings,
            } if !cancelled => (
                completed_devices.clone(),
                failures.clone(),
                warnings.clone(),
            ),
            _ => (completed_from_units, Vec::new(), Vec::new()),
        };
        (
            completed,
            failed,
            cancelled,
            payload_failures,
            payload_warnings,
        )
    };

    for name in &completed_devices {
        if !els.current.offload.completed_devices.contains(name) {
            els.current.offload.completed_devices.push(name.clone());
        }
    }
    for card in &els.current.offload.cards {
        if completed_devices.contains(&card.device_name) && !card.issues.is_empty() {
            warnings.push(format!(
                "{}: listing incomplete ({} scan issue(s))",
                card.device_name,
                card.issues.len()
            ));
        }
    }
    els.current.offload.run_summary = Some(crate::offload::OffloadRunSummary {
        completed_devices: completed_devices.clone(),
        failed_devices,
        failures: payload_failures,
        warnings,
        cancelled,
    });

    if cancelled {
        info!(
            "Offload copy was cancelled by user: {} device(s) completed before cancel",
            completed_devices.len(),
        );
        els.current.offload.error = Some("Canceled by user".to_string());
        els.current.status.set_offload("Offload canceled");
        // No converter handoff on cancel: the destination is partial.
        return;
    }

    info!(
        "Offload copy finished: {} device(s) copied, {} failed of {}",
        completed_devices.len(),
        els.current
            .offload
            .run_summary
            .as_ref()
            .map(|s| s.failed_devices.len())
            .unwrap_or(0),
        els.current.offload.device_totals.len(),
    );
    let parent = els.current.offload.parent_folder.clone();
    // The offload→converter handoff (version + parent) must only fire
    // when the destination actually received files: a fully-failed or
    // empty offload must not yank the converter to an empty folder.
    if !completed_devices.is_empty() {
        let target = parent.map(|p| p.join(&els.current.offload.parent_name));
        els.current.offload.last_offload_parent = target;
        els.current.offload.last_offload_version =
            els.current.offload.last_offload_version.wrapping_add(1);
        // Session link: record the destination on the active session so
        // phase 4's session-default conversion can find the media.
        if let (Some(dest), Some(rec)) = (
            els.current
                .offload
                .last_offload_parent
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            &mut els.active_session,
        ) {
            if !rec.offload_destinations.contains(&dest) {
                rec.offload_destinations.push(dest);
                let snapshot = rec.clone();
                save_session_logged(&snapshot);
                upsert_session(&mut els.sessions, snapshot);
                sync_session_state(els);
            }
        }
    }
    let failed_count = els
        .current
        .offload
        .run_summary
        .as_ref()
        .map(|s| s.failed_devices.len())
        .unwrap_or(0);
    let status_msg = if failed_count > 0 {
        format!(
            "Offload complete: {} copied, {} failed",
            completed_devices.len(),
            failed_count,
        )
    } else {
        format!(
            "Offload complete: {} device(s) copied",
            completed_devices.len(),
        )
    };
    els.current.status.set_offload(status_msg);
}

fn on_ltc_decode_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::LtcDecode) {
        status.apply_outcome(&outcome);
    }
    if matches!(outcome, job::JobOutcome::Cancelled { .. }) {
        els.current.decode.result = None;
        els.current.decode.error = None;
        els.current.status.set_decode("Decode canceled");
        return;
    }
    let (result, path) = match payload {
        JobFinal::Decode { result, path } => (result, path),
        other => {
            report_unexpected_payload(els, JobKind::LtcDecode, PayloadStage::Finished, &other);
            return;
        }
    };
    let generation = els.current.decode.generation;
    match result {
        Ok(r) => {
            let first_offset = r.first_ltc_timecode_secs;
            info!(
                "LTC decode result: path={}, fps={:.2}, valid={}/{}, \
                 confidence={:.1}%, first_ltc_timecode_secs={:.3}s",
                path.display(),
                r.detected_fps,
                r.valid_frames,
                r.total_possible_frames,
                r.avg_confidence * 100.0,
                first_offset,
            );
            els.current.decode.result = Some(r.clone());
            els.current.decode.error = None;
            let summary = format!(
                "LTC decode: {} frames (confidence {:.1}%, {} fps{})",
                r.valid_frames,
                r.avg_confidence * 100.0,
                r.detected_fps,
                if r.drop_frame { " DF" } else { "" },
            );
            els.current.status.set_decode(summary);
            if generation > els.last_auto_applied_ltc_gen {
                auto_apply_ltc_to_settings(&mut els.current, &path.to_string_lossy());
                els.last_auto_applied_ltc_gen = generation;
                recompute_converter_derived(&mut els.current);
            }
        }
        Err(LtcDecodeError::Cancelled) => {
            els.current.decode.result = None;
            els.current.decode.error = None;
            els.current.status.set_decode("Decode canceled");
        }
        Err(e) => {
            let msg = e.to_string();
            els.current.decode.result = None;
            els.current.decode.error = Some(msg.clone());
            els.current
                .status
                .set_decode(format!("Parse failed: {}", msg));
            error!("LTC decode failed: {} — {}", path.display(), msg);
        }
    }
}

fn on_group_clip_result(
    els: &mut EngineLoopState,
    index: usize,
    result: Result<Box<LtcDetectionResult>, String>,
) {
    if els.current.decode.group_results.len() > index {
        els.current.decode.group_results[index] = ClipDecodeState::Done(result);
        let done = els
            .current
            .decode
            .group_results
            .iter()
            .filter(|r| r.is_done())
            .count();
        els.current.status.set_decode(format!(
            "Decoding group: {}/{} clips",
            done,
            els.current.decode.group_results.len(),
        ));
        if let ClipDecodeState::Done(Ok(r)) = &els.current.decode.group_results[index] {
            info!(
                "LTC group decode [{}/{}]: {} frames (confidence {:.1}%)",
                done,
                els.current.decode.group_results.len(),
                r.valid_frames,
                r.avg_confidence * 100.0,
            );
        } else if let ClipDecodeState::Done(Err(e)) = &els.current.decode.group_results[index] {
            warn!(
                "LTC group decode [{}/{}]: failed: {}",
                done,
                els.current.decode.group_results.len(),
                e
            );
        }
    }
}

fn on_group_decode_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::LtcGroupDecode) {
        status.apply_outcome(&outcome);
    }
    if !matches!(payload, JobFinal::NoPayload) {
        report_unexpected_payload(
            els,
            JobKind::LtcGroupDecode,
            PayloadStage::Finished,
            &payload,
        );
    }
    // When the user cancelled and a new decode was spawned,
    // this event is already rejected by the latest_job gate above.
    let total = els.current.decode.group_results.len();
    let successes = els
        .current
        .decode
        .group_results
        .iter()
        .filter(|r| r.ok().is_some())
        .count();
    let failures = total - successes;
    let gen = els.current.decode.group_generation;
    let tc_info = if successes > 0 {
        if let Some(ClipDecodeState::Done(Ok(r))) = els.current.decode.group_results.first() {
            format!(
                "{} clips decoded ({} ok, {} fail) — {} fps{}",
                total,
                successes,
                failures,
                r.detected_fps,
                if r.drop_frame { " DF" } else { "" },
            )
        } else {
            format!(
                "{} clips decoded ({} ok, {} fail)",
                total, successes, failures
            )
        }
    } else {
        format!("Group decode complete (all {} clips failed)", failures)
    };
    els.current.status.set_decode(tc_info);
    info!(
        "LTC group decode complete: {}/{} ok, {}/{} failed",
        successes, total, failures, total
    );
    if gen > els.last_auto_applied_group_ltc_gen {
        auto_apply_group_ltc_to_settings(&mut els.current);
        els.last_auto_applied_group_ltc_gen = gen;
        recompute_converter_derived(&mut els.current);
    }
}

fn on_clip_probes_finished(els: &mut EngineLoopState, outcome: JobOutcome, payload: JobFinal) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::ClipProbe) {
        status.apply_outcome(&outcome);
    }
    let (probes, cameras, device_name) = match payload {
        JobFinal::ClipProbes {
            probes,
            cameras,
            device_name,
        } => (probes, cameras, device_name),
        other => {
            report_unexpected_payload(els, JobKind::ClipProbe, PayloadStage::Finished, &other);
            return;
        }
    };
    let probe_generation = els.current.converter.probes_generation;
    if probe_generation > 0 {
        if video_group_selected(&els.current) {
            seed_decode_state_from_probes(&mut els.current, &probes);
        }
        els.current.converter.probes = probes.iter().map(|r| r.as_ref().ok().cloned()).collect();
        els.current.converter.camera_meta = cameras;
        els.current.converter.device_name = device_name;
        info!(
            "Converter clip probe complete: {} files",
            els.current.converter.probes.len()
        );
        if video_group_selected(&els.current) {
            reconcile_channel_map_to_probe(&mut els.current);
        }
        recompute_converter_derived(&mut els.current);
    }
}

/// True when the currently selected converter group is a video clip sequence.
fn video_group_selected(state: &AppStateSnapshot) -> bool {
    state
        .converter
        .selected_group_idx
        .and_then(|i| state.converter.groups.get(i))
        .map(|g| g.recording_type == RecordingType::VideoClipSequence)
        .unwrap_or(false)
}

/// Seed the decode panel from a video group's clip probes: the first
/// successful probe becomes the LTC decode source; when every probe failed,
/// the first error surfaces on the decode status channel instead.
fn seed_decode_state_from_probes(
    state: &mut AppStateSnapshot,
    probes: &[Result<crate::ffprobe::VideoAudioProbe, String>],
) {
    if let Some(Ok(ref probe)) = probes.iter().find(|r| r.is_ok()) {
        state.decode.probe = Some(probe.clone());
        // Seed with the first audio stream's absolute ffprobe stream index
        // — the semantics the decode UI and `ltc_video_source` both use —
        // not the position 0, which is out of range whenever the audio
        // stream is not stream 0 in the container.
        state.decode.selected_stream = probe.streams.first().map(|s| s.stream_index).unwrap_or(0);
        state.decode.selected_channel = 0;
        state.decode.error = None;
    } else {
        let err = probes
            .iter()
            .find_map(|r| {
                if let Err(ref e) = r {
                    Some(e.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "No audio streams detected.".to_string());
        state.decode.error = Some(format!("LTC source probe failed: {}", err));
        state
            .status
            .set_decode(format!("Video probe failed: {}", err));
    }
}

/// Resize the channel map to the first probed clip's audio channel count
/// (video groups only; the map starts from an 8-channel identity default).
fn reconcile_channel_map_to_probe(state: &mut AppStateSnapshot) {
    let probe_channels = state
        .converter
        .probes
        .first()
        .and_then(|p| p.as_ref())
        .map(|p| p.total_audio_channels);
    let map_channels = state.converter.settings.channel_map.num_channels();
    if let Some(ch) = probe_channels {
        if ch > 0 && ch != map_channels {
            state.converter.settings.channel_map = ChannelMap::identity(ch);
        }
    }
}

/// Handle an offload command from within the engine command drain loop.
fn handle_offload_command(
    cmd: crate::command::OffloadCommand,
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
) {
    let state = &mut els.current;
    match cmd {
        crate::command::OffloadCommand::ScanCards => {
            if supervisor.is_running(JobKind::OffloadScan) {
                info!("Offload scan already in progress — ignoring duplicate ScanCards");
                return;
            }
            state.offload.error = None;
            state.offload.plan_error = None;
            let scan_seam = els.scan_cards.clone();
            let spec = job::JobSpec {
                kind: JobKind::OffloadScan,
                name: "offload-scan",
                units: vec![job::UnitSpec {
                    weight: 1.0,
                    label: "scan".into(),
                }],
            };
            spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
                run_offload_scan_job_with(ctx, |cancel, progress| scan_seam(cancel, progress))
            });
        }

        crate::command::OffloadCommand::SetParentFolder(path) => {
            state.offload.parent_folder = Some(path.clone());
            state.offload.error = None;
            state.offload.plan_error = None;
            config::save_offload_parent(&path);
        }

        crate::command::OffloadCommand::SetParentName(name) => {
            if let Some(clean) = crate::offload::sanitize_folder_component(&name) {
                state.offload.parent_name = clean;
            }
        }

        crate::command::OffloadCommand::SetDeviceName(idx, name) => {
            if let Some(clean) = crate::offload::sanitize_folder_component(&name) {
                if let Some(card) = state.offload.cards.get_mut(idx) {
                    card.device_name = clean;
                    card.name_source = DeviceNameSource::Manual;
                }
            }
        }

        crate::command::OffloadCommand::SetDeviceNameByMount(mount, name) => {
            if let Some(clean) = crate::offload::sanitize_folder_component(&name) {
                if let Some(card) = state.offload.cards.iter_mut().find(|c| c.mount == mount) {
                    card.device_name = clean;
                    card.name_source = DeviceNameSource::Manual;
                }
            }
        }

        crate::command::OffloadCommand::SetFileSelected(card_idx, file_idx, selected) => {
            if let Some(card) = state.offload.cards.get_mut(card_idx) {
                if file_idx < card.selected.len() {
                    card.selected[file_idx] = selected;
                    card.selected_count = card.selected.iter().filter(|&&s| s).count();
                    card.selected_bytes = card
                        .files
                        .iter()
                        .zip(card.selected.iter())
                        .filter(|(_, &sel)| sel)
                        .map(|(f, _)| f.size_bytes)
                        .sum();
                    // Manual override: the day-filter explanation no longer
                    // describes the selection.
                    state.offload.selected_day = None;
                }
            }
        }

        crate::command::OffloadCommand::SetAllFilesSelected(card_idx, selected) => {
            if let Some(card) = state.offload.cards.get_mut(card_idx) {
                let sel = vec![selected; card.files.len()];
                crate::offload::apply_selection(card, sel);
                state.offload.selected_day = None;
            }
        }

        crate::command::OffloadCommand::SelectLatestDay(card_idx) => {
            if let Some(card) = state.offload.cards.get_mut(card_idx) {
                let sel = crate::offload::default_selection(&card.files);
                crate::offload::apply_selection(card, sel);
                state.offload.selected_day = crate::offload::latest_recording_date(&card.files)
                    .map(|d| d.format("%Y-%m-%d").to_string());
            }
        }

        crate::command::OffloadCommand::StartOffload => {
            if supervisor.is_running(JobKind::OffloadCopy) {
                info!("Offload already running — ignoring duplicate StartOffload");
                return;
            }
            if state.offload.cards.is_empty() {
                state.offload.error = Some("No media cards detected.".to_string());
                state.offload.plan_error = Some(crate::offload::OffloadPlanError::NoCards);
                return;
            }
            let parent_folder = match state.offload.parent_folder.clone() {
                Some(p) => p,
                None => {
                    state.offload.error = Some("No parent folder selected.".to_string());
                    state.offload.plan_error =
                        Some(crate::offload::OffloadPlanError::NoParentFolder);
                    return;
                }
            };
            let plan = match crate::offload::build_copy_plan(
                &state.offload.cards,
                &parent_folder,
                &state.offload.parent_name,
            ) {
                Ok(plan) => plan,
                Err(e) => {
                    state.offload.error = Some(e.user_message().to_string());
                    state.offload.plan_error = Some(e);
                    return;
                }
            };

            state.offload.error = None;
            state.offload.plan_error = None;
            // Fresh-run reset: `sync_job_statuses` refuses to overwrite a
            // terminal phase with polled Running snapshots, so a stale
            // Succeeded/Cancelled/Failed status from a previous run would
            // otherwise stick for the entire new run (the GUIs render
            // `jobs[OffloadCopy]` verbatim). Same rationale as the
            // Conversion reset in `apply_recording_selection`.
            state
                .jobs
                .insert(JobKind::OffloadCopy, JobStatus::running("Copying media…"));
            state.offload.completed_devices.clear();
            state.offload.run_summary = None;
            info!(
                "Offload started: {} device(s), {} file(s), {} MB → {:?}",
                plan.device_names.len(),
                plan.total_files(),
                plan.total_bytes / (1024 * 1024),
                plan.dest_parent,
            );
            state.offload.device_totals = plan.device_totals;

            let dest_parent_job = plan.dest_parent.clone();
            let names_job = plan.device_names.clone();
            let units = crate::offload::offload_copy_unit_specs(&plan.device_plans, &names_job);
            let plans_job = plan.device_plans;
            let copy_seam = els.offload_copy.clone();

            let spec = job::JobSpec {
                kind: JobKind::OffloadCopy,
                name: "offload-copy",
                units,
            };
            spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
                copy_seam(ctx, plans_job, names_job, dest_parent_job)
            });
        }

        crate::command::OffloadCommand::CancelOffload => {
            supervisor.cancel(JobKind::OffloadCopy);
            supervisor.cancel(JobKind::OffloadScan);
            state.offload.error = Some("Canceled by user".to_string());
        }
    }
}

// ── Recording-session command handlers ─────────────────────────────────

fn handle_session_command(
    cmd: crate::command::SessionCommand,
    core: &AudioCore,
    els: &mut EngineLoopState,
) {
    use crate::command::SessionCommand;
    match cmd {
        SessionCommand::Create { name } => cmd_session_create(name, els),
        SessionCommand::Load { id } => cmd_session_load(id, core, els),
        SessionCommand::Close => cmd_session_close(core, els),
        SessionCommand::SetContinueGapSeconds(gap) => cmd_session_set_gap(gap, els),
    }
}

/// Persist a session record to disk; failures are logged, never fatal
/// (the session keeps working in memory, the snapshot stays authoritative).
fn save_session_logged(rec: &config::SessionRecord) {
    if let Err(e) = config::save_session(rec) {
        warn!("Failed to persist session '{}': {}", rec.id, e);
    }
}

fn upsert_session(sessions: &mut Vec<config::SessionRecord>, rec: config::SessionRecord) {
    match sessions.iter_mut().find(|r| r.id == rec.id) {
        Some(slot) => *slot = rec,
        None => sessions.push(rec),
    }
}

/// Mirror engine-owned session state into the published snapshot:
/// the active-session view and the "Continue" picker list.
fn sync_session_state(els: &mut EngineLoopState) {
    els.current.session = els
        .active_session
        .as_ref()
        .map(|rec| crate::state::ActiveSessionView {
            id: rec.id.clone(),
            name: rec.name.clone(),
            continue_timecode: rec.continue_timecode(),
            last_active_date: rec.last_active_date.clone(),
            continue_gap_seconds: rec.continue_gap_seconds,
        });
    els.current.available_sessions = els
        .sessions
        .iter()
        .map(|rec| crate::state::SessionListItem {
            id: rec.id.clone(),
            name: rec.name.clone(),
            last_active_date: rec.last_active_date.clone(),
            last_emitted_timecode: rec.last_emitted_timecode,
            continue_timecode: rec.continue_timecode(),
            drop_frame: rec.drop_frame,
        })
        .collect();
}

/// Stamp the last-emitted TC into the active session and persist it.
/// Only meaningful while playing (the resume position is not "emitted").
fn persist_session_progress_if_playing(els: &mut EngineLoopState) {
    if !els.current.is_playing {
        return;
    }
    let Some(rec) = &mut els.active_session else {
        return;
    };
    rec.last_emitted_timecode = els.current.current_timecode;
    let snapshot = rec.clone();
    save_session_logged(&snapshot);
    upsert_session(&mut els.sessions, snapshot);
    sync_session_state(els);
}

/// Periodic playing-state persist — tick-counter driven, deterministic in
/// tests via `session_persist_every_ticks`.
fn maybe_persist_session_progress(els: &mut EngineLoopState) {
    if !els.current.is_playing || els.active_session.is_none() {
        els.session_progress_ticks = 0;
        return;
    }
    els.session_progress_ticks += 1;
    if els.session_progress_ticks >= els.session_persist_every_ticks {
        els.session_progress_ticks = 0;
        persist_session_progress_if_playing(els);
    }
}

fn cmd_session_create(name: String, els: &mut EngineLoopState) {
    let name = name.trim().to_string();
    if name.is_empty() {
        warn!("Session create ignored — empty name");
        return;
    }
    // Switching sessions: stamp the outgoing one's progress first.
    persist_session_progress_if_playing(els);
    let date = crate::timecode::local_today_string();
    let existing: Vec<String> = els.sessions.iter().map(|r| r.id.clone()).collect();
    let id = config::make_session_id(&name, &date, &existing);
    let mut rec = config::SessionRecord::new(
        id.clone(),
        name,
        date,
        els.current.fps(),
        els.current.drop_frame(),
        els.current.start_timecode,
    );
    rec.last_emitted_timecode = els.current.start_timecode;
    save_session_logged(&rec);
    upsert_session(&mut els.sessions, rec.clone());
    els.active_session = Some(rec);
    // Session-linked offload default: the destination folder for this shoot.
    els.current.offload.parent_name = id.clone();
    sync_session_state(els);
    info!("Session created: {}", id);
}

fn cmd_session_load(id: String, core: &AudioCore, els: &mut EngineLoopState) {
    // Refresh from disk once if the id is unknown to the startup list.
    if !els.sessions.iter().any(|r| r.id == id) {
        els.sessions = config::load_sessions();
    }
    let Some(mut rec) = els.sessions.iter().find(|r| r.id == id).cloned() else {
        warn!("Session load ignored — unknown id '{}'", id);
        return;
    };
    // Loading overwrites the transport state (settled Q-rule): stamp the
    // outgoing session's progress first (while still active + playing),
    // then stop playback and apply fps/DF and the continuation TC.
    let was_playing = els.current.is_playing;
    if was_playing {
        persist_session_progress_if_playing(els);
    }
    let _ = core.stop_ltc();
    els.current.is_playing = false;
    if let Some(idx) = crate::timecode::FPS_OPTIONS
        .iter()
        .position(|o| o.drop_frame == rec.drop_frame && (o.fps - rec.fps).abs() < 0.01)
    {
        els.current.fps_index = idx;
    }
    let resume = rec.continue_timecode();
    els.current.start_timecode = resume;
    els.current.current_timecode = resume;
    rec.last_active_date = crate::timecode::local_today_string();
    save_session_logged(&rec);
    upsert_session(&mut els.sessions, rec.clone());
    els.active_session = Some(rec);
    els.current.offload.parent_name = id.clone();
    sync_session_state(els);
    info!(
        "Session loaded: {} — resume at {}",
        id,
        crate::timecode::timecode_to_string(resume, els.current.drop_frame())
    );
}

fn cmd_session_close(core: &AudioCore, els: &mut EngineLoopState) {
    let Some(rec) = els.active_session.take() else {
        return;
    };
    if els.current.is_playing {
        let mut closing = rec.clone();
        closing.last_emitted_timecode = els.current.current_timecode;
        save_session_logged(&closing);
        upsert_session(&mut els.sessions, closing);
        let _ = core.stop_ltc();
        els.current.is_playing = false;
    }
    els.current.offload.parent_name = crate::offload::default_parent_name();
    sync_session_state(els);
    info!("Session closed: {}", rec.id);
}

fn cmd_session_set_gap(gap: u64, els: &mut EngineLoopState) {
    let gap = gap.min(config::MAX_CONTINUE_GAP_SECONDS);
    let Some(rec) = &mut els.active_session else {
        warn!("SetContinueGapSeconds ignored — no active session");
        return;
    };
    rec.continue_gap_seconds = gap;
    let snapshot = rec.clone();
    save_session_logged(&snapshot);
    upsert_session(&mut els.sessions, snapshot);
    sync_session_state(els);
}

// ── Session default conversion command handlers ─────────────────────────

/// Apply a defaults setter and persist the profile (failures are logged,
/// never fatal — the snapshot stays authoritative).
fn set_session_defaults(
    els: &mut EngineLoopState,
    f: impl FnOnce(&mut crate::session_conversion::SessionConversionDefaults),
) {
    let state = &mut els.current.session_conversion;
    let mut defaults = state.defaults.clone();
    f(&mut defaults);
    if defaults != state.defaults {
        if let Err(e) = crate::session_conversion::save_session_defaults(&defaults) {
            warn!("Failed to persist session defaults: {}", e);
        }
        state.defaults = defaults;
    }
}

fn handle_session_conversion_command(
    cmd: crate::command::SessionConversionCommand,
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
) {
    use crate::command::SessionConversionCommand as C;
    let state = &mut els.current;
    match cmd {
        C::SetAudioLtcChannelOverride(ch) => {
            set_session_defaults(els, |d| d.channels.audio_ltc_channel_override = ch)
        }
        C::SetVideoLtcStream(v) => set_session_defaults(els, |d| d.channels.video_ltc_stream = v),
        C::SetVideoLtcChannel(v) => set_session_defaults(els, |d| d.channels.video_ltc_channel = v),
        C::SetAudioLtcFileIdx(v) => set_session_defaults(els, |d| d.audio.ltc_file_idx = v),
        C::SetVideoContainerOverride(v) => {
            set_session_defaults(els, |d| d.video.container_override = v)
        }
        C::SetVideoCodecOverride(v) => {
            set_session_defaults(els, |d| d.video.video_codec_override = v)
        }
        C::SetAudioEncoderOverride(v) => {
            set_session_defaults(els, |d| d.video.audio_encoder_override = v)
        }
        C::SetSplitTracks(v) => set_session_defaults(els, |d| d.video.split_tracks = v),
        C::SetDropLtcTrack(v) => set_session_defaults(els, |d| d.video.drop_ltc_track = v),
        C::SetStartFromLtc(v) => set_session_defaults(els, |d| d.video.set_start_from_ltc = v),
        C::SetEmbedCameraMetadata(v) => {
            set_session_defaults(els, |d| d.video.embed_camera_metadata = v)
        }
        C::ClearPreflight => {
            state.session_conversion.preflight = None;
            state.session_conversion.error = None;
        }
        C::RunPreflight => cmd_session_preflight(els, supervisor),
        C::StartRun => cmd_session_run(els, supervisor),
        C::Cancel => {
            supervisor.cancel(JobKind::SessionPreflight);
            supervisor.cancel(JobKind::SessionConversion);
            state.status.set_converter("Session conversion canceled");
        }
    }
}

fn cmd_session_preflight(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    let state = &mut els.current;
    if supervisor.is_running(JobKind::SessionPreflight)
        || supervisor.is_running(JobKind::SessionConversion)
    {
        info!("Session preflight/conversion already running — ignoring duplicate");
        return;
    }
    let Some(session) = els.active_session.clone() else {
        let msg = "Session conversion: no active session — create or load one first";
        state.session_conversion.error = Some(msg.to_string());
        state.status.set_converter(msg);
        warn!("{}", msg);
        return;
    };
    if session.offload_destinations.is_empty() {
        let msg = "Session conversion: the session has no offload destinations yet";
        state.session_conversion.error = Some(msg.to_string());
        state.status.set_converter(msg);
        warn!("{}", msg);
        return;
    }
    let destinations: Vec<PathBuf> = session
        .offload_destinations
        .iter()
        .map(PathBuf::from)
        .collect();
    let groups = crate::session_conversion::collect_preflight_groups(
        &destinations,
        state.session_conversion.defaults.audio.ltc_file_idx,
    );
    if groups.is_empty() {
        let msg = "Session conversion: no recordings found in the session destinations";
        state.session_conversion.error = Some(msg.to_string());
        state.status.set_converter(msg);
        warn!("{}", msg);
        return;
    }
    let units = crate::session_conversion::session_unit_specs(&groups);
    let defaults = state.session_conversion.defaults.clone();
    let fps = state.fps();
    let drop_frame = state.drop_frame();
    state.session_conversion.error = None;
    state.session_conversion.preflight = None;
    state.session_conversion.run = None;
    state.jobs.insert(
        JobKind::SessionPreflight,
        JobStatus::running("Preflight: decoding session LTC…"),
    );
    state.status.set_converter("Session preflight started…");

    let spec = job::JobSpec {
        kind: JobKind::SessionPreflight,
        name: "session-preflight",
        units,
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        let mut decode = |req: &crate::session_conversion::PreflightDecodeRequest<'_>| {
            crate::session_conversion::preflight_decode_real(req)
        };
        let device_of =
            |files: &[PathBuf]| crate::device_name::resolve_device_name(files, "", None).0;
        crate::session_conversion::run_session_preflight_with(
            ctx,
            &groups,
            &defaults,
            fps,
            drop_frame,
            &mut decode,
            &device_of,
        )
    });
}

fn on_session_preflight_finished(
    els: &mut EngineLoopState,
    outcome: JobOutcome,
    payload: JobFinal,
) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::SessionPreflight) {
        status.apply_outcome(&outcome);
    }
    let JobFinal::SessionPreflight { report } = payload else {
        if !matches!(payload, JobFinal::NoPayload) {
            report_unexpected_payload(
                els,
                JobKind::SessionPreflight,
                PayloadStage::Finished,
                &payload,
            );
        }
        return;
    };
    let state = &mut els.current;
    if report.has_failures() {
        let msg = format!(
            "Preflight FAILED for {} recording(s): LTC not found after trying all \
             candidate channels. Fix channel defaults or convert those recordings \
             manually — the run is blocked.",
            report.failures.len()
        );
        state.session_conversion.preflight = Some((*report).clone());
        state.status.set_converter(msg.clone());
        warn!("{}", msg);
    } else {
        let msg = format!(
            "Preflight complete: {} recording(s), LTC resolved on all files",
            report.groups.len()
        );
        state.session_conversion.preflight = Some((*report).clone());
        state.status.set_converter(msg.clone());
        info!("{}", msg);
    }
}

fn cmd_session_run(els: &mut EngineLoopState, supervisor: &mut JobSupervisor) {
    let state = &mut els.current;
    if supervisor.is_running(JobKind::SessionPreflight)
        || supervisor.is_running(JobKind::SessionConversion)
    {
        info!("Session conversion already running — ignoring duplicate StartRun");
        return;
    }
    let Some(report) = state.session_conversion.preflight.clone() else {
        let msg = "Session conversion: run the preflight first";
        state.session_conversion.error = Some(msg.to_string());
        state.status.set_converter(msg);
        return;
    };
    if report.has_failures() {
        let msg = "Session conversion blocked: unresolved preflight failures (missing LTC)";
        state.session_conversion.error = Some(msg.to_string());
        state.status.set_converter(msg);
        warn!("{}", msg);
        return;
    }
    let resolved = select_best_combination_caps(&state.ffmpeg_caps);
    let jobs: Vec<crate::session_conversion::SessionGroupJob> = report
        .groups
        .iter()
        .map(|group| crate::session_conversion::SessionGroupJob {
            settings: crate::session_conversion::assemble_session_group_settings(
                group,
                &state.session_conversion.defaults,
                resolved.clone(),
            ),
            group: group.clone(),
        })
        .collect();
    let caps = state.ffmpeg_caps.clone();
    let units = crate::session_conversion::session_unit_specs(
        &report
            .groups
            .iter()
            .map(|g| crate::session_conversion::PreflightGroup {
                dest: g.dest.clone(),
                prefix: g.prefix.clone(),
                kind: g.kind.clone(),
                files: g.files.iter().map(|f| f.path.clone()).collect(),
                ltc_file_idx: 0,
            })
            .collect::<Vec<_>>(),
    );
    state.session_conversion.error = None;
    state.session_conversion.run = None;
    state.jobs.insert(
        JobKind::SessionConversion,
        JobStatus::running("Converting session recordings…"),
    );
    state.status.set_converter("Session conversion started…");

    let spec = job::JobSpec {
        kind: JobKind::SessionConversion,
        name: "session-conversion",
        units,
    };
    spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
        let mut run = crate::session_conversion::session_group_runner_real(ctx);
        crate::session_conversion::run_session_conversion_with(ctx, jobs, caps, &mut run)
    });
}

/// `select_best_combination` over possibly-absent caps (callers without a
/// probe get the interactive pipeline's static defaults).
fn select_best_combination_caps(caps: &Option<FfmpegCapabilities>) -> (String, String, String) {
    match caps {
        Some(c) => select_best_combination(c),
        None => (
            "mov".to_string(),
            "h265".to_string(),
            "pcm_s24le".to_string(),
        ),
    }
}

fn on_session_conversion_finished(
    els: &mut EngineLoopState,
    outcome: JobOutcome,
    payload: JobFinal,
) {
    if let Some(status) = els.current.jobs.get_mut(&JobKind::SessionConversion) {
        status.apply_outcome(&outcome);
    }
    let JobFinal::SessionConversion { summary } = payload else {
        if !matches!(payload, JobFinal::NoPayload) {
            report_unexpected_payload(
                els,
                JobKind::SessionConversion,
                PayloadStage::Finished,
                &payload,
            );
        }
        return;
    };
    let state = &mut els.current;
    let ok = summary.completed_count();
    let total = summary.outcomes.len();
    let msg = if summary.partial {
        format!(
            "Session conversion PARTIAL: {}/{} recording(s) converted — see the \
             report for the failed groups",
            ok, total
        )
    } else {
        format!(
            "Session conversion complete: {}/{} recording(s) converted",
            ok, total
        )
    };
    state.session_conversion.run = Some((*summary).clone());
    state.status.set_converter(msg.clone());
    if summary.partial {
        warn!("{}", msg);
    } else {
        info!("{}", msg);
    }
}

// ── Converter helper functions ─────────────────────────────────────────

/// Recompute derived converter UI data (readiness, collision warning,
/// output preview, encoder chain description) from current state.
/// Called by the engine after any settings/groups/caps change.
fn recompute_converter_derived(state: &mut AppStateSnapshot) {
    let has_group = state.converter.selected_group_idx.is_some();
    let prefix_empty = state.converter.settings.filename_prefix.is_empty();
    let output_empty = state
        .converter
        .settings
        .output_folder
        .as_os_str()
        .is_empty();
    let caps = state.ffmpeg_caps.clone();

    // Readiness — no mutable borrow of converter yet
    let sel_idx = selected_group_file_indices(state);
    let selection_empty = sel_idx.is_empty();
    let (ltc_source_invalid, ltc_source_warning) = evaluate_ltc_source_guard(state, &sel_idx);
    let blockers = evaluate_readiness(ReadinessInput {
        has_group,
        prefix_empty,
        output_folder_empty: output_empty,
        selection_empty,
        ltc_source_invalid,
        caps: caps.as_ref(),
    })
    .blockers;

    // Compute warnings via a temporary settings assembly. The output preview
    // is only needed here (as input to the duplicate-name warning); the GUIs
    // compute their own previews from their local edit buffers.
    let settings = assemble_converter_settings(state);
    let (collision_warning, duplicate_warning) = if let Some(ref s) = settings {
        let probe = state.converter.probes.first().and_then(|p| p.as_ref());
        let collision = output_collision_warning(s);
        let preview = preview_output_files(s, probe);
        let dupe_paths: Vec<std::path::PathBuf> = preview.iter().map(|p| p.path.clone()).collect();
        let dupe_names = duplicate_output_names(&dupe_paths);
        let dupe_warning = duplicate_output_warning(&dupe_names);
        (collision, dupe_warning)
    } else {
        (None, None)
    };

    // Now borrow converter mutably to publish all derived fields at once
    let c = &mut state.converter;
    c.readiness = blockers;
    c.collision_warning = collision_warning;
    c.duplicate_output_warning = duplicate_warning;
    c.ltc_source_warning = ltc_source_warning;
}

/// Run the per-selection LTC source guard for the selected group and map
/// its result to the published pair: a blocking issue (blocker input for
/// `evaluate_readiness`) and the non-blocking warning
/// (`DecodeSourceDeselected`). `sel_idx` are the selected group-file
/// indices (as computed by `selected_group_file_indices`).
fn evaluate_ltc_source_guard(
    state: &AppStateSnapshot,
    sel_idx: &[usize],
) -> (bool, Option<LtcSourceIssue>) {
    let Some(settings) = assemble_converter_settings(state) else {
        return (false, None);
    };
    let selected_probes: Vec<Option<VideoAudioProbe>> = sel_idx
        .iter()
        .map(|&i| state.converter.probes.get(i).cloned().flatten())
        .collect();
    // The decode-source clip is the first successfully probed clip of the
    // full group (`seed_decode_state_from_probes` picks the same one).
    let decode_source_idx = state.converter.probes.iter().position(|p| p.is_some());
    let deselected_source = decode_source_idx
        .filter(|i| !sel_idx.contains(i))
        .and_then(|i| state.converter.probes[i].as_ref());
    match ltc_source_guard(LtcSourceGuardInput {
        settings: &settings,
        selected_probes: &selected_probes,
        deselected_decode_source_probe: deselected_source,
    }) {
        Some(LtcSourceIssue::DecodeSourceDeselected) => {
            (false, Some(LtcSourceIssue::DecodeSourceDeselected))
        }
        Some(_) => (true, None),
        None => (false, None),
    }
}

/// Ordered indices into the selected group's files that take part in the
/// conversion — the per-file selection subset. Absent selection entry =
/// all files. `plan_output_paths` (the single enumeration home) sees the
/// subset through the assembled settings' `input_files`.
fn selected_group_file_indices(state: &AppStateSnapshot) -> Vec<usize> {
    let Some(idx) = state.converter.selected_group_idx else {
        return Vec::new();
    };
    let Some(group) = state.converter.groups.get(idx) else {
        return Vec::new();
    };
    match state.converter.group_file_selection.get(&idx) {
        None => (0..group.files.len()).collect(),
        Some(sel) => group
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| sel.contains(*f))
            .map(|(i, _)| i)
            .collect(),
    }
}

/// Assemble a `ConverterSettings` from the engine's current state snapshot.
/// Returns `None` when no recording group is selected.
fn assemble_converter_settings(state: &AppStateSnapshot) -> Option<ConverterSettings> {
    let idx = state.converter.selected_group_idx?;
    let group = state.converter.groups.get(idx)?;

    let s = &state.converter.settings;
    // Per-file selection subset (default = all files).
    let sel_idx = selected_group_file_indices(state);
    let input_files: Vec<PathBuf> = sel_idx.iter().map(|&i| group.files[i].clone()).collect();

    let pipeline = if s.metadata_only {
        crate::converter::ConversionPipeline::MetadataOnly
    } else if group.recording_type == RecordingType::MultiTrackAudio {
        crate::converter::ConversionPipeline::AudioOnly {
            generate_synthetic_video: s.generate_synthetic_video,
        }
    } else {
        crate::converter::ConversionPipeline::VideoPassthrough
    };

    // Derive timecode metadata from LTC decode results
    let mut timecode_meta_per_file = if s.set_start_from_ltc {
        if let Some(ref result) = state.decode.result {
            // Single-file decode
            let meta = crate::converter::start_timecode_from_ltc(result);
            (0..group.files.len()).map(|_| meta.clone()).collect()
        } else if !state.decode.group_results.is_empty() {
            // Group decode — one per clip
            state
                .decode
                .group_results
                .iter()
                .map(|r| r.ok().and_then(crate::converter::start_timecode_from_ltc))
                .collect()
        } else {
            vec![None; group.files.len()]
        }
    } else {
        vec![None; group.files.len()]
    };

    // Native camera TC fallback + cross-check.
    // When LTC decode found nothing for a file, use the camera's own embedded
    // start timecode (XAVC LtcChangeTableLtcChangeValue or AVCHD
    // H264:TimeCode) for the timecode-embedding step.
    // When both LTC and native TC exist, log a warning if they differ.
    if s.set_start_from_ltc {
        let native_fps = state.fps();
        let native_df = state.drop_frame();
        for (i, meta) in timecode_meta_per_file.iter_mut().enumerate() {
            let camera_native = state
                .converter
                .camera_meta
                .get(i)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.native_timecode.as_ref())
                .and_then(|s| crate::converter::timecode::parse_native_timecode(s));
            match (meta.as_ref(), camera_native) {
                (Some(ltc_meta), Some(native_tc)) => {
                    if ltc_meta.start != native_tc {
                        let ltc_str = crate::converter::format_ffmpeg_timecode(
                            &ltc_meta.start,
                            ltc_meta.drop_frame,
                        );
                        log::warn!(
                            "Native camera TC differs from LTC decode for file {}: \
                             native={:02}:{:02}:{:02}:{:02}, LTC={}",
                            i,
                            native_tc.hours,
                            native_tc.minutes,
                            native_tc.seconds,
                            native_tc.frames,
                            ltc_str,
                        );
                    }
                }
                (None, Some(native_tc)) => {
                    let tc_str = format!(
                        "{:02}:{:02}:{:02}:{:02}",
                        native_tc.hours, native_tc.minutes, native_tc.seconds, native_tc.frames
                    );
                    log::info!(
                        "Using native camera timecode {} for file {} (LTC decode: none)",
                        tc_str,
                        i
                    );
                    *meta = Some(crate::converter::TimecodeMetadata {
                        start: native_tc,
                        fps: native_fps,
                        drop_frame: native_df,
                    });
                }
                _ => {}
            }
        }
    }

    let ltc_video_source = if group.recording_type == RecordingType::VideoClipSequence {
        Some((state.decode.selected_stream, state.decode.selected_channel))
    } else {
        None
    };

    // Subset the per-file vecs to the selection (keeps every per-input index
    // aligned with the subset `input_files`).
    let timecode_meta_per_file: Vec<Option<crate::converter::TimecodeMetadata>> = sel_idx
        .iter()
        .map(|&i| timecode_meta_per_file[i].clone())
        .collect();
    let camera_meta_per_file: Vec<Option<crate::camera_meta::CameraInfo>> = sel_idx
        .iter()
        .map(|&i| state.converter.camera_meta.get(i).cloned().flatten())
        .collect();

    // Defensive repair: for MultiTrackAudio groups the channel map dimension
    // must equal the number of input files (each file = one track). If the
    // stored map has a different size (e.g. from stale probe-based resize or
    // identity(0) after selection), rebuild the correct identity permutation.
    let channel_map = if matches!(pipeline, ConversionPipeline::AudioOnly { .. }) {
        let correct_n = input_files.len();
        if s.channel_map.num_channels() != correct_n {
            log::info!(
                "Repaired stale channel map: identity({}) → identity({}) \
                 for MultiTrackAudio group '{}' ({} files)",
                s.channel_map.num_channels(),
                correct_n,
                group.prefix,
                correct_n,
            );
            ChannelMap::identity(correct_n)
        } else {
            s.channel_map.clone()
        }
    } else {
        s.channel_map.clone()
    };

    Some(ConverterSettings {
        pipeline,
        input_files,
        recording_type: group.recording_type.clone(),
        // The LTC track index is a group-file index; remap it into the
        // selection subset (falls back to track 0 when the LTC carrier was
        // deselected).
        ltc_track_channel_index: sel_idx
            .iter()
            .position(|&i| i == s.ltc_file_idx)
            .unwrap_or(0),
        channel_map,
        split_tracks: s.split_tracks,
        drop_ltc_track: s.drop_ltc_track,
        ltc_video_source,
        container: s.container.clone(),
        copy_video: s.copy_video,
        video_encoder: s.video_encoder.clone(),
        audio_encoder: s.audio_encoder.clone(),
        resolved_video_encoder: String::new(),
        resolved_hw_device: None,
        output_folder: s.output_folder.clone(),
        filename_prefix: s.filename_prefix.clone(),
        audio_suffix_template: s.audio_suffix_template.clone(),
        video_suffix_template: s.video_suffix_template.clone(),
        set_start_from_ltc: s.set_start_from_ltc,
        embed_camera_metadata: s.embed_camera_metadata,
        trim_offsets_secs: vec![0.0; sel_idx.len()],
        timecode_meta_per_file,
        camera_meta_per_file,
        device_name: state.converter.device_name.clone(),
        concat_audio: s.concat_audio,
    })
}

/// Apply `SetOutputFolder` to state: only marks the folder as user-set
/// when the value actually changes, so echo-back paths can't freeze the
/// output folder on subsequent recording switches.
fn apply_set_output_folder(state: &mut AppStateSnapshot, folder: PathBuf) {
    let changed = state.converter.settings.output_folder != folder;
    state.converter.settings.output_folder = folder;
    if changed {
        state.converter.settings.output_folder_user_set = true;
    }
    recompute_converter_derived(state);
}

/// Apply `SelectRecording(idx)` to state: reset per-recording state, clear
/// LTC decode state, cancel in-flight decodes, and spawn converter clip probe
/// via the unified job supervisor.
///
/// Extracted so it can be called both from the command handler (directly when
/// groups are ready) and from the folder-scan result drain (when a deferred
/// `SelectRecording` was queued during a pending folder scan).
fn apply_recording_selection(
    els: &mut EngineLoopState,
    supervisor: &mut JobSupervisor,
    idx: usize,
) {
    let state = &mut els.current;
    let group_count = state.converter.groups.len();
    // Reset per-recording state
    state.converter.selected_group_idx = Some(idx);
    state.converter.probes.clear();
    state.converter.camera_meta.clear();
    state.converter.device_name = None;
    state.converter.probes_generation += 1;
    // Per-file selection resets to all-selected (absent entry = default).
    state.converter.group_file_selection.clear();
    // Reset unconditionally: `or_insert_with` preserved a stale terminal
    // status (e.g. Succeeded), keeping the "Conversion completed" banner and
    // its ffmpeg log visible for the newly selected recording. A job still
    // running is re-published by the next supervisor poll.
    state.jobs.insert(JobKind::Conversion, JobStatus::idle());
    state.jobs.insert(JobKind::ClipProbe, JobStatus::idle());
    // Reset per-recording settings flags
    let channel_count = state
        .converter
        .groups
        .get(idx)
        .map(|g| {
            if g.recording_type == RecordingType::MultiTrackAudio {
                log::info!(
                    "Setting channel map to identity({}) for MultiTrackAudio group '{}'",
                    g.files.len(),
                    g.prefix,
                );
                g.files.len()
            } else {
                0
            }
        })
        .unwrap_or(0);
    let s = &mut state.converter.settings;
    s.set_start_from_ltc = false;
    s.split_tracks = false;
    s.drop_ltc_track = false;
    s.concat_audio = false;
    s.ltc_file_idx = 0;
    s.channel_map = ChannelMap::identity(channel_count);
    // Default output folder = the selected recording's parent dir
    // (scan root or one of its subdirectories).  Re-defaults on every
    // recording selection unless the user has manually set it.
    if !s.output_folder_user_set {
        let record_dir = state
            .converter
            .groups
            .get(idx)
            .and_then(|g| g.files.first())
            .and_then(|f| f.parent())
            .map(|p| p.to_path_buf())
            .or_else(|| state.converter.groups_folder.clone());
        if let Some(dir) = record_dir {
            s.output_folder = dir;
        }
    }
    // Clear stale LTC decode state
    state.decode.probe = None;
    state.decode.selected_stream = 0;
    state.decode.selected_channel = 0;
    state.decode.result = None;
    state.decode.error = None;
    state.decode.group_results.clear();
    state.decode.group_paths.clear();
    // Cancel any running decode jobs via supervisor
    supervisor.cancel(JobKind::LtcDecode);
    supervisor.cancel(JobKind::LtcGroupDecode);
    // Bump decode generations so in-flight results from the old
    // recording are discarded by the generation check.
    state.decode.generation = state.decode.generation.wrapping_add(1);
    state.decode.group_generation = state.decode.group_generation.wrapping_add(1);
    // Reset auto-apply latches so next decode re-applies defaults
    els.last_auto_applied_ltc_gen = 0;
    els.last_auto_applied_group_ltc_gen = 0;
    state.status.set_converter("Recording selected — probing…");

    // Spawn background probing of all files in the group via unified job infrastructure
    if let Some(group) = state.converter.groups.get(idx) {
        if supervisor.is_running(JobKind::ClipProbe) {
            info!("Clip probe already in progress — cancelling old probe for new recording");
            supervisor.cancel(JobKind::ClipProbe);
        }
        info!(
            "Recording selected: idx={} of {} engine group(s), type={:?}, {} file(s) — spawning clip probe",
            idx, group_count, group.recording_type, group.files.len(),
        );
        let files = group.files.clone();
        let spec = job::JobSpec {
            kind: JobKind::ClipProbe,
            name: "clip-probe",
            units: Vec::new(),
        };
        spawn_job::<JobFinal, _>(supervisor, spec, move |ctx| {
            ctx.progress.set_indeterminate(true);
            let (probes, cameras, device_name) = crate::clip_probe::probe_clip_set(&files);
            Ok(JobFinal::ClipProbes {
                probes,
                cameras,
                device_name: Some(device_name),
            })
        });
    } else {
        warn!(
            "Recording selected: idx={} but engine has {} group(s) — probe skipped (was the folder sent to the engine?)",
            idx, group_count,
        );
    }
    recompute_converter_derived(state);
}

fn auto_apply_ltc_to_settings(state: &mut AppStateSnapshot, decoded_path: &str) {
    state.converter.settings.split_tracks = true;
    state.converter.settings.drop_ltc_track = true;
    state.converter.settings.set_start_from_ltc = true;

    // Derive ltc_file_idx from the decoded file's position in the selected
    // audio group (mirrors how video groups transfer decoded stream/channel
    // into ltc_video_source at assemble time).
    if let Some(idx) = state
        .converter
        .selected_group_idx
        .and_then(|gi| state.converter.groups.get(gi))
        .filter(|g| g.recording_type == RecordingType::MultiTrackAudio)
        .and_then(|g| {
            g.files
                .iter()
                .position(|f| f.to_string_lossy() == decoded_path)
        })
    {
        state.converter.settings.ltc_file_idx = idx;
        info!(
            "Auto-synced LTC track index to {} from decoded file (path contained in selected audio group)",
            idx,
        );
    }
}

fn auto_apply_group_ltc_to_settings(state: &mut AppStateSnapshot) {
    state.converter.settings.split_tracks = true;
    state.converter.settings.drop_ltc_track = true;
    state.converter.settings.set_start_from_ltc = true;
}

/// Single-receiver event channel placeholder for unit tests that call
/// `process_command` without audio-event forwarding.
#[cfg(test)]
fn event_tx_unused() -> std::sync::mpsc::Sender<AudioEvent> {
    let (tx, _rx) = std::sync::mpsc::channel();
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::HwDeviceCapabilities;
    use crate::ffprobe::AudioStreamInfo;
    use crate::file_pattern::MatchedGroup;
    use audio_core::ChannelSel;
    use std::path::PathBuf;
    use std::sync::Once;
    use std::sync::OnceLock;

    /// Isolates the config dir for the whole unit-test module. Several
    /// commands (`SetTextScale`, `SetInputFolder`, `SetOffloadParent`) persist
    /// through `config::save_*` on processing — without this override every
    /// `cargo test` run wrote into the real user config (a `SetTextScale(1)`
    /// clamp test persisted `text_scale_percent: 50`). Same pattern as
    /// `init_test_config` in `tests/integration.rs`.
    static CONFIG_GUARD: Once = Once::new();
    static TEST_CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();

    fn init_test_config() {
        CONFIG_GUARD.call_once(|| {
            let dir = tempfile::TempDir::new().expect("tempdir for test config");
            std::env::set_var("XDG_CONFIG_HOME", dir.path());
            // Windows ignores XDG_CONFIG_HOME (dirs uses SHGVirtualStore),
            // so tests isolate via this override instead.
            std::env::set_var("LTC_CONFIG_HOME", dir.path());
            TEST_CONFIG_DIR.set(dir.path().to_path_buf()).ok();
            Box::leak(Box::new(dir));
        });
    }

    /// The config layer must resolve inside the test tempdir once the guard
    /// ran — catches any future test-path regression that writes the real
    /// user config.
    /// `EngineLoopState` for tests — plants the config-isolation guard
    /// before any state is built, so command processing in tests can never
    /// reach the real user config.
    fn test_els(state: AppStateSnapshot) -> EngineLoopState {
        init_test_config();
        EngineLoopState::new(state)
    }

    #[test]
    fn test_commands_resolve_config_inside_the_test_config_home() {
        init_test_config();
        let base = crate::config::config_base_dir().expect("isolated config dir must resolve");
        let isolated = TEST_CONFIG_DIR
            .get()
            .expect("guard must have planted the tempdir");
        assert!(
            base.starts_with(isolated),
            "config writes must stay inside the test config home, got {base:?}"
        );
    }

    // ── re-decode after cancel (one-tick reaping window) ─────────────────

    /// Regression test for a flake surfaced by
    /// `test_cancel_decode_then_redecode_succeeds` under load: the cancel's
    /// terminal phase is published by the Finished event, but the supervisor
    /// only reaps the finished thread in the *next* tick's poll. During that
    /// window `is_running` is still true and a re-decode command was
    /// silently ignored. A terminal published phase must allow the respawn.
    #[test]
    fn parse_ltc_wav_file_respawns_after_terminal_phase_despite_unreaped_job() {
        use crate::job::{JobPhase, JobSpec, JobStatus};

        let dir = tempfile::TempDir::new().unwrap();
        let wav = dir.path().join("tiny.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..48000 {
            writer.write_sample(0i16).unwrap();
        }
        writer.finalize().unwrap();

        let mut sup = crate::job::JobSupervisor::new();
        let cancel = crate::job::CancelToken::new();
        let parked_cancel = cancel.clone();
        // Register a still-running LtcDecode job so `is_running` stays true
        // for the whole test (the unreaped-thread window).
        spawn_job::<JobFinal, _>(
            &mut sup,
            JobSpec {
                kind: crate::job::JobKind::LtcDecode,
                name: "parked decode",
                units: vec![],
            },
            move |_ctx| {
                while !parked_cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(JobFinal::NoPayload)
            },
        );
        let parked_id = *sup.latest_job.get(&crate::job::JobKind::LtcDecode).unwrap();

        let mut els = test_els(AppStateSnapshot::initial());
        // The engine published the terminal Cancelled phase for the previous job.
        let mut status = JobStatus::running("decode");
        status.progress.phase = JobPhase::Cancelled;
        els.current
            .jobs
            .insert(crate::job::JobKind::LtcDecode, status);

        cmd_parse_ltc_wav_file(&mut els, &mut sup, wav.to_str().unwrap(), false);

        let respawned = *sup.latest_job.get(&crate::job::JobKind::LtcDecode).unwrap();
        assert_ne!(
            respawned, parked_id,
            "a re-decode must spawn a new job once the published phase is terminal"
        );
        cancel.cancel();
        sup.shutdown(std::time::Duration::from_secs(5));
    }

    // ── job_event_is_stale (stale-event gate) ────────────────────────────

    use crate::job::{JobFinal, JobId, JobItem, JobOutcome};

    fn finished(kind: JobKind, job: u64) -> JobEvent {
        JobEvent::Finished {
            job: JobId(job),
            kind,
            outcome: JobOutcome::Succeeded { log: String::new() },
            payload: JobFinal::Conversion {
                encoder_used: None,
                steps_attempted: 1,
            },
        }
    }

    fn item(kind: JobKind, job: u64) -> JobEvent {
        JobEvent::Item {
            job: JobId(job),
            kind,
            item: JobItem::DurationResult {
                path: PathBuf::from("x"),
                secs: Some(1.0),
            },
        }
    }

    #[test]
    fn stale_finished_event_is_rejected() {
        let mut latest = std::collections::HashMap::new();
        latest.insert(JobKind::LtcDecode, JobId(2));
        assert!(job_event_is_stale(
            &latest,
            &finished(JobKind::LtcDecode, 1)
        ));
    }

    #[test]
    fn fresh_finished_event_passes() {
        let mut latest = std::collections::HashMap::new();
        latest.insert(JobKind::LtcDecode, JobId(2));
        assert!(!job_event_is_stale(
            &latest,
            &finished(JobKind::LtcDecode, 2)
        ));
    }

    #[test]
    fn stale_item_event_is_rejected() {
        let mut latest = std::collections::HashMap::new();
        latest.insert(JobKind::DurationProbe, JobId(7));
        assert!(job_event_is_stale(
            &latest,
            &item(JobKind::DurationProbe, 6)
        ));
    }

    #[test]
    fn fresh_item_event_passes() {
        let mut latest = std::collections::HashMap::new();
        latest.insert(JobKind::DurationProbe, JobId(7));
        assert!(!job_event_is_stale(
            &latest,
            &item(JobKind::DurationProbe, 7)
        ));
    }

    #[test]
    fn event_for_never_spawned_kind_is_stale() {
        let latest: std::collections::HashMap<JobKind, JobId> = std::collections::HashMap::new();
        assert!(job_event_is_stale(
            &latest,
            &finished(JobKind::Conversion, 1)
        ));
        assert!(job_event_is_stale(&latest, &item(JobKind::Conversion, 1)));
    }

    // ── EngineLoopState ───────────────────────────────────────────────────

    #[test]
    fn engine_loop_state_defaults() {
        let els = test_els(AppStateSnapshot::initial());
        assert_eq!(els.recovery_attempts, 0);
        assert_eq!(els.beep_recovery_attempts, 0);
        assert_eq!(els.log_id_counter, 0);
        assert_eq!(els.last_device_id, None);
        assert_eq!(els.previous_device, None);
        assert_eq!(els.last_beep_device_id, None);
        assert_eq!(els.previous_beep_device, None);
        assert_eq!(els.last_auto_applied_ltc_gen, 0);
        assert_eq!(els.last_auto_applied_group_ltc_gen, 0);
        assert_eq!(els.pending_recording, None);
        assert_eq!(els.last_published, None);
        assert_eq!(els.applied_command_seq, 0);
    }

    // ── apply_simple_converter_setting ──────────────────────────────────

    #[test]
    fn simple_converter_setters_map_one_field_each() {
        use crate::command::ConverterCommand;
        let mut s = crate::state::ConverterUserSettings::initial();

        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetMetadataOnly(true)
        ));
        assert!(s.metadata_only);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetGenerateSyntheticVideo(true)
        ));
        assert!(s.generate_synthetic_video);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetCopyVideo(true)
        ));
        assert!(s.copy_video);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetSplitTracks(true)
        ));
        assert!(s.split_tracks);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetDropLtcTrack(true)
        ));
        assert!(s.drop_ltc_track);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetConcatAudio(true)
        ));
        assert!(s.concat_audio);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetStartFromLtc(true)
        ));
        assert!(s.set_start_from_ltc);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetEmbedCameraMetadata(false)
        ));
        assert!(!s.embed_camera_metadata);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetLtcFileIndex(3)
        ));
        assert_eq!(s.ltc_file_idx, 3);
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetVideoCodec("av1".into())
        ));
        assert_eq!(s.video_encoder, "av1");
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetAudioEncoder("aac".into())
        ));
        assert_eq!(s.audio_encoder, "aac");
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetFilenamePrefix("pre".into())
        ));
        assert_eq!(s.filename_prefix, "pre");
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetAudioSuffixTemplate("_a".into())
        ));
        assert_eq!(s.audio_suffix_template, "_a");
        assert!(apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetVideoSuffixTemplate("_v".into())
        ));
        assert_eq!(s.video_suffix_template, "_v");
    }

    #[test]
    fn special_converter_commands_are_not_simple_setters() {
        use crate::command::ConverterCommand;
        let mut s = crate::state::ConverterUserSettings::initial();
        let before = s.clone();

        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetContainer("mkv".into())
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SwapChannelMapCells(0, 1)
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SetOutputFolder(PathBuf::from("/x"))
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SelectFolder(PathBuf::from("/x"))
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::SelectRecording(0)
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::StartConversion
        ));
        assert!(!apply_simple_converter_setting(
            &mut s,
            &ConverterCommand::CancelConversion
        ));
        assert_eq!(
            s, before,
            "special commands must not mutate settings in the simple setter"
        );
    }

    // ── job-event handlers ───────────────────────────────────────────────

    fn make_ltc_result() -> audio_core::LtcDetectionResult {
        audio_core::LtcDetectionResult {
            status: audio_core::LtcDecodeStatus::Success,
            detected_fps: 25.0,
            drop_frame: false,
            total_possible_frames: 100,
            valid_frames: 100,
            timecodes: vec![],
            avg_confidence: 0.95,
            details: vec![],
            total_audio_duration_secs: 4.0,
            sample_rate: 48000,
            processing_time_ms: 10.0,
            first_ltc_timecode_secs: 0.0,
            quality: None,
            chunk_summaries: Vec::new(),
        }
    }

    #[test]
    fn on_conversion_finished_consumes_encoder_used() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::Conversion, JobStatus::running("conversion"));
        on_conversion_finished(
            &mut els,
            JobOutcome::Succeeded { log: String::new() },
            JobFinal::Conversion {
                encoder_used: Some("av1_nvenc".into()),
                steps_attempted: 2,
            },
        );
        // The Some("av1_nvenc") payload above must be consumed: the handler
        // writes the converter status channel and the job ends Succeeded.
        assert_eq!(
            els.current.status.last,
            crate::state::StatusChannel::Converter
        );
        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_conversion_finished_encoder_none_keeps_plain_message() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::Conversion, JobStatus::running("conversion"));
        on_conversion_finished(
            &mut els,
            JobOutcome::Succeeded { log: String::new() },
            JobFinal::Conversion {
                encoder_used: None,
                steps_attempted: 1,
            },
        );
        // encoder_used: None payload still terminates successfully through
        // the converter status channel.
        assert_eq!(
            els.current.status.last,
            crate::state::StatusChannel::Converter
        );
        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_conversion_finished_failed_sets_error() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::Conversion, JobStatus::running("conversion"));
        on_conversion_finished(
            &mut els,
            JobOutcome::Failed {
                error: "boom".into(),
                log: String::new(),
                cause: job::JobFailureCause::Worker,
            },
            JobFinal::Conversion {
                encoder_used: None,
                steps_attempted: 1,
            },
        );
        assert_eq!(
            els.current.job(JobKind::Conversion).error.as_deref(),
            Some("boom")
        );
        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Failed
        );
    }

    #[test]
    fn on_ltc_decode_finished_applies_once_per_generation() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.converter.groups = vec![MatchedGroup {
            prefix: "T".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
            files: vec![PathBuf::from("/tmp/T_S01.wav")],
        }];
        els.current.converter.selected_group_idx = Some(0);
        els.current.decode.generation = 5;
        els.current.decode.generation = 5;

        let payload = || JobFinal::Decode {
            result: Ok(make_ltc_result()),
            path: PathBuf::from("/tmp/T_S01.wav"),
        };
        let outcome = || JobOutcome::Succeeded { log: String::new() };

        on_ltc_decode_finished(&mut els, outcome(), payload());
        assert!(
            els.current.converter.settings.split_tracks,
            "first finish auto-applies"
        );
        assert!(els.current.converter.settings.set_start_from_ltc);

        // User un-ticks, then a duplicate event for the same generation arrives.
        els.current.converter.settings.split_tracks = false;
        on_ltc_decode_finished(&mut els, outcome(), payload());
        assert!(
            !els.current.converter.settings.split_tracks,
            "latch must prevent re-apply within a generation"
        );

        // New generation → auto-apply again.
        els.current.decode.generation = 6;
        on_ltc_decode_finished(&mut els, outcome(), payload());
        assert!(
            els.current.converter.settings.split_tracks,
            "new generation re-applies"
        );
    }

    #[test]
    fn on_ltc_decode_finished_cancel_error_clears_result() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::LtcDecode, JobStatus::running("decoding"));
        els.current.decode.result = Some(make_ltc_result());
        on_ltc_decode_finished(
            &mut els,
            job::JobOutcome::Cancelled { log: String::new() },
            job::JobFinal::NoPayload,
        );
        assert!(els.current.decode.result.is_none());
        assert!(
            els.current.decode.error.is_none(),
            "cancel must not surface as an error"
        );
        assert_eq!(
            els.current
                .jobs
                .get(&JobKind::LtcDecode)
                .map(|s| s.progress.phase),
            Some(job::JobPhase::Cancelled),
            "a cancelled decode must end in the Cancelled phase",
        );
    }

    #[test]
    fn on_ltc_decode_finished_failed_error_surfaces() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.decode.result = Some(make_ltc_result());
        on_ltc_decode_finished(
            &mut els,
            job::JobOutcome::Failed {
                error: "boom".into(),
                log: String::new(),
                cause: job::JobFailureCause::Worker,
            },
            job::JobFinal::Decode {
                result: Err(LtcDecodeError::Failed("x".into())),
                path: PathBuf::from("/tmp/x.wav"),
            },
        );
        assert!(
            els.current.decode.error.is_some(),
            "failures must surface as an error"
        );
        assert!(els.current.decode.result.is_none());
        assert_ne!(
            els.current
                .jobs
                .get(&JobKind::LtcDecode)
                .map(|s| s.progress.phase),
            Some(job::JobPhase::Cancelled),
            "a failed decode must not be reported as cancelled",
        );
    }

    // ── on_clip_probes_finished (characterization) ────────────────────────

    fn clip_probe_event(probes: Vec<Result<crate::ffprobe::VideoAudioProbe, String>>) -> JobEvent {
        JobEvent::Finished {
            job: job::JobId(7),
            kind: JobKind::ClipProbe,
            outcome: JobOutcome::Succeeded { log: String::new() },
            payload: JobFinal::ClipProbes {
                probes,
                cameras: vec![Some(crate::camera_meta::CameraInfo {
                    make: Some("Sony".to_string()),
                    model: Some("NEX-FS100EK".to_string()),
                    source: crate::camera_meta::CameraMetaSource::ExifTool,
                    creation_date: None,
                    lens: None,
                    serial: None,
                    creation_time: None,
                    gamma: None,
                    native_timecode: None,
                    exposure_summary: None,
                })],
                device_name: Some("cam-a".to_string()),
            },
        }
    }

    fn two_channel_probe() -> crate::ffprobe::VideoAudioProbe {
        crate::ffprobe::VideoAudioProbe {
            total_audio_channels: 2,
            streams: vec![AudioStreamInfo {
                stream_index: 0,
                channels: 2,
                codec_name: "pcm_s16le".into(),
                sample_rate: 48000,
            }],
            is_video_file: true,
        }
    }

    fn els_with_video_group() -> EngineLoopState {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.converter.probes_generation = 1;
        els.current.converter.selected_group_idx = Some(0);
        els.current.converter.groups.push(MatchedGroup {
            prefix: "MVI_".into(),
            rel_dir: String::new(),
            files: vec![PathBuf::from("/card/MVI_0001.MP4")],
            recording_type: crate::converter::RecordingType::VideoClipSequence,
        });
        els.current
            .jobs
            .insert(JobKind::ClipProbe, JobStatus::running("probing"));
        els
    }

    #[test]
    fn clip_probes_finished_video_group_seeds_decode_probe_and_resizes_channel_map() {
        let mut els = els_with_video_group();
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            clip_probe_event(vec![Ok(two_channel_probe())]),
        );

        // Decode panel seeded from the first successful probe.
        assert!(
            els.current.decode.probe.is_some(),
            "video group must seed the decode probe"
        );
        assert_eq!(els.current.decode.selected_stream, 0);
        assert_eq!(els.current.decode.selected_channel, 0);
        assert!(els.current.decode.error.is_none());

        // Converter snapshot populated.
        assert_eq!(els.current.converter.probes.len(), 1);
        assert!(els.current.converter.probes[0].is_some());
        assert_eq!(els.current.converter.camera_meta.len(), 1);
        assert_eq!(els.current.converter.device_name.as_deref(), Some("cam-a"));

        // Channel map reconciled to the probe's channel count.
        assert_eq!(els.current.converter.settings.channel_map.num_channels(), 2);

        // Job status reached the terminal Succeeded phase.
        assert_eq!(
            els.current.job(JobKind::ClipProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn clip_probes_finished_video_group_all_err_surfaces_decode_error() {
        let mut els = els_with_video_group();
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            clip_probe_event(vec![Err("no streams".to_string())]),
        );

        assert!(els.current.decode.probe.is_none());
        assert!(
            els.current.decode.error.is_some(),
            "failed probes must surface a decode error"
        );
        // Converter snapshot still populated (per-file None for failed probes).
        assert_eq!(els.current.converter.probes, vec![None]);
        assert_eq!(els.current.converter.device_name.as_deref(), Some("cam-a"));
    }

    #[test]
    fn clip_probes_finished_audio_group_skips_decode_seed_and_channel_reconcile() {
        let mut els = els_with_video_group();
        els.current.converter.groups[0].recording_type =
            crate::converter::RecordingType::MultiTrackAudio;
        // Channel map at a non-probe width must stay untouched for audio groups.
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            clip_probe_event(vec![Ok(two_channel_probe())]),
        );

        assert!(
            els.current.decode.probe.is_none(),
            "audio groups must not seed the decode probe"
        );
        assert!(els.current.decode.error.is_none());
        assert_eq!(
            els.current.converter.probes.len(),
            1,
            "probes still populate for audio groups"
        );
    }

    #[test]
    fn clip_probes_finished_zero_generation_ignores_payload() {
        let mut els = els_with_video_group();
        els.current.converter.probes_generation = 0;
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            clip_probe_event(vec![Ok(two_channel_probe())]),
        );

        assert!(
            els.current.decode.probe.is_none(),
            "stale (generation 0) results must be ignored"
        );
        assert!(els.current.converter.probes.is_empty());
        assert!(els.current.converter.camera_meta.is_empty());
        assert!(els.current.converter.device_name.is_none());
    }

    #[test]
    fn clip_probes_finished_wrong_payload_is_logged_and_dropped() {
        let mut els = els_with_video_group();
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            JobEvent::Finished {
                job: job::JobId(8),
                kind: JobKind::ClipProbe,
                outcome: JobOutcome::Succeeded { log: String::new() },
                payload: JobFinal::DurationsDone, // wrong payload for ClipProbe
            },
        );
        assert!(
            els.current.converter.probes.is_empty(),
            "mismatched payload must not be applied"
        );
        // Outcome still transitions the job phase.
        assert_eq!(
            els.current.job(JobKind::ClipProbe).phase(),
            JobPhase::Succeeded
        );
    }

    // ── update_clapper_animation decay tests were relocated to
    //    ltc-gui/src/clap_anim.rs (GUI-local animation ownership, Phase 5).

    #[test]
    fn handle_job_event_ignores_wrong_payload_without_panicking() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::Conversion, JobStatus::running("conversion"));
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            JobEvent::Finished {
                job: job::JobId(1),
                kind: JobKind::Conversion,
                outcome: JobOutcome::Succeeded { log: String::new() },
                payload: JobFinal::DurationsDone, // wrong payload for Conversion
            },
        );
        // Outcome is still applied, but the (missing) encoder payload must
        // not produce the completion message.
        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Succeeded
        );
        assert_ne!(
            els.current.status.last,
            crate::state::StatusChannel::Converter,
            "wrong payload must not write the converter status channel",
        );
    }

    #[test]
    fn handle_job_event_item_mismatch_is_ignored_safely() {
        let mut els = test_els(AppStateSnapshot::initial());
        handle_job_event(
            &mut els,
            &mut JobSupervisor::new(),
            JobEvent::Item {
                job: job::JobId(1),
                kind: JobKind::Conversion, // wrong kind for a DurationResult item
                item: JobItem::DurationResult {
                    path: PathBuf::from("/x.wav"),
                    secs: Some(1.0),
                },
            },
        );
        assert!(
            els.current.file_durations.is_empty(),
            "mismatched item must not be applied"
        );
    }

    // ── validate_stream_channel_selection ────────────────────────────────

    fn probe_with_streams(streams: Vec<AudioStreamInfo>) -> VideoAudioProbe {
        VideoAudioProbe {
            total_audio_channels: streams.iter().map(|s| s.channels).sum(),
            streams,
            is_video_file: true,
        }
    }

    #[test]
    fn validate_stream_selection_accepts_valid_pair() {
        let probe = probe_with_streams(vec![AudioStreamInfo {
            stream_index: 2,
            channels: 2,
            codec_name: "pcm_s16le".into(),
            sample_rate: 48000,
        }]);
        assert!(validate_stream_channel_selection(&probe, 2, 1).is_ok());
    }

    #[test]
    fn validate_stream_selection_rejects_missing_stream() {
        let probe = probe_with_streams(vec![AudioStreamInfo {
            stream_index: 2,
            channels: 2,
            codec_name: "pcm_s16le".into(),
            sample_rate: 48000,
        }]);
        let err = validate_stream_channel_selection(&probe, 0, 0).unwrap_err();
        assert_eq!(err, StreamSelectionError::MissingStream { stream: 0 });
    }

    #[test]
    fn validate_stream_selection_rejects_out_of_range_channel() {
        let probe = probe_with_streams(vec![AudioStreamInfo {
            stream_index: 1,
            channels: 2,
            codec_name: "pcm_s16le".into(),
            sample_rate: 48000,
        }]);
        let err = validate_stream_channel_selection(&probe, 1, 2).unwrap_err();
        assert_eq!(
            err,
            StreamSelectionError::ChannelOutOfRange {
                channel: 2,
                channels: 2
            }
        );
    }

    use crate::job::JobPhase;
    use crate::state::AppStateSnapshot;
    use audio_core::Timecode;
    use std::collections::BTreeSet;

    fn setup_state() -> AppStateSnapshot {
        init_test_config();
        AppStateSnapshot::initial()
    }

    // ── stepper_hour ──────────────────────────────────────────────────────

    #[test]
    fn test_stepper_hour_up() {
        let mut state = setup_state();
        state.start_timecode.hours = 0;
        stepper_hour(&mut state, 1);
        assert_eq!(state.start_timecode.hours, 1);
    }

    #[test]
    fn test_stepper_hour_down() {
        let mut state = setup_state();
        state.start_timecode.hours = 5;
        stepper_hour(&mut state, -1);
        assert_eq!(state.start_timecode.hours, 4);
    }

    #[test]
    fn test_stepper_hour_wrap_forward() {
        let mut state = setup_state();
        state.start_timecode.hours = 23;
        stepper_hour(&mut state, 1);
        assert_eq!(state.start_timecode.hours, 0);
    }

    #[test]
    fn test_stepper_hour_wrap_backward() {
        let mut state = setup_state();
        state.start_timecode.hours = 0;
        stepper_hour(&mut state, -1);
        assert_eq!(state.start_timecode.hours, 23);
    }

    #[test]
    fn test_stepper_hour_multiple_steps() {
        let mut state = setup_state();
        state.start_timecode.hours = 22;
        stepper_hour(&mut state, 5);
        assert_eq!(state.start_timecode.hours, 3);
    }

    #[test]
    fn test_stepper_hour_other_fields_unchanged() {
        let mut state = setup_state();
        state.start_timecode = Timecode {
            hours: 5,
            minutes: 30,
            seconds: 15,
            frames: 10,
        };
        stepper_hour(&mut state, 1);
        assert_eq!(state.start_timecode.minutes, 30);
        assert_eq!(state.start_timecode.seconds, 15);
        assert_eq!(state.start_timecode.frames, 10);
    }

    // ── auto_apply_ltc_to_settings ───────────────────────────────────────

    #[test]
    fn auto_apply_ltc_sets_converter_flags() {
        let mut state = setup_state();
        state.converter.settings.split_tracks = false;
        state.converter.settings.drop_ltc_track = false;
        state.converter.settings.set_start_from_ltc = false;
        auto_apply_ltc_to_settings(&mut state, "any.wav");
        assert!(state.converter.settings.split_tracks);
        assert!(state.converter.settings.drop_ltc_track);
        assert!(state.converter.settings.set_start_from_ltc);
    }

    #[test]
    fn auto_apply_group_ltc_sets_converter_flags() {
        let mut state = setup_state();
        state.converter.settings.split_tracks = false;
        state.converter.settings.drop_ltc_track = false;
        state.converter.settings.set_start_from_ltc = false;
        auto_apply_group_ltc_to_settings(&mut state);
        assert!(state.converter.settings.split_tracks);
        assert!(state.converter.settings.drop_ltc_track);
        assert!(state.converter.settings.set_start_from_ltc);
    }

    #[test]
    fn auto_apply_ltc_derives_idx_from_decoded_audio_path() {
        let mut state = setup_state();
        let files = vec![
            PathBuf::from("TEST_S01.wav"),
            PathBuf::from("TEST_S02.wav"),
            PathBuf::from("TEST_S03.wav"),
            PathBuf::from("TEST_S04.wav"),
        ];
        state.converter.groups = vec![MatchedGroup {
            prefix: "TEST".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
            files: files.clone(),
        }];
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.ltc_file_idx = 999;

        auto_apply_ltc_to_settings(&mut state, "TEST_S02.wav");

        assert_eq!(
            state.converter.settings.ltc_file_idx, 1,
            "must derive index from decoded path position in audio group"
        );
        assert!(state.converter.settings.split_tracks);
        assert!(state.converter.settings.drop_ltc_track);
        assert!(state.converter.settings.set_start_from_ltc);
    }

    #[test]
    fn auto_apply_ltc_skips_idx_for_path_not_in_group() {
        let mut state = setup_state();
        let files = vec![PathBuf::from("TEST_S01.wav"), PathBuf::from("TEST_S02.wav")];
        state.converter.groups = vec![MatchedGroup {
            prefix: "TEST".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
            files: files.clone(),
        }];
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.ltc_file_idx = 999;

        auto_apply_ltc_to_settings(&mut state, "NONEXISTENT.wav");

        assert_eq!(
            state.converter.settings.ltc_file_idx, 999,
            "must not change idx when decoded path is not in group"
        );
        assert!(state.converter.settings.split_tracks);
    }

    #[test]
    fn auto_apply_ltc_skips_idx_for_video_group() {
        let mut state = setup_state();
        state.converter.groups = vec![MatchedGroup {
            prefix: "CLIP".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::VideoClipSequence,
            files: vec![PathBuf::from("GOPR0001.MP4"), PathBuf::from("GOPR0002.MP4")],
        }];
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.ltc_file_idx = 999;

        auto_apply_ltc_to_settings(&mut state, "GOPR0001.MP4");

        assert_eq!(
            state.converter.settings.ltc_file_idx, 999,
            "must not change idx for VideoClipSequence groups (uses ltc_video_source)"
        );
    }

    // ── stepper_minute ────────────────────────────────────────────────────

    #[test]
    fn test_stepper_minute_up() {
        let mut state = setup_state();
        state.start_timecode.minutes = 0;
        stepper_minute(&mut state, 1);
        assert_eq!(state.start_timecode.minutes, 1);
    }

    #[test]
    fn test_stepper_minute_down() {
        let mut state = setup_state();
        state.start_timecode.minutes = 30;
        stepper_minute(&mut state, -1);
        assert_eq!(state.start_timecode.minutes, 29);
    }

    #[test]
    fn test_stepper_minute_wrap_forward() {
        let mut state = setup_state();
        state.start_timecode.minutes = 59;
        stepper_minute(&mut state, 1);
        assert_eq!(state.start_timecode.minutes, 0);
    }

    #[test]
    fn test_stepper_minute_wrap_backward() {
        let mut state = setup_state();
        state.start_timecode.minutes = 0;
        stepper_minute(&mut state, -1);
        assert_eq!(state.start_timecode.minutes, 59);
    }

    #[test]
    fn test_stepper_minute_large_delta() {
        let mut state = setup_state();
        state.start_timecode.minutes = 5;
        stepper_minute(&mut state, 100);
        assert_eq!(state.start_timecode.minutes, 45);
    }

    // ── stepper_second ────────────────────────────────────────────────────

    #[test]
    fn test_stepper_second_up() {
        let mut state = setup_state();
        state.start_timecode.seconds = 0;
        stepper_second(&mut state, 1);
        assert_eq!(state.start_timecode.seconds, 1);
    }

    #[test]
    fn test_stepper_second_wrap_forward() {
        let mut state = setup_state();
        state.start_timecode.seconds = 59;
        stepper_second(&mut state, 1);
        assert_eq!(state.start_timecode.seconds, 0);
    }

    #[test]
    fn test_stepper_second_wrap_backward() {
        let mut state = setup_state();
        state.start_timecode.seconds = 0;
        stepper_second(&mut state, -1);
        assert_eq!(state.start_timecode.seconds, 59);
    }

    #[test]
    fn test_stepper_second_down() {
        let mut state = setup_state();
        state.start_timecode.seconds = 30;
        stepper_second(&mut state, -5);
        assert_eq!(state.start_timecode.seconds, 25);
    }

    // ── stepper_frame ─────────────────────────────────────────────────────

    #[test]
    fn test_stepper_frame_up() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 0;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 1);
    }

    #[test]
    fn test_stepper_frame_wrap_forward_25fps() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 24;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0);
    }

    #[test]
    fn test_stepper_frame_wrap_forward_30fps() {
        let mut state = setup_state();
        state.fps_index = 4;
        state.start_timecode.frames = 29;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0);
    }

    #[test]
    fn test_stepper_frame_wrap_forward_24fps() {
        let mut state = setup_state();
        state.fps_index = 0;
        state.start_timecode.frames = 23;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0);
    }

    #[test]
    fn test_stepper_frame_down() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 15;
        stepper_frame(&mut state, -1);
        assert_eq!(state.start_timecode.frames, 14);
    }

    #[test]
    fn test_stepper_frame_wrap_backward_25fps() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 0;
        stepper_frame(&mut state, -1);
        assert_eq!(state.start_timecode.frames, 24);
    }

    #[test]
    fn test_stepper_frame_wrap_backward_30fps() {
        let mut state = setup_state();
        state.fps_index = 4;
        state.start_timecode.frames = 0;
        stepper_frame(&mut state, -1);
        assert_eq!(state.start_timecode.frames, 29);
    }

    #[test]
    fn test_stepper_frame_fps_changes_max() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 24;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0, "25fps: 24→0");

        state.fps_index = 4;
        state.start_timecode.frames = 29;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0, "30fps: 29→0");

        state.fps_index = 0;
        state.start_timecode.frames = 23;
        stepper_frame(&mut state, 1);
        assert_eq!(state.start_timecode.frames, 0, "24fps: 23→0");
    }

    #[test]
    fn test_stepper_frame_large_delta() {
        let mut state = setup_state();
        state.fps_index = 1;
        state.start_timecode.frames = 5;
        stepper_frame(&mut state, 50);
        assert_eq!(state.start_timecode.frames, 5);
    }

    // ── ProcessCommand: basic command effects on state ────────────────────

    #[test]
    fn test_process_command_toggle_lock() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        // ToggleLock on: false → true
        process_command(
            GuiCommand::ToggleLock,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(els.current.is_locked);
    }

    #[test]
    fn test_process_command_toggle_lock_twice() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ToggleLock,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        process_command(
            GuiCommand::ToggleLock,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(!els.current.is_locked);
    }

    #[test]
    fn test_process_command_set_fps_index_valid() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetFpsIndex(4),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.fps_index, 4);
        assert_eq!(els.current.fps(), 30.0);
        assert!(!els.current.drop_frame());
    }

    #[test]
    fn test_process_command_set_fps_index_drop_frame() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetFpsIndex(3),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.fps_index, 3);
        assert!((els.current.fps() - 29.97).abs() < 0.01);
        assert!(els.current.drop_frame());
    }

    #[test]
    fn test_process_command_set_fps_index_out_of_range() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetFpsIndex(99),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.fps_index, 1);
        assert_eq!(els.current.fps(), 25.0);
    }

    #[test]
    fn test_process_command_set_theme() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetTheme(true),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(els.current.is_dark_theme);

        process_command(
            GuiCommand::SetTheme(false),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(!els.current.is_dark_theme);
    }

    #[test]
    fn test_process_command_toggle_theme() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ToggleTheme,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(
            els.current.is_dark_theme,
            "toggle from initial false → true"
        );

        process_command(
            GuiCommand::ToggleTheme,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(!els.current.is_dark_theme, "toggle again true → false");
    }

    #[test]
    fn test_process_command_set_text_scale() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetTextScale(150),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.text_scale_percent, 150);

        process_command(
            GuiCommand::SetTextScale(10_000),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.text_scale_percent, 400, "high values clamp");

        process_command(
            GuiCommand::SetTextScale(1),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.text_scale_percent, 50, "low values clamp");
    }

    #[test]
    fn test_process_command_clear_logs() {
        let mut state = setup_state();
        state.clapper.logs.push(ClapLogItem {
            id: 1,
            timestamp: "12:00:00".into(),
            timecode: "01:00:00:00".into(),
            milliseconds: "0".into(),
            note: "test".into(),
        });
        state.clapper.logs.push(ClapLogItem {
            id: 2,
            timestamp: "12:00:01".into(),
            timecode: "01:00:00:01".into(),
            milliseconds: "0".into(),
            note: "test2".into(),
        });
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ClearLogs,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(els.current.clapper.logs.is_empty());
    }

    #[test]
    fn test_process_command_set_ltc_channel() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetLtcChannel(ChannelSel::Both),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.ltc_channel, ChannelSel::Both);
    }

    #[test]
    fn test_process_command_set_beep_volume() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetBeepVolume(0.75),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!((els.current.beep_volume - 0.75).abs() < 1e-6);
    }

    #[test]
    fn test_process_command_set_beep_channel() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetBeepChannel(ChannelSel::Right),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.beep_channel, ChannelSel::Right);
    }

    #[test]
    fn test_process_command_set_ltc_volume() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetLtcVolume(0.4),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!((els.current.ltc_volume - 0.4).abs() < 1e-6);
    }

    #[test]
    fn test_process_command_set_beep_frequency() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetBeepFrequency(1200.0),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!((els.current.beep_frequency - 1200.0).abs() < 1e-3);
    }

    #[test]
    fn test_process_command_set_beep_duration() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetBeepDuration(0.8),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!((els.current.beep_duration - 0.8).abs() < 1e-6);
    }

    #[test]
    fn test_process_command_set_ltc_decode_stream() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetLtcDecodeStream(2),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.decode.selected_stream, 2);
    }

    #[test]
    fn test_process_command_set_ltc_decode_channel() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetLtcDecodeChannel(1),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.decode.selected_channel, 1);
    }

    #[test]
    fn test_process_command_reset_current_timecode() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        els.current.current_timecode = Timecode {
            hours: 5,
            minutes: 4,
            seconds: 3,
            frames: 2,
        };
        process_command(
            GuiCommand::Reset,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.current_timecode, els.current.start_timecode);
    }

    #[test]
    fn test_process_command_clap_without_auto_increment() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetAutoIncrement(false),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        let take_before = els.current.clapper.take;
        process_command(
            GuiCommand::Clap,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        process_command(
            GuiCommand::Clap,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );

        assert_eq!(
            els.current.clapper.logs.len(),
            2,
            "each clap appends one log entry"
        );
        assert_eq!(
            els.current.clapper.take, take_before,
            "take must not move when auto-increment is off"
        );
    }

    #[test]
    fn cmd_clap_increments_clap_seq() {
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(setup_state());

        assert_eq!(els.current.clapper.clap_seq, 0, "no clap yet");
        process_command(
            GuiCommand::Clap,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.clap_seq, 1);
        process_command(
            GuiCommand::Clap,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(
            els.current.clapper.clap_seq, 2,
            "clap_seq must be monotonic per clap"
        );
    }

    #[test]
    fn test_process_command_set_start_timecode() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);
        let tc = Timecode {
            hours: 10,
            minutes: 20,
            seconds: 30,
            frames: 15,
        };

        process_command(
            GuiCommand::SetStartTimecode(tc),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.start_timecode, tc);
    }

    #[test]
    fn test_process_command_set_scene_take_roll() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetScene(42),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.scene, 42);

        process_command(
            GuiCommand::SetTake(7),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.take, 7);

        process_command(
            GuiCommand::SetRoll("B002".into()),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.roll, "B002");
    }

    #[test]
    fn test_process_command_scene_up_down() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        els.current.clapper.scene = 5;
        process_command(
            GuiCommand::SceneUp,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.scene, 6);

        process_command(
            GuiCommand::SceneDown,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.scene, 5);
    }

    #[test]
    fn test_process_command_take_up_down() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        els.current.clapper.take = 3;
        process_command(
            GuiCommand::TakeUp,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.take, 4);

        process_command(
            GuiCommand::TakeDown,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.take, 3);
    }

    #[test]
    fn test_process_command_scene_down_at_zero() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        els.current.clapper.scene = 0;
        process_command(
            GuiCommand::SceneDown,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.scene, 0, "scene should not go below 0");
    }

    #[test]
    fn test_process_command_take_down_at_zero() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        els.current.clapper.take = 0;
        process_command(
            GuiCommand::TakeDown,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.clapper.take, 0, "take should not go below 0");
    }

    #[test]
    fn test_process_command_set_sample_rate() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetSampleRate(48000),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.sample_rate, 48000);
    }

    #[test]
    fn test_process_command_set_auto_increment() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetAutoIncrement(false),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(!els.current.clapper.auto_increment_take);

        process_command(
            GuiCommand::SetAutoIncrement(true),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!(els.current.clapper.auto_increment_take);
    }

    #[test]
    fn test_process_command_set_decode_fps_index() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetDecodeFpsIndex(4),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.decode.fps_index, 4);
        assert_eq!(els.current.decode_fps(), 30.0);
        assert!(!els.current.decode_drop_frame());
    }

    #[test]
    fn test_process_command_set_decode_fps_index_drop_frame() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetDecodeFpsIndex(3),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        assert!((els.current.decode_fps() - 29.97).abs() < 0.01);
        assert!(els.current.decode_drop_frame());
    }

    #[test]
    fn test_process_command_set_decode_fps_index_out_of_range() {
        let state = setup_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::SetDecodeFpsIndex(99),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );
        // Should not change since index is out of range
        assert_eq!(els.current.decode.fps_index, 1);
    }

    // ── drain_ffmpeg_probe_result ─────────────────────────────────────────

    #[test]
    fn test_apply_ffmpeg_probe_result_stores_caps_and_clears_running() {
        let caps = FfmpegCapabilities {
            has_ffmpeg: true,
            available_encoders: BTreeSet::new(),
            available_formats: BTreeSet::new(),
            hw: HwDeviceCapabilities::default(),
            error_message: None,
            ffmpeg_version: None,
        };

        let mut state = AppStateSnapshot::initial();

        apply_ffmpeg_probe_result(&mut state, caps.clone());

        assert!(state.ffmpeg_caps.is_some(), "caps should be stored");
        let stored = state.ffmpeg_caps.as_ref().unwrap();
        assert!(stored.has_ffmpeg);
    }

    // ── ClearRecordingDecodeState ──────────────────────────────────────────

    fn setup_decode_state() -> AppStateSnapshot {
        use audio_core::LtcDetectionResult;
        let mut s = AppStateSnapshot::initial();
        s.decode.result = Some(LtcDetectionResult {
            status: audio_core::LtcDecodeStatus::Success,
            detected_fps: 25.0,
            drop_frame: false,
            total_possible_frames: 100,
            valid_frames: 100,
            timecodes: vec![],
            avg_confidence: 0.95,
            details: vec![],
            total_audio_duration_secs: 4.0,
            sample_rate: 48000,
            processing_time_ms: 10.0,
            first_ltc_timecode_secs: 0.0,
            quality: None,
            chunk_summaries: Vec::new(),
        });
        s.decode.error = Some("old error".into());
        s.decode.probe = Some(crate::ffprobe::VideoAudioProbe {
            total_audio_channels: 2,
            streams: vec![],
            is_video_file: true,
        });
        s.decode.group_paths = vec![std::path::PathBuf::from("clip.mp4")];
        s.decode.group_results = vec![ClipDecodeState::Pending];
        s.decode.generation = 42;
        s.decode.group_generation = 99;
        s
    }

    #[test]
    fn test_clear_recording_decode_state_clears_single_state() {
        let state = setup_decode_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ClearRecordingDecodeState,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );

        assert!(els.current.decode.result.is_none(), "single result cleared");
        assert!(els.current.decode.error.is_none(), "error cleared");
        assert!(els.current.decode.probe.is_none(), "probe cleared");
        assert_eq!(
            els.current.job(JobKind::LtcDecode).phase(),
            JobPhase::Idle,
            "LtcDecode job reset to Idle"
        );
        assert_eq!(
            els.current.decode.generation, 43,
            "decode gen bumped from 42"
        );
    }

    #[test]
    fn test_clear_recording_decode_state_clears_group_state() {
        let state = setup_decode_state();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ClearRecordingDecodeState,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );

        assert!(
            els.current.decode.group_paths.is_empty(),
            "group paths cleared"
        );
        assert!(
            els.current.decode.group_results.is_empty(),
            "group results cleared"
        );
        assert_eq!(
            els.current.job(JobKind::LtcGroupDecode).phase(),
            JobPhase::Idle,
            "LtcGroupDecode job reset to Idle"
        );
        assert_eq!(
            els.current.decode.group_generation, 100,
            "group decode gen bumped from 99"
        );
    }

    #[test]
    fn test_select_recording_resets_terminal_conversion_job_status() {
        let mut state = setup_state();
        let mut conv = crate::job::JobStatus::idle();
        conv.apply_outcome(&JobOutcome::Succeeded {
            log: "--- old ffmpeg log ---".into(),
        });
        state.jobs.insert(JobKind::Conversion, conv);

        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::Converter(ConverterCommand::SelectRecording(0)),
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );

        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Idle,
            "Conversion job status must reset to Idle on recording selection — \
             a stale Succeeded keeps the 'Conversion completed successfully!' \
             banner and ffmpeg log visible for the new recording"
        );
        assert!(
            els.current.job(JobKind::Conversion).log().is_empty(),
            "stale ffmpeg log must be cleared with the status"
        );
    }

    #[test]
    fn test_clear_recording_decode_state_generation_noop_when_empty() {
        let state = AppStateSnapshot::initial();
        let core = audio_core::AudioCore::new();
        let mut supervisor = JobSupervisor::new();
        let (event_tx, _event_rx): (
            std::sync::mpsc::Sender<audio_core::AudioEvent>,
            std::sync::mpsc::Receiver<audio_core::AudioEvent>,
        ) = std::sync::mpsc::channel();
        let mut els = test_els(state);

        process_command(
            GuiCommand::ClearRecordingDecodeState,
            &core,
            true,
            &event_tx,
            &mut els,
            &mut supervisor,
        );

        // Should not panic on empty state, just bump generations
        assert_eq!(els.current.decode.generation, 1, "decode gen bumped from 0");
        assert_eq!(
            els.current.decode.group_generation, 1,
            "group decode gen bumped from 0"
        );
    }

    // ── assemble_converter_settings ─────────────────────────────────────

    fn make_audio_group(files: Vec<PathBuf>) -> MatchedGroup {
        MatchedGroup {
            prefix: "TASCAM_0097".to_string(),
            rel_dir: String::new(),
            files,
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
        }
    }

    #[test]
    fn test_assemble_converter_settings_repairs_stale_map_for_audio() {
        let mut state = setup_state();
        let files: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/tmp/TASCAM_0097S{}.wav", i + 1)))
            .collect();
        state.converter.groups = vec![make_audio_group(files)];
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.channel_map = ChannelMap::identity(1);
        state.converter.settings.ltc_file_idx = 0;
        state.converter.settings.filename_prefix = "test".to_string();
        state.converter.settings.output_folder = PathBuf::from("/tmp");
        state.converter.settings.split_tracks = true;
        state.converter.settings.drop_ltc_track = true;

        let settings = assemble_converter_settings(&state)
            .expect("assemble_converter_settings should return Some for valid state");

        assert_eq!(
            settings.channel_map.num_channels(),
            4,
            "audio group channel map should be repaired to file count (4), got {}",
            settings.channel_map.num_channels()
        );
        assert_eq!(
            settings.recording_type,
            crate::converter::RecordingType::MultiTrackAudio,
        );
        assert_eq!(settings.ltc_track_channel_index, 0,);
        assert!(matches!(
            settings.pipeline,
            crate::converter::ConversionPipeline::AudioOnly { .. }
        ));
    }

    #[test]
    fn test_assemble_converter_settings_does_not_repair_video_map() {
        let mut state = setup_state();
        state.converter.groups = vec![MatchedGroup {
            prefix: "C0001".to_string(),
            rel_dir: String::new(),
            files: vec![PathBuf::from("/tmp/clip1.mp4")],
            recording_type: crate::converter::RecordingType::VideoClipSequence,
        }];
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.channel_map = ChannelMap::identity(2);
        state.converter.settings.filename_prefix = "test".to_string();
        state.converter.settings.output_folder = PathBuf::from("/tmp");

        let settings = assemble_converter_settings(&state)
            .expect("assemble_converter_settings should return Some");

        assert_eq!(
            settings.channel_map.num_channels(),
            2,
            "video group channel map must NOT be repaired, should stay at probe size (2)"
        );
        assert!(matches!(
            settings.pipeline,
            crate::converter::ConversionPipeline::VideoPassthrough
        ));
    }

    // ── output_folder defaulting ─────────────────────────────────────────

    /// Helper: call `apply_recording_selection` with minimal argument
    /// plumbing.
    fn apply_sel(state: &mut AppStateSnapshot, idx: usize) {
        let mut els = test_els(AppStateSnapshot::initial());
        std::mem::swap(&mut els.current, state);
        let mut supervisor = JobSupervisor::new();
        apply_recording_selection(&mut els, &mut supervisor, idx);
        std::mem::swap(state, &mut els.current);
    }

    /// Helper: a video group in a subdirectory (one that would be found by
    /// recursive scan).  All files are rooted under `parent`.
    fn make_video_group(parent: &Path) -> MatchedGroup {
        MatchedGroup {
            prefix: "C0001".to_string(),
            rel_dir: parent.file_name().unwrap().to_string_lossy().to_string(),
            files: vec![parent.join("C0001.MP4")],
            recording_type: crate::converter::RecordingType::VideoClipSequence,
        }
    }

    #[test]
    fn defaults_to_record_parent_dir_subdir() {
        let root = Path::new("/root");
        let first_dir = root.join("day1");
        let second_dir = root.join("day2");
        let mut state = setup_state();
        state.converter.groups_folder = Some(root.to_path_buf());
        state.converter.groups = vec![make_video_group(&first_dir), make_video_group(&second_dir)];
        state.converter.settings.output_folder = PathBuf::new();

        apply_sel(&mut state, 0);

        assert_eq!(
            state.converter.settings.output_folder, first_dir,
            "default output for a subdir recording should be the recording's parent dir"
        );
    }

    #[test]
    fn defaults_to_scan_root_for_root_files() {
        let root = Path::new("/root");
        let mut state = setup_state();
        state.converter.groups_folder = Some(root.to_path_buf());
        state.converter.groups = vec![MatchedGroup {
            prefix: "C0001".to_string(),
            rel_dir: String::new(),
            files: vec![root.join("C0001.MP4")],
            recording_type: crate::converter::RecordingType::VideoClipSequence,
        }];
        state.converter.settings.output_folder = PathBuf::new();

        apply_sel(&mut state, 0);

        assert_eq!(
            state.converter.settings.output_folder, root,
            "default output for a root-level recording should be the scan root"
        );
    }

    #[test]
    fn output_default_follows_recording_switch() {
        let root = Path::new("/root");
        let first_dir = root.join("day1");
        let second_dir = root.join("day2");
        let mut state = setup_state();
        state.converter.groups_folder = Some(root.to_path_buf());
        state.converter.groups = vec![make_video_group(&first_dir), make_video_group(&second_dir)];
        state.converter.settings.output_folder = PathBuf::new();

        apply_sel(&mut state, 0);
        assert_eq!(
            state.converter.settings.output_folder, first_dir,
            "first selection defaults to first dir"
        );

        apply_sel(&mut state, 1);
        assert_eq!(
            state.converter.settings.output_folder, second_dir,
            "second selection defaults to second dir when not user-set"
        );
    }

    #[test]
    fn manual_output_override_survives_recording_switch() {
        let root = Path::new("/root");
        let first_dir = root.join("day1");
        let second_dir = root.join("day2");
        let custom = Path::new("/custom/output");
        let mut state = setup_state();
        state.converter.groups_folder = Some(root.to_path_buf());
        state.converter.groups = vec![make_video_group(&first_dir), make_video_group(&second_dir)];

        state.converter.settings.output_folder = custom.to_path_buf();
        state.converter.settings.output_folder_user_set = true;

        apply_sel(&mut state, 0);
        assert_eq!(
            state.converter.settings.output_folder, custom,
            "user-set output must survive recording selection"
        );

        apply_sel(&mut state, 1);
        assert_eq!(
            state.converter.settings.output_folder, custom,
            "user-set output must survive selection switch"
        );
    }

    #[test]
    fn set_output_folder_to_new_path_marks_user_set() {
        let mut state = setup_state();
        state.converter.settings.output_folder = PathBuf::from("/old");
        state.converter.settings.output_folder_user_set = false;

        apply_set_output_folder(&mut state, PathBuf::from("/new"));

        assert_eq!(
            state.converter.settings.output_folder,
            PathBuf::from("/new")
        );
        assert!(
            state.converter.settings.output_folder_user_set,
            "setting a different folder must mark it as user-set"
        );
    }

    #[test]
    fn set_output_folder_echo_does_not_freeze_folder() {
        let root = Path::new("/root");
        let first_dir = root.join("day1");
        let second_dir = root.join("day2");
        let mut state = setup_state();
        state.converter.groups_folder = Some(root.to_path_buf());
        state.converter.groups = vec![make_video_group(&first_dir), make_video_group(&second_dir)];
        state.converter.settings.output_folder = PathBuf::new();

        apply_sel(&mut state, 0);
        assert_eq!(
            state.converter.settings.output_folder, first_dir,
            "first selection defaults to first dir"
        );
        assert!(
            !state.converter.settings.output_folder_user_set,
            "flag must be false after first auto-default"
        );

        // Simulate the GUI echo-back: SetOutputFolder with the same value
        apply_set_output_folder(&mut state, first_dir.clone());
        assert_eq!(
            state.converter.settings.output_folder, first_dir,
            "folder unchanged by no-op echo"
        );
        assert!(
            !state.converter.settings.output_folder_user_set,
            "echo must NOT set the flag — regression: echo froze the folder"
        );

        apply_sel(&mut state, 1);
        assert_eq!(
            state.converter.settings.output_folder, second_dir,
            "second selection must still re-default after a no-op echo"
        );
    }

    // ── Beep-device resolution + init paths (WP1 step 5) ──────────────────

    fn audio_device(id: &str) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: id.to_string(),
            name: id.to_string(),
            is_default: false,
            formats: Vec::new(),
            channels_min: 2,
            channels_max: 2,
            sample_rate_min: 44100,
            sample_rate_max: 48000,
            buffer_min: 0,
            buffer_max: 0,
        }
    }

    #[test]
    fn clap_with_failed_beep_keeps_bookkeeping_and_beep_failed_status() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.beep_stream = BeepStreamStatus::Failed("fake open failure".to_string());
        els.current.is_playing = true;
        let core = AudioCore::new(); // no audio state: play_beep errs

        cmd_clap(&core, &mut els);

        assert_eq!(els.current.clapper.clap_seq, 1, "clap_seq must bump");
        assert_eq!(els.current.clapper.logs.len(), 1, "one clap log entry");
        assert!(
            els.current.is_playing,
            "a missing beep must not stop the engine"
        );
        assert_eq!(
            els.current.beep_stream,
            BeepStreamStatus::Failed("fake open failure".to_string()),
            "a clap must not clear the Failed beep status"
        );
        // The status line mentions the missing beep (audio channel written,
        // clap bookkeeping unaffected — the prose itself is not asserted).
        assert!(!els.current.status.audio.is_empty());
    }

    #[test]
    fn clap_with_shared_beep_keeps_today_s_bookkeeping() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.beep_stream = BeepStreamStatus::SharedWithLtc;
        let core = AudioCore::new(); // no audio state: play_beep errs

        cmd_clap(&core, &mut els);

        assert_eq!(els.current.clapper.clap_seq, 1);
        assert_eq!(els.current.clapper.logs.len(), 1);
    }

    #[test]
    fn ltc_switch_beep_re_resolution_table() {
        // Pinned "same as LTC" by explicit id: follows the new LTC device.
        assert_eq!(
            ltc_switch_beep_re_resolution(&Some("old".to_string()), "old", "new"),
            Some("new".to_string())
        );
        // Genuinely distinct device: keeps its own id.
        assert_eq!(
            ltc_switch_beep_re_resolution(&Some("other".to_string()), "old", "new"),
            Some("other".to_string())
        );
        // Shared (None): stays shared.
        assert_eq!(ltc_switch_beep_re_resolution(&None, "old", "new"), None);
    }

    #[test]
    fn ltc_device_switch_with_pinned_beep_id_follows_the_new_ltc_device() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.selected_device = Some("ltc".to_string());
        els.last_device_id = Some("ltc".to_string());
        // User pinned "same as LTC" by picking the explicit id.
        els.current.beep_selected_device = Some("ltc".to_string());
        els.last_beep_device_id = Some("ltc".to_string());

        cmd_set_ltc_device(&core, &mut els, &event_tx_unused(), "ltc2".to_string());

        assert_eq!(els.current.selected_device, Some("ltc2".to_string()));
        assert_eq!(
            els.current.beep_selected_device,
            Some("ltc2".to_string()),
            "the pinned beep selection must follow the new LTC device"
        );
        assert_eq!(
            els.current.beep_stream,
            BeepStreamStatus::SharedWithLtc,
            "pinned-to-LTC means shared with the (new) LTC stream"
        );
        assert!(
            log.beep_calls().is_empty(),
            "no dedicated open is needed when the pinned id follows LTC"
        );
    }

    #[test]
    fn ltc_device_switch_with_distinct_beep_device_reopens_on_its_own_id() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.selected_device = Some("ltc".to_string());
        els.last_device_id = Some("ltc".to_string());
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        cmd_set_ltc_device(&core, &mut els, &event_tx_unused(), "ltc2".to_string());

        assert_eq!(els.current.selected_device, Some("ltc2".to_string()));
        assert_eq!(
            els.current.beep_selected_device,
            Some("beep1".to_string()),
            "a genuinely distinct beep device keeps its id"
        );
        assert_eq!(
            log.beep_calls(),
            vec!["beep1".to_string()],
            "the dedicated beep unit is re-opened on its own id after the LTC rebuild"
        );
        assert_eq!(els.current.beep_stream, BeepStreamStatus::Running);
    }

    #[test]
    fn recovery_action_table_holds_for_both_stream_kinds() {
        let devices_events = |kind: AudioStreamKind| {
            vec![
                AudioEvent::StreamDead { kind },
                AudioEvent::RecoveryNeeded {
                    kind,
                    reason: "kind table".to_string(),
                },
            ]
        };
        for kind in [AudioStreamKind::Ltc, AudioStreamKind::Beep] {
            for attempts in 0..=MAX_RECOVERY_ATTEMPTS {
                // StreamDead always hard-resets without consuming an attempt.
                assert_eq!(
                    recovery_action(&AudioEvent::StreamDead { kind }, attempts),
                    Some(RecoveryAction::HardReset),
                );
                // Soft events count up to MAX and then exhaust.
                let expected = if attempts < MAX_RECOVERY_ATTEMPTS {
                    Some(RecoveryAction::Attempt { next: attempts + 1 })
                } else {
                    Some(RecoveryAction::Exhausted)
                };
                assert_eq!(
                    recovery_action(
                        &AudioEvent::RecoveryNeeded {
                            kind,
                            reason: "soft".to_string(),
                        },
                        attempts
                    ),
                    expected,
                    "kind {kind:?} at attempts={attempts}"
                );
            }
            for ev in devices_events(kind) {
                let _ = ev;
            }
        }
    }

    /// Routes one event through handle_event with recording seams; returns
    /// the loop state afterwards.
    fn routed(els: &mut EngineLoopState, event: AudioEvent) {
        let core = AudioCore::new();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = {
            let log = Arc::clone(&log);
            Box::new(move |_core, id, _beep, _rate, _buf| {
                log.lock().unwrap().push(id.to_string());
                Ok(48000)
            })
        };
        let beep_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.init_beep_output = {
            let beep_log = Arc::clone(&beep_log);
            Box::new(move |_core, id, _rate, _buf| {
                beep_log.lock().unwrap().push(id.to_string());
                Ok(48000)
            })
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        handle_event(event, &core, &tx, els);
    }

    #[test]
    fn beep_kind_soft_event_bumps_only_the_beep_counter() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.last_beep_device_id = Some("beep1".to_string());

        routed(
            &mut els,
            AudioEvent::RecoveryNeeded {
                kind: AudioStreamKind::Beep,
                reason: "beep soft".to_string(),
            },
        );

        assert_eq!(els.beep_recovery_attempts, 1);
        assert_eq!(
            els.recovery_attempts, 0,
            "a Beep-kind event must never touch the LTC counter (SD2)"
        );
        assert!(
            els.current.is_playing,
            "a beep soft attempt must not stop playback"
        );
        assert_eq!(els.current.beep_stream, BeepStreamStatus::Running);
    }

    #[test]
    fn ltc_kind_soft_event_bumps_only_the_ltc_counter() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.beep_recovery_attempts = 2;
        els.last_beep_device_id = Some("beep1".to_string());
        // A failing init keeps the bumped counter visible (a successful
        // re-init resets it to 0 by contract).
        els.audio_init =
            Box::new(|_core, _id, _beep, _rate, _buf| Err("forced ltc init failure".to_string()));

        let core = AudioCore::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        handle_event(
            AudioEvent::RecoveryNeeded {
                kind: AudioStreamKind::Ltc,
                reason: "ltc soft".to_string(),
            },
            &core,
            &tx,
            &mut els,
        );

        assert_eq!(els.recovery_attempts, 1);
        assert_eq!(
            els.beep_recovery_attempts, 2,
            "an Ltc-kind event must never touch the beep counter (SD2)"
        );
        assert!(
            !els.current.is_playing,
            "the LTC recovery path stops playback while the stream is down"
        );
    }

    #[test]
    fn beep_exhaustion_sets_failed_and_leaves_playback_alone() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.beep_recovery_attempts = MAX_RECOVERY_ATTEMPTS;

        routed(
            &mut els,
            AudioEvent::RecoveryNeeded {
                kind: AudioStreamKind::Beep,
                reason: "beep exhaust".to_string(),
            },
        );

        assert!(
            matches!(els.current.beep_stream, BeepStreamStatus::Failed(_)),
            "beep exhaustion publishes Failed"
        );
        assert!(
            els.current.is_playing,
            "beep exhaustion must NOT stop LTC playback"
        );
        assert_eq!(els.recovery_attempts, 0);
    }

    #[test]
    fn ltc_exhaustion_stops_playback_as_today() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.recovery_attempts = MAX_RECOVERY_ATTEMPTS;

        routed(
            &mut els,
            AudioEvent::RecoveryNeeded {
                kind: AudioStreamKind::Ltc,
                reason: "ltc exhaust".to_string(),
            },
        );

        assert!(!els.current.is_playing);
        assert_eq!(els.beep_recovery_attempts, 0);
    }

    #[test]
    fn beep_stream_dead_hard_resets_only_the_beep_unit() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.last_beep_device_id = Some("beep1".to_string());

        routed(
            &mut els,
            AudioEvent::StreamDead {
                kind: AudioStreamKind::Beep,
            },
        );

        assert!(
            els.current.is_playing,
            "a Beep StreamDead must never stop LTC playback (SD2)"
        );
        assert_eq!(els.current.beep_stream, BeepStreamStatus::Running);
        assert_eq!(els.recovery_attempts, 0);
        assert_eq!(
            els.beep_recovery_attempts, 0,
            "the hard reset must not consume a soft attempt"
        );
    }

    #[test]
    fn ltc_recovery_rebuilds_beep_routing_dedicated() {
        // Dedicated configured: the LTC recovery re-run of ensure_audio_init
        // must pass the resolved beep device to the init seam (routing
        // rebuilt identically, WP1 plan step 7).
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.is_playing = true;
        els.current.devices = vec![audio_device("ltc"), audio_device("beep1")];
        els.current.selected_device = Some("ltc".to_string());
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_device_id = Some("ltc".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        let core = AudioCore::new();
        let seen_beep = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = {
            let seen_beep = Arc::clone(&seen_beep);
            Box::new(move |_core, _id, beep, _rate, _buf| {
                seen_beep.lock().unwrap().push(beep.map(|s| s.to_string()));
                Ok(48000)
            })
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        handle_event(
            AudioEvent::StreamDead {
                kind: AudioStreamKind::Ltc,
            },
            &core,
            &tx,
            &mut els,
        );

        assert_eq!(
            *seen_beep.lock().unwrap(),
            vec![Some("beep1".to_string())],
            "the LTC recovery's re-init must re-open the dedicated beep unit with the same id"
        );
    }

    #[test]
    fn beep_device_resolution_table() {
        let devices = vec![audio_device("a"), audio_device("b")];
        assert_eq!(resolve_beep_device(&None, &devices, "a"), None);
        assert_eq!(
            resolve_beep_device(&Some("a".to_string()), &devices, "a"),
            None,
            "beep id equal to the LTC id routes shared (SD1)"
        );
        assert_eq!(
            resolve_beep_device(&Some("b".to_string()), &devices, "a"),
            Some("b".to_string()),
            "a distinct known device routes dedicated"
        );
        assert_eq!(
            resolve_beep_device(&Some("ghost".to_string()), &devices, "a"),
            None,
            "an unknown id routes shared (the selection itself stays untouched)"
        );
    }

    /// Records the beep-device argument the seam received.
    fn recording_audio_init(
        seen: Arc<std::sync::Mutex<Vec<Option<String>>>>,
        fail: bool,
    ) -> AudioInitFn {
        Box::new(move |_core, _ltc, beep, _rate, _buf| {
            seen.lock().unwrap().push(beep.map(|s| s.to_string()));
            if fail {
                Err("forced audio init failure".to_string())
            } else {
                Ok(48000)
            }
        })
    }

    #[test]
    fn ensure_audio_init_passes_resolved_beep_device_to_seam() {
        let core = AudioCore::new();
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.devices = vec![audio_device("a"), audio_device("b")];
        els.current.selected_device = Some("a".to_string());
        els.current.beep_selected_device = Some("b".to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = recording_audio_init(Arc::clone(&seen), false);

        assert!(ensure_audio_init(&core, &mut els, &event_tx_unused()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some("b".to_string())],
            "the distinct beep device must reach the init seam"
        );
        assert!(els.current.audio_initialized);
        // The fake seam never opened a real core, whose beep status is
        // shared — the published status must mirror it.
        assert_eq!(els.current.beep_stream, BeepStreamStatus::SharedWithLtc);
    }

    #[test]
    fn ensure_audio_init_collapses_beep_id_equal_to_ltc_id() {
        let core = AudioCore::new();
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.devices = vec![audio_device("a"), audio_device("b")];
        els.current.selected_device = Some("a".to_string());
        els.current.beep_selected_device = Some("a".to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = recording_audio_init(Arc::clone(&seen), false);

        assert!(ensure_audio_init(&core, &mut els, &event_tx_unused()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![None],
            "beep id == LTC id must pass None (single shared stream, SD1)"
        );
    }

    #[test]
    fn ensure_audio_init_failure_leaves_beep_status_untouched() {
        let core = AudioCore::new();
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.devices = vec![audio_device("a")];
        els.current.selected_device = Some("a".to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = recording_audio_init(Arc::clone(&seen), true);

        assert!(!ensure_audio_init(&core, &mut els, &event_tx_unused()));
        assert!(!els.current.audio_initialized);
        assert_eq!(els.current.beep_stream, BeepStreamStatus::SharedWithLtc);
    }

    #[test]
    fn try_init_device_passes_resolved_beep_device_to_seam() {
        let core = AudioCore::new();
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.devices = vec![audio_device("a"), audio_device("b")];
        els.current.selected_device = Some("a".to_string());
        els.current.beep_selected_device = Some("b".to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        els.audio_init = recording_audio_init(Arc::clone(&seen), false);

        assert!(try_init_device(&core, &mut els));
        assert_eq!(*seen.lock().unwrap(), vec![Some("b".to_string())]);
    }

    // ── cmd_set_beep_device (WP1 step 6) ──────────────────────────────────

    /// Records every init_output (LTC) call device id and every
    /// init_beep_output call device id — the typed proof of which streams a
    /// command (re)opened.
    struct InitCallLog {
        ltc: Arc<std::sync::Mutex<Vec<String>>>,
        beep: Arc<std::sync::Mutex<Vec<String>>>,
        fail_beep_ids: Vec<String>,
    }

    impl InitCallLog {
        fn new(fail_beep_ids: Vec<String>) -> Self {
            Self {
                ltc: Arc::new(std::sync::Mutex::new(Vec::new())),
                beep: Arc::new(std::sync::Mutex::new(Vec::new())),
                fail_beep_ids,
            }
        }

        fn ltc_init(&self) -> AudioInitFn {
            let ltc = Arc::clone(&self.ltc);
            Box::new(move |_core, id, _beep, _rate, _buf| {
                ltc.lock().unwrap().push(id.to_string());
                Ok(48000)
            })
        }

        fn beep_init(&self) -> BeepInitFn {
            let beep = Arc::clone(&self.beep);
            let fail = self.fail_beep_ids.clone();
            Box::new(move |_core, id, _rate, _buf| {
                beep.lock().unwrap().push(id.to_string());
                if fail.iter().any(|f| f == id) {
                    Err(format!("fake beep open failure for {id}"))
                } else {
                    Ok(48000)
                }
            })
        }

        fn ltc_calls(&self) -> Vec<String> {
            self.ltc.lock().unwrap().clone()
        }

        fn beep_calls(&self) -> Vec<String> {
            self.beep.lock().unwrap().clone()
        }
    }

    fn els_for_beep_switch(log: &InitCallLog) -> EngineLoopState {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.devices = vec![
            audio_device("ltc"),
            audio_device("ltc2"),
            audio_device("beep1"),
            audio_device("beep2"),
        ];
        els.current.selected_device = Some("ltc".to_string());
        els.current.is_playing = true;
        els.audio_init = log.ltc_init();
        els.init_beep_output = log.beep_init();
        els
    }

    #[test]
    fn set_beep_device_shared_to_dedicated_never_touches_ltc_stream() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beep1".to_string()),
        );

        assert_eq!(els.current.beep_selected_device, Some("beep1".to_string()));
        assert_eq!(els.current.beep_stream, BeepStreamStatus::Running);
        assert!(
            log.ltc_calls().is_empty(),
            "a beep switch must never re-initialise the LTC stream (SD3), got {:?}",
            log.ltc_calls()
        );
        assert_eq!(log.beep_calls(), vec!["beep1".to_string()]);
        assert!(
            els.current.is_playing,
            "playback must keep running across a beep switch (SD3)"
        );
    }

    #[test]
    fn set_beep_device_dedicated_to_dedicated_reopens_only_the_beep_unit() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beep2".to_string()),
        );

        assert_eq!(els.current.beep_selected_device, Some("beep2".to_string()));
        assert_eq!(els.current.beep_stream, BeepStreamStatus::Running);
        assert_eq!(log.beep_calls(), vec!["beep2".to_string()]);
        assert!(log.ltc_calls().is_empty());
        assert!(els.current.is_playing);
    }

    #[test]
    fn set_beep_device_dedicated_to_shared_closes_and_keeps_ltc_playing() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        cmd_set_beep_device(&core, &mut els, &event_tx_unused(), None);

        assert_eq!(els.current.beep_selected_device, None);
        assert_eq!(
            els.current.beep_stream,
            BeepStreamStatus::SharedWithLtc,
            "dedicated→shared flips back to the shared ring (F2)"
        );
        assert!(
            log.beep_calls().is_empty(),
            "dedicated→shared must not open any stream"
        );
        assert!(log.ltc_calls().is_empty());
        assert!(els.current.is_playing);
    }

    #[test]
    fn set_beep_device_failure_reverts_and_publishes_the_restored_dedicated_route() {
        let log = InitCallLog::new(vec!["beepX".to_string()]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beepX".to_string()),
        );

        assert_eq!(
            els.current.beep_selected_device,
            Some("beep1".to_string()),
            "a failed beep switch reverts to the previous selection (picker snaps back)"
        );
        // The revert re-established a working dedicated route, so the
        // published status is the REAL state (Running), not Failed — the
        // failure itself is reported by the one notification event.
        assert_eq!(
            els.current.beep_stream,
            BeepStreamStatus::Running,
            "a working restored route must publish Running, never Failed"
        );
        assert_eq!(
            log.beep_calls(),
            vec!["beepX".to_string(), "beep1".to_string()],
            "exactly the failed id and the previous id are attempted — never the LTC device id"
        );
        assert!(
            !log.beep_calls().iter().any(|id| id == "ltc"),
            "SD4: the LTC device id is never attempted as a beep fallback"
        );
        assert!(log.ltc_calls().is_empty());
        assert!(els.current.is_playing);
    }

    #[test]
    fn set_beep_device_failure_reverting_to_shared_publishes_the_working_route() {
        let log = InitCallLog::new(vec!["beepX".to_string()]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        // Previous selection is None (shared): the revert closes the
        // dedicated unit and the beep rides the LTC ring again — the real
        // route works, so SharedWithLtc is published, never Failed.
        els.current.beep_selected_device = None;
        els.last_beep_device_id = None;

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beepX".to_string()),
        );

        assert_eq!(els.current.beep_selected_device, None);
        assert_eq!(
            els.current.beep_stream,
            BeepStreamStatus::SharedWithLtc,
            "a failed switch with a shared previous setting must publish the working shared route"
        );
        assert_eq!(
            log.beep_calls(),
            vec!["beepX".to_string()],
            "only the rejected id is attempted — the shared revert opens nothing"
        );
        assert!(
            !log.beep_calls().iter().any(|id| id == "ltc"),
            "SD4: the LTC device id is never attempted as a beep fallback"
        );
        assert!(log.ltc_calls().is_empty());
        assert!(els.current.is_playing);
    }

    #[test]
    fn set_beep_device_failure_with_failing_previous_stays_failed() {
        let log = InitCallLog::new(vec!["beepX".to_string(), "beep1".to_string()]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beepX".to_string()),
        );

        assert_eq!(els.current.beep_selected_device, Some("beep1".to_string()));
        assert!(
            matches!(els.current.beep_stream, BeepStreamStatus::Failed(_)),
            "when the reverted selection also fails to open, Failed stays published (SD4)"
        );
        assert!(log.ltc_calls().is_empty());
        assert!(els.current.is_playing);
    }

    #[test]
    fn set_beep_device_none_equal_to_ltc_id_both_route_shared() {
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        // Explicit Some(ltc-id) is a shared-direction change, not a second open.
        let mut els = els_for_beep_switch(&log);
        cmd_set_beep_device(&core, &mut els, &event_tx_unused(), Some("ltc".to_string()));
        assert_eq!(
            els.current.beep_selected_device,
            Some("ltc".to_string()),
            "the user's explicit 'same as LTC by id' choice is stored"
        );
        assert_eq!(els.current.beep_stream, BeepStreamStatus::SharedWithLtc);
        assert!(log.beep_calls().is_empty());
        assert!(log.ltc_calls().is_empty());
    }

    #[test]
    fn set_beep_device_success_persists_selection() {
        init_test_config();
        let log = InitCallLog::new(vec![]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);

        cmd_set_beep_device(
            &core,
            &mut els,
            &event_tx_unused(),
            Some("beep1".to_string()),
        );
        assert_eq!(
            crate::config::load().beep_device_id,
            Some("beep1".to_string()),
            "a successful switch must persist the selection"
        );

        cmd_set_beep_device(&core, &mut els, &event_tx_unused(), None);
        assert_eq!(
            crate::config::load().beep_device_id,
            None,
            "switching back to shared must persist None"
        );
    }

    #[test]
    fn set_beep_device_failure_emits_one_notification_per_failure() {
        let log = InitCallLog::new(vec!["beepX".to_string()]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        let (tx, rx) = std::sync::mpsc::channel();

        cmd_set_beep_device(&core, &mut els, &tx, Some("beepX".to_string()));

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let beep_failures = events
            .iter()
            .filter(|ev| {
                matches!(
                    ev,
                    AudioEvent::StreamError {
                        kind: AudioStreamKind::Beep,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            beep_failures, 1,
            "exactly one GUI notification per failure transition (SD4), got {events:?}"
        );
    }

    #[test]
    fn set_beep_device_double_failure_emits_one_notification_per_failure_transition() {
        // Both the new id and the reverted-to id fail: the switch failure
        // and the failed revert each emit exactly one notification, and the
        // published status ends Failed (genuinely no working beep route).
        let log = InitCallLog::new(vec!["beepX".to_string(), "beep1".to_string()]);
        let core = AudioCore::new();
        let mut els = els_for_beep_switch(&log);
        els.current.beep_selected_device = Some("beep1".to_string());
        els.last_beep_device_id = Some("beep1".to_string());
        let (tx, rx) = std::sync::mpsc::channel();

        cmd_set_beep_device(&core, &mut els, &tx, Some("beepX".to_string()));

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let beep_failures = events
            .iter()
            .filter(|ev| {
                matches!(
                    ev,
                    AudioEvent::StreamError {
                        kind: AudioStreamKind::Beep,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            beep_failures, 2,
            "one notification per failure transition: the switch AND the failed revert, got {events:?}"
        );
        assert!(
            matches!(els.current.beep_stream, BeepStreamStatus::Failed(_)),
            "with no working route left, Failed is the real state"
        );
        assert_eq!(
            els.current.beep_selected_device,
            Some("beep1".to_string()),
            "the selection still reverts to the user's previous choice"
        );
        assert!(
            !log.beep_calls().iter().any(|id| id == "ltc"),
            "SD4: the LTC device id is never attempted as a beep fallback"
        );
        assert!(log.ltc_calls().is_empty());
    }

    // ── cmd_clap status decision (review: revert-and-show-real-state) ─────

    #[test]
    fn clap_missing_beep_reason_is_none_while_the_route_works() {
        // Structural guarantee: a working beep route can never take the
        // missing-beep branch — the decision is keyed on the play_beep
        // outcome, not on the published status.
        assert_eq!(
            clap_missing_beep_reason(true, &BeepStreamStatus::Running),
            None
        );
        assert_eq!(
            clap_missing_beep_reason(true, &BeepStreamStatus::SharedWithLtc),
            None
        );
        assert_eq!(
            clap_missing_beep_reason(true, &BeepStreamStatus::Failed("stale".into())),
            None,
            "even a stale Failed status cannot claim 'no beep' while play_beep succeeded"
        );
    }

    #[test]
    fn clap_missing_beep_reason_reports_only_a_real_failure() {
        let reason = clap_missing_beep_reason(false, &BeepStreamStatus::Failed("gone".into()));
        assert_eq!(reason.as_deref(), Some("gone"));
        assert!(clap_missing_beep_reason(false, &BeepStreamStatus::SharedWithLtc).is_some());
    }

    #[test]
    fn beep_stream_status_maps_core_status() {
        assert_eq!(
            beep_stream_status(audio_core::BeepOutputState::SharedWithLtc),
            BeepStreamStatus::SharedWithLtc
        );
        assert_eq!(
            beep_stream_status(audio_core::BeepOutputState::Dedicated { actual_rate: 48000 }),
            BeepStreamStatus::Running
        );
        assert_eq!(
            beep_stream_status(audio_core::BeepOutputState::Unavailable("nope".into())),
            BeepStreamStatus::Failed("nope".into())
        );
    }

    // ── recovery ladder decision table (WP-2.1) ──────────────────────────

    fn soft_events() -> Vec<AudioEvent> {
        vec![
            AudioEvent::StreamDied,
            AudioEvent::RecoveryNeeded {
                kind: AudioStreamKind::Ltc,
                reason: "seam test".to_string(),
            },
        ]
    }

    #[test]
    fn test_recovery_action_stream_dead_is_always_hard_reset() {
        for attempts in 0..=MAX_RECOVERY_ATTEMPTS {
            assert_eq!(
                recovery_action(
                    &AudioEvent::StreamDead {
                        kind: AudioStreamKind::Ltc,
                    },
                    attempts,
                ),
                Some(RecoveryAction::HardReset),
                "StreamDead must hard-reset without consuming a soft attempt (attempts={attempts})"
            );
        }
    }

    #[test]
    fn test_recovery_action_soft_ladder_counts_up() {
        for event in soft_events() {
            for attempts in 0..MAX_RECOVERY_ATTEMPTS {
                assert_eq!(
                    recovery_action(&event, attempts),
                    Some(RecoveryAction::Attempt { next: attempts + 1 }),
                    "soft event at attempts={attempts} must bump the counter"
                );
            }
        }
    }

    #[test]
    fn test_recovery_action_exhausted_at_max() {
        for event in soft_events() {
            assert_eq!(
                recovery_action(&event, MAX_RECOVERY_ATTEMPTS),
                Some(RecoveryAction::Exhausted),
                "soft event at MAX attempts must exhaust the ladder"
            );
        }
    }

    #[test]
    fn test_recovery_action_ignores_non_recovery_events() {
        let events = [
            AudioEvent::Underrun {
                kind: audio_core::AudioStreamKind::Ltc,
            },
            AudioEvent::StreamError {
                kind: audio_core::AudioStreamKind::Ltc,
                message: "x".to_string(),
            },
            AudioEvent::StreamRecovering { attempt: 1 },
            AudioEvent::FramesDropped { total: 3 },
        ];
        for event in events {
            assert_eq!(
                recovery_action(&event, 0),
                None,
                "non-recovery events must not drive the ladder"
            );
        }
    }

    // ── job-arrival handlers + pure helpers (WP-B coverage) ──────────────

    fn probe_caps() -> crate::converter::FfmpegCapabilities {
        let mut encs = std::collections::BTreeSet::new();
        encs.insert("pcm_s24le");
        encs.insert("libx264");
        let mut fmts = std::collections::BTreeSet::new();
        fmts.insert("mov");
        fmts.insert("matroska");
        crate::converter::FfmpegCapabilities {
            has_ffmpeg: true,
            available_encoders: encs.into_iter().map(String::from).collect(),
            available_formats: fmts.into_iter().map(String::from).collect(),
            error_message: None,
            ffmpeg_version: None,
            hw: HwDeviceCapabilities::default(),
        }
    }

    fn sd_card(
        name: &str,
        files: Vec<crate::offload::OffloadFileInfo>,
    ) -> crate::offload::SdCardInfo {
        let count = files.len();
        let total = files.iter().map(|f| f.size_bytes).sum();
        crate::offload::SdCardInfo {
            mount: PathBuf::from("/media/card"),
            volume_label: name.to_string(),
            device_name: name.to_string(),
            name_source: crate::device_name::DeviceNameSource::VolumeLabel,
            media_file_count: count,
            total_bytes: total,
            files,
            selected: vec![false; count],
            selected_count: 0,
            selected_bytes: 0,
            issues: Vec::new(),
            volume_dirty: None,
            identity: None,
        }
    }

    fn offload_file(name: &str, size: u64) -> crate::offload::OffloadFileInfo {
        crate::offload::OffloadFileInfo {
            path: PathBuf::from("/media/card").join(name),
            name: name.to_string(),
            size_bytes: size,
            modified: None,
        }
    }

    fn succeeded() -> JobOutcome {
        JobOutcome::Succeeded { log: String::new() }
    }

    #[test]
    fn on_ffmpeg_caps_finished_publishes_caps_and_succeeds() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::FfmpegCapProbe, JobStatus::running("probe"));

        on_ffmpeg_caps_finished(
            &mut els,
            &mut JobSupervisor::new(),
            succeeded(),
            JobFinal::FfmpegCaps {
                caps: Some(probe_caps()),
            },
        );

        assert!(
            els.current.ffmpeg_caps.is_some(),
            "stage-1 caps must land in the snapshot"
        );
        assert_eq!(
            els.current.job(JobKind::FfmpegCapProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_ffmpeg_caps_finished_none_and_wrong_payload_still_terminate() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::FfmpegCapProbe, JobStatus::running("probe"));

        on_ffmpeg_caps_finished(
            &mut els,
            &mut JobSupervisor::new(),
            succeeded(),
            JobFinal::FfmpegCaps { caps: None },
        );
        assert!(els.current.ffmpeg_caps.is_none());
        assert_eq!(
            els.current.job(JobKind::FfmpegCapProbe).phase(),
            JobPhase::Succeeded
        );

        // A mismatched payload must not clobber or panic — phase still applied.
        on_ffmpeg_caps_finished(
            &mut els,
            &mut JobSupervisor::new(),
            succeeded(),
            JobFinal::DurationsDone,
        );
        assert_eq!(
            els.current.job(JobKind::FfmpegCapProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_hw_validate_finished_untouched_latch_upgrades_defaults() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::HwValidate, JobStatus::running("hw-validate"));
        // Settings the caps repair leaves untouched (mkv/h264 available), so
        // the only possible container change is the untouched-latch upgrade.
        els.current.converter.settings.container = "mkv".to_string();
        els.current.converter.settings.video_encoder = "h264".to_string();

        on_hw_validate_finished(
            &mut els,
            succeeded(),
            JobFinal::FfmpegCaps {
                caps: Some(probe_caps()),
            },
        );

        // select_best_combination prefers mov/h264 over mkv/h264.
        assert_eq!(
            els.current.converter.settings.container, "mov",
            "untouched latch must allow the stage-2 default upgrade"
        );
        assert_eq!(els.current.converter.settings.video_encoder, "h264");
        assert_eq!(
            els.current.job(JobKind::HwValidate).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_hw_validate_finished_touched_latch_never_flips() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::HwValidate, JobStatus::running("hw-validate"));
        els.encoder_touched = true;
        // Same setup as the untouched test; the latch must keep mkv.
        els.current.converter.settings.container = "mkv".to_string();
        els.current.converter.settings.video_encoder = "h264".to_string();

        on_hw_validate_finished(
            &mut els,
            succeeded(),
            JobFinal::FfmpegCaps {
                caps: Some(probe_caps()),
            },
        );

        assert_eq!(
            els.current.converter.settings.container, "mkv",
            "touched latch must keep the user's container"
        );
    }

    #[test]
    fn on_video_probe_finished_ok_seeds_decode_state() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::VideoProbe, JobStatus::running("probe"));
        let probe = two_channel_probe();

        on_video_probe_finished(
            &mut els,
            succeeded(),
            JobFinal::VideoProbe { result: Ok(probe) },
        );

        assert!(els.current.decode.probe.is_some());
        assert_eq!(els.current.decode.selected_stream, 0);
        assert_eq!(els.current.decode.selected_channel, 0);
        assert!(els.current.decode.error.is_none());
        assert_eq!(
            els.current.job(JobKind::VideoProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_video_probe_finished_err_surfaces_decode_error() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::VideoProbe, JobStatus::running("probe"));

        on_video_probe_finished(
            &mut els,
            succeeded(),
            JobFinal::VideoProbe {
                result: Err("no such stream".to_string()),
            },
        );

        assert!(els.current.decode.probe.is_none());
        assert!(els.current.decode.error.is_some());
        assert_eq!(
            els.current.job(JobKind::VideoProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_offload_scan_finished_applies_default_selection_and_spawns_duration_probe() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::OffloadScan, JobStatus::running("scan"));
        els.current
            .offload
            .file_durations
            .insert(PathBuf::from("x"), Some(1.0));
        let pre_version = els.current.offload.durations_version;
        let mut sup = JobSupervisor::new();

        let card = sd_card("CAM-A", vec![offload_file("clip.MP4", 100)]);
        on_offload_scan_finished(
            &mut els,
            &mut sup,
            succeeded(),
            JobFinal::OffloadScan { cards: vec![card] },
        );

        assert_eq!(els.current.offload.cards.len(), 1);
        assert!(
            els.current.offload.file_durations.is_empty(),
            "scan must clear stale per-file durations"
        );
        assert_ne!(els.current.offload.durations_version, pre_version);
        assert!(
            sup.latest_job.contains_key(&JobKind::DurationProbe),
            "a non-empty scan must spawn the async duration probe"
        );
        sup.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    fn on_offload_scan_finished_empty_cards_spawns_nothing() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::OffloadScan, JobStatus::running("scan"));
        let mut sup = JobSupervisor::new();

        on_offload_scan_finished(
            &mut els,
            &mut sup,
            succeeded(),
            JobFinal::OffloadScan { cards: vec![] },
        );

        assert!(els.current.offload.cards.is_empty());
        assert!(
            !sup.latest_job.contains_key(&JobKind::DurationProbe),
            "an empty scan must not spawn a duration probe"
        );
    }

    #[test]
    fn on_duration_result_updates_both_maps_and_bumps_version() {
        let mut els = test_els(AppStateSnapshot::initial());
        let pre_version = els.current.offload.durations_version;
        let path = PathBuf::from("/media/card/clip.MP4");

        on_duration_result(&mut els, path.clone(), Some(12.5));

        assert_eq!(els.current.file_durations.get(&path), Some(&Some(12.5)));
        assert_eq!(
            els.current.offload.file_durations.get(&path),
            Some(&Some(12.5))
        );
        assert_ne!(els.current.offload.durations_version, pre_version);
    }

    #[test]
    fn on_duration_probe_finished_applies_outcome() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::DurationProbe, JobStatus::running("durations"));

        on_duration_probe_finished(&mut els, succeeded(), JobFinal::DurationsDone);

        assert_eq!(
            els.current.job(JobKind::DurationProbe).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_offload_copy_finished_success_records_handoff_once() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::OffloadCopy, JobStatus::running("copy"));
        els.current.offload.parent_folder = Some(PathBuf::from("/parent"));
        els.current.offload.parent_name = "2026-10-07".to_string();
        let pre_version = els.current.offload.last_offload_version;

        on_offload_copy_finished(
            &mut els,
            succeeded(),
            JobFinal::OffloadCopy {
                completed_devices: vec!["CAM-A".to_string()],
                failures: Vec::new(),
                warnings: Vec::new(),
            },
        );
        // Duplicate arrival of the same device name must not double-push.
        on_offload_copy_finished(
            &mut els,
            succeeded(),
            JobFinal::OffloadCopy {
                completed_devices: vec!["CAM-A".to_string()],
                failures: Vec::new(),
                warnings: Vec::new(),
            },
        );

        assert_eq!(els.current.offload.completed_devices, vec!["CAM-A"]);
        assert_eq!(
            els.current.offload.last_offload_parent,
            Some(PathBuf::from("/parent/2026-10-07"))
        );
        assert!(els.current.offload.last_offload_version > pre_version);
        assert_eq!(
            els.current.job(JobKind::OffloadCopy).phase(),
            JobPhase::Succeeded
        );
    }

    #[test]
    fn on_offload_copy_finished_empty_completion_never_yanks_converter() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::OffloadCopy, JobStatus::running("copy"));
        els.current.offload.parent_folder = Some(PathBuf::from("/parent"));

        on_offload_copy_finished(
            &mut els,
            succeeded(),
            JobFinal::OffloadCopy {
                completed_devices: vec![],
                failures: Vec::new(),
                warnings: Vec::new(),
            },
        );

        assert!(
            els.current.offload.last_offload_parent.is_none(),
            "a fully-failed/empty offload must not fire the converter handoff"
        );
    }

    #[test]
    fn on_offload_copy_finished_cancelled_sets_error_not_handoff() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::OffloadCopy, JobStatus::running("copy"));
        els.current.offload.parent_folder = Some(PathBuf::from("/parent"));

        on_offload_copy_finished(
            &mut els,
            JobOutcome::Cancelled { log: String::new() },
            JobFinal::OffloadCopy {
                completed_devices: vec!["CAM-A".to_string()],
                failures: Vec::new(),
                warnings: Vec::new(),
            },
        );

        assert!(els.current.offload.error.is_some());
        assert!(
            els.current.offload.last_offload_parent.is_none(),
            "a cancelled copy must not fire the converter handoff"
        );
        assert_eq!(
            els.current.job(JobKind::OffloadCopy).phase(),
            JobPhase::Cancelled
        );
    }

    #[test]
    fn on_group_clip_result_replaces_pending_and_ignores_out_of_range() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.decode.group_paths = vec![PathBuf::from("a"), PathBuf::from("b")];
        els.current.decode.group_results = vec![ClipDecodeState::Pending, ClipDecodeState::Pending];

        on_group_clip_result(&mut els, 1, Ok(Box::new(make_ltc_result())));
        assert!(matches!(
            els.current.decode.group_results[1],
            ClipDecodeState::Done(Ok(_))
        ));
        assert!(matches!(
            els.current.decode.group_results[0],
            ClipDecodeState::Pending
        ));

        // Out-of-range index: logged and dropped, never a panic.
        on_group_clip_result(&mut els, 5, Err("late result".to_string()));
    }

    #[test]
    fn on_group_decode_finished_applies_once_per_generation() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current
            .jobs
            .insert(JobKind::LtcGroupDecode, JobStatus::running("group"));
        els.current.decode.group_results = vec![
            ClipDecodeState::Done(Ok(Box::new(make_ltc_result()))),
            ClipDecodeState::Done(Err("clip2 failed".to_string())),
        ];
        els.current.decode.group_generation = 3;
        assert_eq!(els.last_auto_applied_group_ltc_gen, 0);

        on_group_decode_finished(&mut els, succeeded(), JobFinal::NoPayload);

        assert!(
            els.current.converter.settings.split_tracks
                && els.current.converter.settings.drop_ltc_track
                && els.current.converter.settings.set_start_from_ltc,
            "first finish must auto-apply the LTC-derived settings"
        );
        assert_eq!(els.last_auto_applied_group_ltc_gen, 3);
        assert_eq!(
            els.current.job(JobKind::LtcGroupDecode).phase(),
            JobPhase::Succeeded
        );

        // Same generation again → latch holds, settings survive a user un-tick.
        els.current.converter.settings.split_tracks = false;
        on_group_decode_finished(&mut els, succeeded(), JobFinal::NoPayload);
        assert!(!els.current.converter.settings.split_tracks);
    }

    #[test]
    fn seed_decode_state_from_probes_first_ok_wins() {
        let mut state = AppStateSnapshot::initial();
        let mut four_channel = two_channel_probe();
        four_channel.total_audio_channels = 4;

        seed_decode_state_from_probes(
            &mut state,
            &[Err("first failed".to_string()), Ok(four_channel)],
        );

        assert_eq!(
            state.decode.probe.map(|p| p.total_audio_channels),
            Some(4),
            "the first *successful* probe seeds the decode panel"
        );
        assert!(state.decode.error.is_none());
    }

    #[test]
    fn seed_decode_state_from_probes_seeds_absolute_stream_index() {
        let mut state = AppStateSnapshot::initial();
        // Container layout video=0, audio=1, audio=2 — the typical camera
        // clip. The first *audio* stream is at absolute index 1, so seeding
        // the audio-stream position (0) instead of its absolute index would
        // make the seeded LTC pair out of range for the guard.
        let probe = crate::ffprobe::VideoAudioProbe {
            total_audio_channels: 4,
            streams: vec![
                AudioStreamInfo {
                    stream_index: 1,
                    channels: 2,
                    codec_name: "pcm_s16le".into(),
                    sample_rate: 48000,
                },
                AudioStreamInfo {
                    stream_index: 2,
                    channels: 2,
                    codec_name: "pcm_s16le".into(),
                    sample_rate: 48000,
                },
            ],
            is_video_file: true,
        };

        seed_decode_state_from_probes(&mut state, &[Ok(probe)]);

        assert_eq!(
            state.decode.selected_stream, 1,
            "the seeded stream must be the first audio stream's absolute \
             ffprobe stream index, not the audio-stream position"
        );
        assert_eq!(state.decode.selected_channel, 0);
        assert!(state.decode.probe.is_some());
        assert!(state.decode.error.is_none());
    }

    #[test]
    fn seed_decode_state_from_probes_all_errors_surface_first_error() {
        let mut state = AppStateSnapshot::initial();
        seed_decode_state_from_probes(
            &mut state,
            &[Err("boom".to_string()), Err("second".to_string())],
        );
        assert!(state.decode.probe.is_none());
        assert!(state.decode.error.is_some());
    }

    #[test]
    fn reconcile_channel_map_to_probe_resizes_to_first_probe() {
        let mut state = AppStateSnapshot::initial();
        state.converter.settings.channel_map = ChannelMap::identity(8);
        state.converter.probes = vec![Some(two_channel_probe())];

        reconcile_channel_map_to_probe(&mut state);
        assert_eq!(state.converter.settings.channel_map.num_channels(), 2);

        // Zero-channel probe must not collapse the map.
        let mut zero = two_channel_probe();
        zero.total_audio_channels = 0;
        state.converter.probes = vec![Some(zero)];
        reconcile_channel_map_to_probe(&mut state);
        assert_eq!(state.converter.settings.channel_map.num_channels(), 2);

        // Equal width is a no-op.
        state.converter.probes = vec![Some(two_channel_probe())];
        reconcile_channel_map_to_probe(&mut state);
        assert_eq!(state.converter.settings.channel_map.num_channels(), 2);
    }

    #[test]
    fn sync_job_statuses_empty_supervisor_leaves_jobs_untouched() {
        let mut els = test_els(AppStateSnapshot::initial());
        let mut status = JobStatus::running("conversion");
        status.progress.phase = JobPhase::Failed;
        els.current.jobs.insert(JobKind::Conversion, status);

        sync_job_statuses(&mut els, &mut JobSupervisor::new());

        assert_eq!(
            els.current.job(JobKind::Conversion).phase(),
            JobPhase::Failed,
            "an idle supervisor must not clobber terminal phases"
        );
    }

    #[test]
    fn sync_job_statuses_publishes_running_snapshot_for_live_job() {
        let mut sup = JobSupervisor::new();
        let cancel = CancelToken::new();
        let parked = cancel.clone();
        spawn_job::<JobFinal, _>(
            &mut sup,
            job::JobSpec {
                kind: JobKind::DurationProbe,
                name: "parked durations",
                units: vec![],
            },
            move |_ctx| {
                while !parked.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(JobFinal::NoPayload)
            },
        );

        let mut els = test_els(AppStateSnapshot::initial());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            sync_job_statuses(&mut els, &mut sup);
            if els.current.jobs.contains_key(&JobKind::DurationProbe) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "live job must appear in the job-status map"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            els.current.job(JobKind::DurationProbe).phase(),
            JobPhase::Running
        );

        cancel.cancel();
        sup.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    fn publish_if_changed_stores_only_on_change() {
        let shared: Arc<ArcSwap<AppStateSnapshot>> =
            Arc::new(ArcSwap::from_pointee(AppStateSnapshot::initial()));
        let mut els = test_els(AppStateSnapshot::initial());

        publish_if_changed(&mut els, &shared);
        let first = els.last_published.clone().unwrap();
        assert!(Arc::ptr_eq(&shared.load_full(), &first));

        // Identical snapshot → no republish (same Arc stored).
        publish_if_changed(&mut els, &shared);
        assert!(
            Arc::ptr_eq(els.last_published.as_ref().unwrap(), &first),
            "idle publish must be skipped, not deep-cloned"
        );

        // Mutation → new Arc stored.
        els.current.is_playing = true;
        publish_if_changed(&mut els, &shared);
        assert!(shared.load().is_playing);
        assert!(!Arc::ptr_eq(els.last_published.as_ref().unwrap(), &first));
    }

    // ── handle_offload_command guard branches ─────────────────────────────

    #[test]
    fn offload_device_name_commands_update_card_by_index_and_mount() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.offload.cards = vec![
            sd_card("CAM-A", vec![offload_file("a.MP4", 10)]),
            sd_card("CAM-B", vec![offload_file("b.MP4", 20)]),
        ];
        let mut sup = JobSupervisor::new();

        handle_offload_command(
            crate::command::OffloadCommand::SetDeviceName(1, "renamed".to_string()),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards[1].device_name, "renamed");
        assert_eq!(
            els.current.offload.cards[1].name_source,
            crate::device_name::DeviceNameSource::Manual
        );
        // Out-of-range index is ignored, never a panic.
        handle_offload_command(
            crate::command::OffloadCommand::SetDeviceName(9, "ghost".to_string()),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards.len(), 2);

        handle_offload_command(
            crate::command::OffloadCommand::SetDeviceNameByMount(
                PathBuf::from("/media/card"),
                "by-mount".to_string(),
            ),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards[0].device_name, "by-mount");
    }

    #[test]
    fn offload_selection_commands_update_counts_and_bytes() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.offload.cards = vec![sd_card(
            "CAM-A",
            vec![offload_file("a.MP4", 10), offload_file("b.MP4", 30)],
        )];
        let mut sup = JobSupervisor::new();

        handle_offload_command(
            crate::command::OffloadCommand::SetFileSelected(0, 1, true),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards[0].selected_count, 1);
        assert_eq!(els.current.offload.cards[0].selected_bytes, 30);

        handle_offload_command(
            crate::command::OffloadCommand::SetAllFilesSelected(0, true),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards[0].selected_count, 2);
        assert_eq!(els.current.offload.cards[0].selected_bytes, 40);

        handle_offload_command(
            crate::command::OffloadCommand::SelectLatestDay(0),
            &mut els,
            &mut sup,
        );
        // No modified timestamps → default selection is empty.
        assert_eq!(els.current.offload.cards[0].selected_count, 0);

        // Out-of-range card/file indices are ignored, never a panic.
        handle_offload_command(
            crate::command::OffloadCommand::SetFileSelected(3, 0, true),
            &mut els,
            &mut sup,
        );
        handle_offload_command(
            crate::command::OffloadCommand::SetFileSelected(0, 9, true),
            &mut els,
            &mut sup,
        );
        assert_eq!(els.current.offload.cards[0].selected_count, 0);
    }

    fn failed_outcome(cause: job::JobFailureCause) -> job::JobOutcome {
        job::JobOutcome::Failed {
            error: "the error".into(),
            log: "the log".into(),
            cause,
        }
    }

    #[test]
    fn panic_outcome_raises_one_alert_per_job_kind() {
        let mut els = test_els(AppStateSnapshot::initial());
        let outcome = failed_outcome(job::JobFailureCause::Panic);
        note_job_failure(&mut els, JobKind::OffloadCopy, &outcome);
        note_job_failure(&mut els, JobKind::OffloadCopy, &outcome);
        note_job_failure(&mut els, JobKind::Conversion, &outcome);

        let alerts = els.alerts.alerts();
        assert_eq!(alerts.len(), 2);
        let copy = alerts
            .iter()
            .find(|a| {
                a.kind
                    == FaultKind::JobPanic {
                        job: JobKind::OffloadCopy,
                    }
            })
            .expect("JobPanic alert for OffloadCopy");
        assert_eq!(copy.occurrences, 2);
        assert_eq!(copy.detail, "the log");
        assert!(alerts.iter().any(|a| a.kind
            == FaultKind::JobPanic {
                job: JobKind::Conversion
            }));
    }

    #[test]
    fn worker_failure_raises_no_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        note_job_failure(
            &mut els,
            JobKind::OffloadCopy,
            &failed_outcome(job::JobFailureCause::Worker),
        );
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn invariant_failure_raises_job_invariant_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        note_job_failure(
            &mut els,
            JobKind::OffloadCopy,
            &failed_outcome(job::JobFailureCause::Invariant),
        );
        let alerts = els.alerts.alerts();
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].kind,
            FaultKind::JobInvariant {
                job: JobKind::OffloadCopy
            }
        );
        assert_eq!(alerts[0].detail, "the error");
    }

    #[test]
    fn payload_mismatch_raises_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        let mut sup = JobSupervisor::new();
        on_offload_scan_finished(
            &mut els,
            &mut sup,
            job::JobOutcome::Succeeded { log: String::new() },
            job::JobFinal::NoPayload,
        );
        let alerts = els.alerts.alerts();
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].kind,
            FaultKind::PayloadMismatch {
                job: JobKind::OffloadScan,
                stage: PayloadStage::Finished,
            }
        );
    }

    #[test]
    fn expected_payloads_raise_no_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        let mut sup = JobSupervisor::new();
        on_offload_scan_finished(
            &mut els,
            &mut sup,
            job::JobOutcome::Succeeded { log: String::new() },
            job::JobFinal::OffloadScan { cards: Vec::new() },
        );
        // A failed job's NoPayload is the documented shape, not a mismatch.
        on_session_preflight_finished(
            &mut els,
            failed_outcome(job::JobFailureCause::Worker),
            job::JobFinal::NoPayload,
        );
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn unhandled_job_item_raises_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        let mut sup = JobSupervisor::new();
        let id = job::JobId(7);
        sup.latest_job.insert(JobKind::LtcDecode, id);

        handle_job_event(
            &mut els,
            &mut sup,
            job::JobEvent::Item {
                job: id,
                kind: JobKind::LtcDecode,
                item: job::JobItem::DurationResult {
                    path: PathBuf::from("/x.wav"),
                    secs: None,
                },
            },
        );
        let alerts = els.alerts.alerts();
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].kind,
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode
            }
        );
    }

    #[test]
    fn dismiss_alert_removes_it_from_the_snapshot() {
        let mut els = test_els(AppStateSnapshot::initial());
        let id = raise_fault(
            &mut els,
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
        );
        raise_fault(
            &mut els,
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode,
            },
            "s".into(),
            "d".into(),
        );
        sync_alerts(&mut els);
        assert_eq!(els.current.alerts.len(), 2);

        handle_alert_command(crate::command::AlertCommand::Dismiss(id), &mut els);
        sync_alerts(&mut els);
        assert_eq!(els.current.alerts.len(), 1);
        assert_eq!(
            els.current.alerts[0].kind,
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode
            }
        );
        assert_eq!(els.alerts.alerts().len(), 1);

        // An unknown id dismisses nothing.
        handle_alert_command(crate::command::AlertCommand::Dismiss(id + 100), &mut els);
        assert_eq!(els.alerts.alerts().len(), 1);
    }

    /// A minimal well-formed report carrying `message`.
    fn plant_crash_report(dir: &Path, name: &str, message: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "LTC Timecode Generator crash report\nversion: 0.0.0\nbuild: debug\nos: test test\n\
                 time: 2026-12-27T10:00:00+00:00\nthread: main\nlocation: a.rs:1:2\n\
                 message: {message}\nbacktrace:\nframe 0\n"
            ),
        )
        .expect("plant crash report");
        path
    }

    #[test]
    fn raise_previous_crashes_lists_at_most_three_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut planted = Vec::new();
        for (i, message) in ["m0", "m1", "m2", "m3", "m4"].iter().enumerate() {
            planted.push(plant_crash_report(
                dir.path(),
                &format!("crash-20261227-10000{i}-1.txt"),
                message,
            ));
        }
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, Some(dir.path()));
        sync_alerts(&mut els);
        let kinds: Vec<FaultKind> = els.current.alerts.iter().map(|a| a.kind.clone()).collect();
        assert_eq!(
            kinds,
            (2..5)
                .rev()
                .map(|i| FaultKind::PreviousCrash {
                    path: planted[i].clone()
                })
                .collect::<Vec<_>>()
        );
        assert!(els
            .current
            .alerts
            .iter()
            .all(|a| a.detail.contains("message: m")));

        // No config directory → nothing is raised; an empty one neither.
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, None);
        assert!(els.alerts.is_empty());
        let empty = tempfile::tempdir().expect("tempdir");
        raise_previous_crashes(&mut els, Some(empty.path()));
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn raise_previous_crashes_reports_an_unreadable_file_as_detail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-bad.txt");
        std::fs::write(&path, "not a report").expect("plant");
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, Some(dir.path()));
        let kind = FaultKind::PreviousCrash { path: path.clone() };
        let alert = els
            .alerts
            .alerts()
            .iter()
            .find(|a| a.kind == kind)
            .expect("alert raised");
        assert_eq!(
            alert.detail,
            crate::crash_report::load_crash_report(&path)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn dismissing_a_previous_crash_alert_marks_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = plant_crash_report(dir.path(), "crash-a.txt", "m");
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, Some(dir.path()));
        let id = els.alerts.alerts()[0].id;
        let other = raise_fault(
            &mut els,
            FaultKind::UnhandledCommand {
                module: "converter",
            },
            "s".into(),
            "d".into(),
        );
        assert_eq!(els.alerts.alerts().len(), 2);

        handle_alert_command(crate::command::AlertCommand::Dismiss(id), &mut els);
        assert!(!path.exists());
        assert_eq!(
            crate::crash_report::pending_crash_reports(dir.path()),
            Vec::<PathBuf>::new()
        );
        // The other alert is untouched.
        assert_eq!(els.alerts.alerts()[0].id, other);
        handle_alert_command(crate::command::AlertCommand::Dismiss(other), &mut els);
    }

    #[test]
    fn dismissing_a_previous_crash_whose_file_is_gone_still_dismisses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = plant_crash_report(dir.path(), "crash-gone.txt", "m");
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, Some(dir.path()));
        std::fs::remove_file(&path).expect("remove");
        let id = els.alerts.alerts()[0].id;
        handle_alert_command(crate::command::AlertCommand::Dismiss(id), &mut els);
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn dismiss_all_marks_every_previous_crash_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = plant_crash_report(dir.path(), "crash-a.txt", "a");
        let b = plant_crash_report(dir.path(), "crash-b.txt", "b");
        let mut els = test_els(AppStateSnapshot::initial());
        raise_previous_crashes(&mut els, Some(dir.path()));
        assert_eq!(els.alerts.alerts().len(), 2);
        handle_alert_command(crate::command::AlertCommand::DismissAll, &mut els);
        assert!(!a.exists() && !b.exists());
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn dismiss_all_clears_every_alert() {
        let mut els = test_els(AppStateSnapshot::initial());
        raise_fault(
            &mut els,
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
        );
        raise_fault(
            &mut els,
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode,
            },
            "s".into(),
            "d".into(),
        );
        sync_alerts(&mut els);
        assert_eq!(els.current.alerts.len(), 2);

        handle_alert_command(crate::command::AlertCommand::DismissAll, &mut els);
        sync_alerts(&mut els);
        assert!(els.current.alerts.is_empty());
        assert!(els.alerts.is_empty());
    }

    #[test]
    fn raised_alert_detail_is_truncated_to_the_cap() {
        let mut els = test_els(AppStateSnapshot::initial());
        raise_fault(
            &mut els,
            FaultKind::UnhandledCommand {
                module: "converter",
            },
            "s".into(),
            "x".repeat(MAX_DETAIL_CHARS + 500),
        );
        let alerts = els.alerts.alerts();
        assert_eq!(alerts[0].detail.len(), MAX_DETAIL_CHARS);
    }

    #[test]
    fn offload_start_guard_rejects_no_cards_then_no_parent() {
        let mut els = test_els(AppStateSnapshot::initial());
        let mut sup = JobSupervisor::new();

        handle_offload_command(
            crate::command::OffloadCommand::StartOffload,
            &mut els,
            &mut sup,
        );
        assert_eq!(
            els.current.offload.plan_error,
            Some(crate::offload::OffloadPlanError::NoCards)
        );

        els.current.offload.cards = vec![sd_card("CAM-A", vec![offload_file("a.MP4", 10)])];
        handle_offload_command(
            crate::command::OffloadCommand::StartOffload,
            &mut els,
            &mut sup,
        );
        assert_eq!(
            els.current.offload.plan_error,
            Some(crate::offload::OffloadPlanError::NoParentFolder)
        );
        assert!(!sup.latest_job.contains_key(&JobKind::OffloadCopy));
    }

    #[test]
    fn offload_start_guard_rejects_no_files_selected() {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.offload.cards = vec![sd_card("CAM-A", vec![offload_file("a.MP4", 10)])];
        els.current.offload.parent_folder = Some(PathBuf::from("/parent"));
        let mut sup = JobSupervisor::new();

        handle_offload_command(
            crate::command::OffloadCommand::StartOffload,
            &mut els,
            &mut sup,
        );
        assert_eq!(
            els.current.offload.plan_error,
            Some(crate::offload::OffloadPlanError::NoFilesSelected)
        );
        assert!(!sup.latest_job.contains_key(&JobKind::OffloadCopy));
    }

    #[test]
    fn offload_scan_cards_ignores_duplicate_while_running() {
        let mut els = test_els(AppStateSnapshot::initial());
        let cancel = CancelToken::new();
        let parked = cancel.clone();
        els.scan_cards = Arc::new(move |_cancel, _progress| {
            while !parked.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(Vec::new())
        });
        let mut sup = JobSupervisor::new();

        handle_offload_command(
            crate::command::OffloadCommand::ScanCards,
            &mut els,
            &mut sup,
        );
        let first = *sup.latest_job.get(&JobKind::OffloadScan).unwrap();

        // While the first scan is still running, a duplicate must be ignored.
        handle_offload_command(
            crate::command::OffloadCommand::ScanCards,
            &mut els,
            &mut sup,
        );
        assert_eq!(
            *sup.latest_job.get(&JobKind::OffloadScan).unwrap(),
            first,
            "duplicate ScanCards while running must not spawn a second job"
        );

        cancel.cancel();
        sup.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    fn recompute_converter_derived_publishes_blockers_and_ready_state() {
        // No group → blocked.
        let mut state = AppStateSnapshot::initial();
        recompute_converter_derived(&mut state);
        assert!(state
            .converter
            .readiness
            .contains(&crate::converter::ConvertBlocker::NoRecording));
        assert!(
            state
                .converter
                .readiness
                .contains(&crate::converter::ConvertBlocker::NoOutputFolder),
            "empty output folder must block"
        );

        // Group + prefix + folder + ffmpeg caps → ready, no warnings.
        let mut state = AppStateSnapshot::initial();
        state.converter.groups.push(MatchedGroup {
            prefix: "T".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
            files: vec![PathBuf::from("/tmp/T_S01.wav")],
        });
        state.converter.selected_group_idx = Some(0);
        state.converter.settings.output_folder = PathBuf::from("/tmp/out");
        state.ffmpeg_caps = Some(probe_caps());
        recompute_converter_derived(&mut state);
        assert!(
            state.converter.readiness.is_empty(),
            "all blockers satisfied → readiness empty, got {:?}",
            state.converter.readiness
        );
    }

    // ── Recording sessions ───────────────────────────────────────────────

    fn session_test_els() -> EngineLoopState {
        let mut els = test_els(AppStateSnapshot::initial());
        els.sessions = config::load_sessions();
        els
    }

    #[test]
    fn session_create_records_transport_state_and_defaults_offload_parent() {
        let mut els = session_test_els();
        els.current.start_timecode = Timecode {
            hours: 2,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };
        els.current.fps_index = 0; // 24 fps

        handle_session_command(
            crate::command::SessionCommand::Create {
                name: "Forest Shoot".into(),
            },
            &AudioCore::new(),
            &mut els,
        );

        let view = els
            .current
            .session
            .as_ref()
            .expect("created session must be active");
        assert_eq!(view.name, "Forest Shoot");
        assert!(view.id.ends_with("-forest-shoot"), "id must slug the name");
        assert_eq!(
            view.continue_gap_seconds,
            config::DEFAULT_CONTINUE_GAP_SECONDS
        );
        // Created from the current transport state: last emitted starts at
        // the start TC, so the continue preview is start TC + default gap.
        let preview = config::SessionRecord::new(
            String::new(),
            String::new(),
            String::new(),
            els.current.fps(),
            els.current.drop_frame(),
            els.current.start_timecode,
        )
        .continue_timecode();
        assert_eq!(view.continue_timecode, preview);
        // Offload destination default follows the session id.
        assert_eq!(els.current.offload.parent_name, view.id);
        // Persisted to disk and listed.
        assert!(els
            .current
            .available_sessions
            .iter()
            .any(|s| s.id == view.id));
        let on_disk = config::load_sessions();
        assert!(on_disk.iter().any(|r| r.id == view.id));
    }

    #[test]
    fn session_create_ignores_empty_name() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Create { name: "   ".into() },
            &AudioCore::new(),
            &mut els,
        );
        assert!(els.current.session.is_none());
        assert!(els.current.available_sessions.is_empty());
    }

    #[test]
    fn session_load_resumes_at_last_emitted_plus_gap_and_applies_fps() {
        let mut els = session_test_els();
        // Persist a session with 24 fps and an emitted TC of 02:00:00:00.
        let mut rec = config::SessionRecord::new(
            "2026-11-05-day1".into(),
            "Day 1".into(),
            "2026-11-05".into(),
            24.0,
            false,
            Timecode {
                hours: 1,
                minutes: 0,
                seconds: 0,
                frames: 0,
            },
        );
        rec.last_emitted_timecode = Timecode {
            hours: 2,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };
        config::save_session(&rec).expect("seed session file");
        els.sessions = vec![rec];
        els.current.fps_index = 1; // 25 fps — must be overwritten by the load

        handle_session_command(
            crate::command::SessionCommand::Load {
                id: "2026-11-05-day1".into(),
            },
            &AudioCore::new(),
            &mut els,
        );

        assert_eq!(els.current.fps_index, 0, "session fps (24) must be applied");
        let expected = Timecode {
            hours: 2,
            minutes: 1,
            seconds: 0,
            frames: 0,
        };
        assert_eq!(
            els.current.start_timecode, expected,
            "resume = last emitted + 60 s"
        );
        assert_eq!(
            els.current.current_timecode, expected,
            "position follows start"
        );
        assert!(!els.current.is_playing);
        assert_eq!(
            els.current
                .session
                .as_ref()
                .expect("active")
                .continue_timecode,
            expected
        );
        assert_eq!(els.current.offload.parent_name, "2026-11-05-day1");
    }

    #[test]
    fn session_load_unknown_id_is_ignored() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Load { id: "nope".into() },
            &AudioCore::new(),
            &mut els,
        );
        assert!(els.current.session.is_none());
    }

    #[test]
    fn session_close_deactivates_and_restores_offload_default() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Create {
                name: "Temp".into(),
            },
            &AudioCore::new(),
            &mut els,
        );
        assert!(els.current.session.is_some());

        handle_session_command(
            crate::command::SessionCommand::Close,
            &AudioCore::new(),
            &mut els,
        );

        assert!(els.current.session.is_none());
        assert_eq!(
            els.current.offload.parent_name,
            crate::offload::default_parent_name()
        );
    }

    #[test]
    fn session_stop_ltc_persists_last_emitted() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Create { name: "Rec".into() },
            &AudioCore::new(),
            &mut els,
        );
        // Simulate playback having advanced the position.
        els.current.is_playing = true;
        els.current.current_timecode = Timecode {
            hours: 3,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };

        process_command(
            GuiCommand::StopLtc,
            &AudioCore::new(),
            false,
            &event_tx_unused(),
            &mut els,
            &mut JobSupervisor::new(),
        );

        assert!(!els.current.is_playing);
        let rec = &els.active_session.as_ref().expect("still active");
        assert_eq!(
            rec.last_emitted_timecode,
            Timecode {
                hours: 3,
                minutes: 0,
                seconds: 0,
                frames: 0
            },
            "stop must stamp the last-emitted TC"
        );
        let on_disk = config::load_sessions();
        assert_eq!(
            on_disk
                .iter()
                .find(|r| r.id == rec.id)
                .map(|r| r.last_emitted_timecode),
            Some(Timecode {
                hours: 3,
                minutes: 0,
                seconds: 0,
                frames: 0
            }),
            "last-emitted stamp must reach the session file"
        );
    }

    #[test]
    fn session_periodic_persist_is_tick_counter_driven() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Create {
                name: "Tick".into(),
            },
            &AudioCore::new(),
            &mut els,
        );
        els.session_persist_every_ticks = 3;
        els.current.is_playing = true;
        els.current.current_timecode = Timecode {
            hours: 5,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };

        maybe_persist_session_progress(&mut els);
        maybe_persist_session_progress(&mut els);
        assert_eq!(
            els.active_session.as_ref().unwrap().last_emitted_timecode,
            els.current.start_timecode,
            "below the tick threshold nothing is persisted yet"
        );
        maybe_persist_session_progress(&mut els);
        assert_eq!(
            els.active_session.as_ref().unwrap().last_emitted_timecode,
            Timecode {
                hours: 5,
                minutes: 0,
                seconds: 0,
                frames: 0
            },
            "reaching the tick threshold stamps the emitted TC"
        );
        assert_eq!(
            els.session_progress_ticks, 0,
            "counter resets after persist"
        );
    }

    #[test]
    fn session_gap_change_updates_preview_and_file() {
        let mut els = session_test_els();
        handle_session_command(
            crate::command::SessionCommand::Create { name: "Gap".into() },
            &AudioCore::new(),
            &mut els,
        );
        handle_session_command(
            crate::command::SessionCommand::SetContinueGapSeconds(120),
            &AudioCore::new(),
            &mut els,
        );
        assert_eq!(
            els.current.session.as_ref().unwrap().continue_gap_seconds,
            120
        );
        let id = els.current.session.as_ref().unwrap().id.clone();
        let on_disk = config::load_sessions();
        assert_eq!(
            on_disk
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.continue_gap_seconds)
                .expect("session file present"),
            120,
            "gap change must reach the session file"
        );
        // Oversized gaps clamp to the documented maximum.
        handle_session_command(
            crate::command::SessionCommand::SetContinueGapSeconds(u64::MAX),
            &AudioCore::new(),
            &mut els,
        );
        assert_eq!(
            els.current.session.as_ref().unwrap().continue_gap_seconds,
            config::MAX_CONTINUE_GAP_SECONDS
        );
    }

    // ── Per-file convert selection ───────────────────────────────────────

    fn els_with_audio_group() -> EngineLoopState {
        let mut els = test_els(AppStateSnapshot::initial());
        els.current.converter.selected_group_idx = Some(0);
        els.current.converter.groups.push(MatchedGroup {
            prefix: "T".into(),
            rel_dir: String::new(),
            recording_type: crate::converter::RecordingType::MultiTrackAudio,
            files: vec![
                PathBuf::from("/tmp/T_S01.wav"),
                PathBuf::from("/tmp/T_S02.wav"),
                PathBuf::from("/tmp/T_S03.wav"),
            ],
        });
        els
    }

    #[test]
    fn file_selection_default_is_all_files() {
        let els = els_with_audio_group();
        assert_eq!(selected_group_file_indices(&els.current), vec![0, 1, 2]);
        let settings = assemble_converter_settings(&els.current).expect("assembles");
        assert_eq!(settings.input_files.len(), 3);
    }

    #[test]
    fn file_selection_deselect_excludes_file_from_assembled_settings() {
        let mut els = els_with_audio_group();
        handle_converter_command(
            ConverterCommand::SetFileSelected {
                group: 0,
                path: PathBuf::from("/tmp/T_S02.wav"),
                selected: false,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );

        assert_eq!(selected_group_file_indices(&els.current), vec![0, 2]);
        let settings = assemble_converter_settings(&els.current).expect("assembles");
        assert_eq!(
            settings.input_files,
            vec![
                PathBuf::from("/tmp/T_S01.wav"),
                PathBuf::from("/tmp/T_S03.wav"),
            ],
            "deselected file must not flow into the conversion input"
        );
        assert_eq!(settings.trim_offsets_secs.len(), 2);
        // Channel map repaired to the subset dimension.
        assert_eq!(settings.channel_map.num_channels(), 2);
    }

    #[test]
    fn file_selection_empty_selection_raises_no_files_selected_blocker() {
        let mut els = els_with_audio_group();
        handle_converter_command(
            ConverterCommand::SetAllGroupFiles {
                group: 0,
                selected: false,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );

        assert!(selected_group_file_indices(&els.current).is_empty());
        assert!(
            els.current
                .converter
                .readiness
                .iter()
                .any(|b| matches!(b, crate::converter::ConvertBlocker::NoFilesSelected)),
            "all-deselected must engage the NoFilesSelected blocker"
        );
    }

    #[test]
    fn file_selection_select_all_restores_default() {
        let mut els = els_with_audio_group();
        handle_converter_command(
            ConverterCommand::SetAllGroupFiles {
                group: 0,
                selected: false,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );
        handle_converter_command(
            ConverterCommand::SetAllGroupFiles {
                group: 0,
                selected: true,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );

        assert_eq!(selected_group_file_indices(&els.current), vec![0, 1, 2]);
        assert!(!els
            .current
            .converter
            .readiness
            .iter()
            .any(|b| matches!(b, crate::converter::ConvertBlocker::NoFilesSelected)));
    }

    #[test]
    fn file_selection_is_reset_by_recording_selection() {
        let mut els = els_with_audio_group();
        handle_converter_command(
            ConverterCommand::SetAllGroupFiles {
                group: 0,
                selected: false,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );
        apply_recording_selection(&mut els, &mut JobSupervisor::new(), 0);
        assert!(
            els.current.converter.group_file_selection.is_empty(),
            "recording selection resets to all-selected"
        );
        assert_eq!(selected_group_file_indices(&els.current), vec![0, 1, 2]);
    }

    #[test]
    fn file_selection_for_other_group_is_ignored() {
        let mut els = els_with_audio_group();
        handle_converter_command(
            ConverterCommand::SetFileSelected {
                group: 3,
                path: PathBuf::from("/tmp/T_S01.wav"),
                selected: false,
            },
            &mut els,
            &mut JobSupervisor::new(),
        );
        assert!(
            els.current.converter.group_file_selection.is_empty(),
            "commands for non-selected groups must not create selection state"
        );
    }

    #[test]
    fn sanitize_folder_component_table() {
        use crate::offload::sanitize_folder_component;

        // Empty / whitespace / dots → None
        assert_eq!(sanitize_folder_component(""), None);
        assert_eq!(sanitize_folder_component("   "), None);
        assert_eq!(sanitize_folder_component("."), None);
        assert_eq!(sanitize_folder_component(".."), None);
        assert_eq!(sanitize_folder_component("  ..  "), None);

        // Trimmed plain names pass through
        assert_eq!(
            sanitize_folder_component("  CAM_A  "),
            Some("CAM_A".to_string())
        );
        assert_eq!(
            sanitize_folder_component("2026-12-27"),
            Some("2026-12-27".to_string())
        );

        // Path separators and control characters become '_'
        assert_eq!(sanitize_folder_component("../x"), Some(".._x".to_string()));
        assert_eq!(
            sanitize_folder_component("a/b\\c\0d"),
            Some("a_b_c_d".to_string())
        );

        // Windows-reserved names get '_' suffix (case-insensitive, with or without extension)
        assert_eq!(sanitize_folder_component("CON"), Some("CON_".to_string()));
        assert_eq!(sanitize_folder_component("nul"), Some("nul_".to_string()));
        assert_eq!(sanitize_folder_component("com1"), Some("com1_".to_string()));
        assert_eq!(
            sanitize_folder_component("LPT9.txt"),
            Some("LPT9_.txt".to_string())
        );
        assert_eq!(
            sanitize_folder_component("prn.foo.bar"),
            Some("prn_.foo.bar".to_string())
        );
        assert_eq!(sanitize_folder_component("COM0"), Some("COM0".to_string()));

        // Capped at 80 chars on a char boundary
        let long = "é".repeat(100);
        let sanitized = sanitize_folder_component(&long).unwrap();
        assert_eq!(sanitized.chars().count(), 80);
    }

    #[test]
    fn set_device_name_rejects_path_components() {
        let mut els = EngineLoopState::new(AppStateSnapshot::initial());
        let mut supervisor = JobSupervisor::new();
        els.current.offload.cards.push(crate::offload::SdCardInfo {
            mount: PathBuf::from("/mnt/card"),
            volume_label: "CARD".to_string(),
            device_name: "CARD".to_string(),
            name_source: crate::offload::DeviceNameSource::VolumeLabel,
            media_file_count: 0,
            total_bytes: 0,
            files: Vec::new(),
            selected: Vec::new(),
            selected_count: 0,
            selected_bytes: 0,
            issues: Vec::new(),
            volume_dirty: None,
            identity: None,
        });

        handle_offload_command(
            crate::command::OffloadCommand::SetDeviceNameByMount(
                PathBuf::from("/mnt/card"),
                "../x".to_string(),
            ),
            &mut els,
            &mut supervisor,
        );
        let stored = els.current.offload.cards[0].device_name.clone();
        assert!(
            !stored.contains('/') && !stored.contains('\\'),
            "stored device name must be a single path component, got: {stored:?}"
        );

        // Rejecting empty / ".." keeps the previous valid name
        handle_offload_command(
            crate::command::OffloadCommand::SetDeviceNameByMount(
                PathBuf::from("/mnt/card"),
                "..".to_string(),
            ),
            &mut els,
            &mut supervisor,
        );
        assert_eq!(els.current.offload.cards[0].device_name, *stored);
    }
}
