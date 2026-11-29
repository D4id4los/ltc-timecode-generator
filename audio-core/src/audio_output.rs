use crate::ltc_encoder::{self, generate_ltc_frame_stereo, increment_timecode};
use crate::{AudioDeviceInfo, AudioEvent, AudioStreamKind, ChannelSel, Timecode};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use keepawake::{Builder as WakeBuilder, KeepAwake};
use log::{error, info, warn};
use ringbuf::traits::{Consumer as _, Producer as _, Split as _};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ── Ring buffer capacities ─────────────────────────────────────────────────

const LTC_RING_CAPACITY: usize = 262_144; // 128K stereo samples (~2.7s at 48kHz, ~8s at 16kHz)
const BEEP_RING_CAPACITY: usize = 32_768; // 32K stereo samples (~0.34s at 48kHz, ~1s at 16kHz)

// ── Internal state structs ─────────────────────────────────────────────────

struct LtcStreamState {
    running: bool,
    tc: Timecode,
    fps: f64,
    drop_frame: bool,
    ltc_channel: ChannelSel,
    ltc_volume: f32,
    sample_rate: u32,
    last_level: (f32, f32),
    frame_duration: Duration,
    next_frame_time: Instant,
    stop_signal: Arc<AtomicBool>,
    scheduler_thread: Option<JoinHandle<()>>,
    exact_samples_per_frame: f64,
    base_samples: usize,
    samples_accumulator: f64,
}

struct AudioOutputState {
    ltc_producer: Arc<Mutex<HeapProd<f32>>>,
    ltc_unit: StreamUnit,
    ltc: Arc<Mutex<LtcStreamState>>,
    /// The shared beep ring's producer. Its consumer is **always** attached
    /// to the LTC stream's callback in every mode (F2); in dedicated mode
    /// the ring simply stays empty so the consumer pops zeros.
    ltc_beep_producer: Arc<Mutex<HeapProd<f32>>>,
    /// Where `play_beep` routes (F2). `Shared` = the shared ring above,
    /// `Dedicated` = the beep unit's own ring, `Unavailable` = the dedicated
    /// open failed and no fallback is allowed (SD4).
    beep: BeepOutput,
}

/// One open output stream plus the shared flags/counters its callback and
/// the scheduler/watchdog code read.
pub(crate) struct StreamUnit {
    stream: Box<dyn OutputStream + Send>,
    streaming: Arc<AtomicBool>,
    underrun_count: Arc<AtomicU64>,
    callback_counter: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
    /// The rate the device actually opened at (beep synthesis uses this, F4).
    actual_rate: u32,
    /// Sample-format display name of the opened stream ("" in fakes).
    format_name: String,
}

impl StreamUnit {
    fn play(&self) -> Result<(), String> {
        self.stream.play()
    }
}

/// Playable stream handle, abstracted so device-free tests can inject fakes
/// (a `cpal::Stream` cannot be constructed without a device).
trait OutputStream: Send {
    fn play(&self) -> Result<(), String>;
}

struct CpalStream(cpal::Stream);

impl OutputStream for CpalStream {
    fn play(&self) -> Result<(), String> {
        self.0
            .play()
            .map_err(|e| format!("Failed to play audio output stream: {}", e))
    }
}

/// Beep output routing inside [`AudioOutputState`] (F2).
enum BeepOutput {
    /// Beep rides the LTC stream's shared ring (SD1 default; today's
    /// behaviour byte-for-byte).
    Shared,
    /// Dedicated beep stream with its own ring.
    Dedicated(BeepUnit),
    /// Dedicated open failed; clap has no beep (SD4 — no silent fallback).
    Unavailable(String),
}

struct BeepUnit {
    unit: StreamUnit,
    producer: Arc<Mutex<HeapProd<f32>>>,
}

/// Typed state the engine reads after init (SD4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeepOutputState {
    /// Beep rides the LTC stream.
    SharedWithLtc,
    /// Dedicated beep stream open, running at the device's actual rate.
    Dedicated { actual_rate: u32 },
    /// Dedicated open failed; carries the stored open error (display-bound
    /// string per the error-handling policy R3).
    Unavailable(String),
}

/// Pure routing decision for `play_beep`/`init_outputs` (F2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BeepRoute {
    Shared,
    Dedicated,
}

fn beep_route(beep_device: Option<&str>, ltc_device: &str) -> BeepRoute {
    match beep_device {
        Some(id) if !id.is_empty() && id != ltc_device => BeepRoute::Dedicated,
        _ => BeepRoute::Shared,
    }
}

/// Tauri-free, Send+Sync audio core. Held by each Tauri frontend crate as
/// managed state; the `#[tauri::command]` wrappers just forward into here.
pub struct AudioCore {
    audio: Mutex<Option<AudioOutputState>>,
    sample_format_name: Mutex<String>,
    events: Arc<Mutex<Vec<AudioEvent>>>,
    wake_lock: Mutex<Option<KeepAwake>>,
}

impl AudioCore {
    pub fn new() -> Self {
        Self {
            audio: Mutex::new(None),
            sample_format_name: Mutex::new(String::new()),
            events: Arc::new(Mutex::new(Vec::new())),
            wake_lock: Mutex::new(None),
        }
    }

    pub fn drain_events(&self) -> Vec<AudioEvent> {
        self.events
            .lock()
            .map(|mut e| e.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn sample_format_name(&self) -> String {
        self.sample_format_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn init_output(
        &self,
        device_id: &str,
        sample_rate: u32,
        buffer_size: u32,
    ) -> Result<u32, String> {
        self.init_outputs(device_id, None, sample_rate, buffer_size)
    }

    /// Open one or two output streams: the LTC stream always, plus a
    /// dedicated beep stream when `beep_device` is `Some(id)` distinct from
    /// `ltc_device` (F2). Returns the LTC stream's actual rate. A dedicated
    /// beep-open failure never fails the call — the LTC unit stays up and
    /// `beep_status()` reports `Unavailable` (SD4, no fallback).
    pub fn init_outputs(
        &self,
        ltc_device: &str,
        beep_device: Option<&str>,
        sample_rate: u32,
        buffer_size: u32,
    ) -> Result<u32, String> {
        self.init_outputs_with(
            ltc_device,
            beep_device,
            sample_rate,
            buffer_size,
            &CpalUnitBuilder,
        )
    }

    /// Builder-injected variant of [`AudioCore::init_outputs`] (device-free
    /// tests inject a fake [`UnitBuilder`]).
    fn init_outputs_with(
        &self,
        ltc_device: &str,
        beep_device: Option<&str>,
        sample_rate: u32,
        buffer_size: u32,
        builder: &dyn UnitBuilder,
    ) -> Result<u32, String> {
        let ltc_rb = HeapRb::<f32>::new(LTC_RING_CAPACITY);
        let (ltc_producer, ltc_consumer) = ltc_rb.split();

        // The shared beep ring is allocated in every mode; its consumer is
        // permanently attached to the LTC stream's callback (F2). In
        // dedicated mode nothing pushes into it and the consumer pops zeros.
        let beep_rb = HeapRb::<f32>::new(BEEP_RING_CAPACITY);
        let (ltc_beep_producer, ltc_beep_consumer) = beep_rb.split();

        let ltc = Arc::new(Mutex::new(LtcStreamState {
            running: false,
            tc: Timecode {
                hours: 0,
                minutes: 0,
                seconds: 0,
                frames: 0,
            },
            fps: 25.0,
            drop_frame: false,
            ltc_channel: ChannelSel::Both,
            ltc_volume: 0.25,
            sample_rate,
            last_level: (1.0, 1.0),
            frame_duration: Duration::from_millis(40),
            next_frame_time: Instant::now(),
            stop_signal: Arc::new(AtomicBool::new(false)),
            scheduler_thread: None,
            exact_samples_per_frame: 0.0,
            base_samples: 0,
            samples_accumulator: 0.0,
        }));

        let ltc_unit = builder.open_unit(OpenUnitRequest {
            device_id: ltc_device.to_string(),
            sample_rate,
            buffer_size,
            kind: AudioStreamKind::Ltc,
            role: StreamRole::Both {
                ltc_consumer,
                beep_consumer: ltc_beep_consumer,
            },
            events: self.events.clone(),
        })?;
        let ltc_actual_rate = ltc_unit.actual_rate;
        let fmt_name = ltc_unit.format_name.clone();
        {
            let mut ltc_state = ltc
                .lock()
                .map_err(|e| format!("LTC state lock error: {}", e))?;
            ltc_state.sample_rate = ltc_actual_rate;
        }

        let (beep, _fallback_rate) = if beep_route(beep_device, ltc_device) == BeepRoute::Dedicated
        {
            let beep_device_id = beep_device.unwrap_or_default();
            let beep_rb = HeapRb::<f32>::new(BEEP_RING_CAPACITY);
            let (beep_producer, beep_consumer) = beep_rb.split();
            match builder.open_unit(OpenUnitRequest {
                device_id: beep_device_id.to_string(),
                sample_rate,
                buffer_size,
                kind: AudioStreamKind::Beep,
                role: StreamRole::BeepOnly { beep_consumer },
                events: self.events.clone(),
            }) {
                Ok(unit) => {
                    let rate = unit.actual_rate;
                    (
                        BeepOutput::Dedicated(BeepUnit {
                            unit,
                            producer: Arc::new(Mutex::new(beep_producer)),
                        }),
                        rate,
                    )
                }
                Err(e) => {
                    // SD4: keep the LTC unit, store the error, no fallback.
                    warn!(
                        "Dedicated beep stream failed to open on '{}': {} (clap has no beep; no fallback)",
                        beep_device_id, e
                    );
                    (BeepOutput::Unavailable(e), ltc_unit.actual_rate)
                }
            }
        } else {
            (BeepOutput::Shared, ltc_unit.actual_rate)
        };

        let mut audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        *audio = Some(AudioOutputState {
            ltc_producer: Arc::new(Mutex::new(ltc_producer)),
            ltc_unit,
            ltc,
            ltc_beep_producer: Arc::new(Mutex::new(ltc_beep_producer)),
            beep,
        });

        if let Ok(mut fmt) = self.sample_format_name.lock() {
            *fmt = fmt_name;
        }

        Ok(ltc_actual_rate)
    }

    /// Typed beep-output state (SD4). `Unavailable` carries the stored
    /// open error; no audio at all reports shared (the engine gates on its
    /// own `audio_initialized` before consulting this).
    pub fn beep_status(&self) -> BeepOutputState {
        let audio = self.audio.lock().ok();
        match audio.as_deref().and_then(|a| a.as_ref()) {
            None => BeepOutputState::SharedWithLtc,
            Some(out) => match &out.beep {
                BeepOutput::Shared => BeepOutputState::SharedWithLtc,
                BeepOutput::Dedicated(u) => BeepOutputState::Dedicated {
                    actual_rate: u.unit.actual_rate,
                },
                BeepOutput::Unavailable(e) => BeepOutputState::Unavailable(e.clone()),
            },
        }
    }

    /// Open/replace the dedicated beep unit (shared→dedicated and
    /// dedicated→dedicated switches; beep recovery). Never touches the LTC
    /// unit (SD3/F2).
    pub fn init_beep_stream(
        &self,
        device_id: &str,
        sample_rate: u32,
        buffer_size: u32,
    ) -> Result<u32, String> {
        self.init_beep_stream_with(device_id, sample_rate, buffer_size, &CpalUnitBuilder)
    }

    fn init_beep_stream_with(
        &self,
        device_id: &str,
        sample_rate: u32,
        buffer_size: u32,
        builder: &dyn UnitBuilder,
    ) -> Result<u32, String> {
        let beep_rb = HeapRb::<f32>::new(BEEP_RING_CAPACITY);
        let (beep_producer, beep_consumer) = beep_rb.split();
        let unit = builder.open_unit(OpenUnitRequest {
            device_id: device_id.to_string(),
            sample_rate,
            buffer_size,
            kind: AudioStreamKind::Beep,
            role: StreamRole::BeepOnly { beep_consumer },
            events: self.events.clone(),
        })?;
        let rate = unit.actual_rate;
        let mut audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        if let Some(out) = audio.as_mut() {
            // Replacing an existing dedicated unit drops its stream
            // (truncating an in-flight beep tail — accepted F2 semantics).
            out.beep = BeepOutput::Dedicated(BeepUnit {
                unit,
                producer: Arc::new(Mutex::new(beep_producer)),
            });
        }
        Ok(rate)
    }

    /// Drop the dedicated beep unit and route the beep back into the shared
    /// ring (dedicated→shared switch; teardown before beep recovery). The
    /// LTC stream keeps running and playing (SD3/F2). An in-flight beep in
    /// the dedicated ring is truncated with the stream (F2 semantics).
    pub fn close_beep_stream(&self) {
        let mut audio = match self.audio.lock() {
            Ok(a) => a,
            Err(e) => {
                warn!("close_beep_stream: audio mutex poisoned: {}", e);
                return;
            }
        };
        if let Some(out) = audio.as_mut() {
            if matches!(out.beep, BeepOutput::Dedicated(_)) {
                out.beep = BeepOutput::Shared;
                info!("Dedicated beep stream closed — beep routed back to the LTC stream");
            }
        }
    }

    pub fn start_ltc(
        &self,
        tc: Timecode,
        fps: f64,
        drop_frame: bool,
        ltc_channel: ChannelSel,
        ltc_volume: f32,
    ) -> Result<(), String> {
        let audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        let output = audio
            .as_ref()
            .ok_or_else(|| "Audio not initialized".to_string())?;

        let mut ltc = output
            .ltc
            .lock()
            .map_err(|e| format!("LTC state lock error: {}", e))?;

        let frame_duration_ns = (1.0 / fps * 1_000_000_000.0) as u64;
        let frame_duration = Duration::from_nanos(frame_duration_ns);
        let exact_samples_per_frame = ltc.sample_rate as f64 / fps;
        let base_samples = exact_samples_per_frame.floor() as usize;
        *ltc = LtcStreamState {
            running: true,
            tc,
            fps,
            drop_frame,
            ltc_channel,
            ltc_volume,
            sample_rate: ltc.sample_rate,
            last_level: (1.0, 1.0),
            frame_duration,
            next_frame_time: Instant::now(),
            stop_signal: Arc::new(AtomicBool::new(false)),
            scheduler_thread: None,
            exact_samples_per_frame,
            base_samples,
            samples_accumulator: 0.0_f64,
        };

        // Prefill with base_samples (accumulator starts at 0, so no extra yet)
        let prefill_count = 5;
        let prefill_total = base_samples;
        let prefill_spb = prefill_total as f32 / 80.0;
        let mut frame_buf = vec![0.0f32; prefill_total * 2];
        let mut prefill_tc = tc;
        let mut prefill_level = (1.0f32, 1.0f32);
        {
            let mut producer = output
                .ltc_producer
                .lock()
                .map_err(|e| format!("Producer lock error: {}", e))?;
            // Transmission lead-in: one frame's worth of alternating clock
            // bits (no sync word, no timecode — tc is not incremented) so the
            // recorder's input settling window doesn't swallow the first real
            // frame. Sized through the accumulator like a real frame.
            let (lead_in_samples, lead_in_spb, lead_in_acc) =
                crate::compute_frame_sample_count(exact_samples_per_frame, base_samples, 0.0_f64);
            frame_buf.fill(0.0);
            crate::generate_ltc_lead_in_stereo(
                crate::ltc_encoder::LeadInParams {
                    total_samples: lead_in_samples,
                    samples_per_bit: lead_in_spb,
                    volume: ltc_volume,
                    channel: ltc_channel,
                },
                &mut prefill_level,
                &mut frame_buf[..lead_in_samples * 2],
            );
            let pushed = producer.push_slice(&frame_buf[..lead_in_samples * 2]);
            if pushed < lead_in_samples * 2 {
                warn!(
                    "LTC start: ring buffer full during lead-in prefill, dropped {} samples",
                    lead_in_samples * 2 - pushed
                );
            }
            let _ = lead_in_acc;
            for _ in 0..prefill_count {
                frame_buf.fill(0.0);
                generate_ltc_frame_stereo(
                    crate::ltc_encoder::LtcFrameParams {
                        tc: &prefill_tc,
                        drop_frame,
                        total_samples: prefill_total,
                        samples_per_bit: prefill_spb,
                        volume: ltc_volume,
                        channel: ltc_channel,
                    },
                    &mut prefill_level,
                    &mut frame_buf[..prefill_total * 2],
                );
                let pushed = producer.push_slice(&frame_buf[..prefill_total * 2]);
                if pushed < prefill_total * 2 {
                    warn!(
                        "LTC start: ring buffer full during prefill, dropped {} samples",
                        prefill_total * 2 - pushed
                    );
                }
                prefill_tc = increment_timecode(&prefill_tc, fps, drop_frame);
            }
        }
        ltc.tc = prefill_tc;
        ltc.last_level = prefill_level;

        // Start playback after prefill so the ring buffer is not empty
        if !output.ltc_unit.playing.load(Ordering::Relaxed) {
            output.ltc_unit.play()?;
            output.ltc_unit.playing.store(true, Ordering::Relaxed);
        }

        output.ltc_unit.streaming.store(true, Ordering::Relaxed);

        let stop_signal = ltc.stop_signal.clone();
        let ltc_producer = output.ltc_producer.clone();
        let ltc_clone = output.ltc.clone();
        let underrun_count = output.ltc_unit.underrun_count.clone();
        let callback_counter = output.ltc_unit.callback_counter.clone();
        let events_for_scheduler = self.events.clone();

        let handle = std::thread::Builder::new()
            .name("ltc-scheduler".into())
            .spawn(move || {
                ltc_scheduler_thread(
                    ltc_producer,
                    ltc_clone,
                    stop_signal,
                    underrun_count,
                    callback_counter,
                    events_for_scheduler,
                )
            })
            .map_err(|e| format!("Failed to spawn LTC scheduler thread: {}", e))?;

        info!(
            "LTC scheduler thread spawned (tc={:?}, fps={}, drop_frame={})",
            tc, fps, drop_frame
        );
        ltc.scheduler_thread = Some(handle);

        // Acquire system wake lock to prevent sleep while LTC is streaming
        if let Ok(mut wl) = self.wake_lock.lock() {
            if wl.is_none() {
                *wl = WakeBuilder::default()
                    .display(true)
                    .idle(true)
                    .reason("LTC timecode generation")
                    .app_name("LTC Timecode Generator")
                    .app_reverse_domain("at.agere.ltc-timecode-generator")
                    .create()
                    .ok();
                if wl.is_some() {
                    info!("System wake lock acquired (display+idle)");
                } else {
                    warn!("Failed to acquire system wake lock (D-Bus/systemd not available?)");
                }
            }
        }

        Ok(())
    }

    pub fn stop_ltc(&self) -> Result<(), String> {
        let audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        if let Some(ref output) = *audio {
            output.ltc_unit.streaming.store(false, Ordering::Relaxed);
            let mut ltc = output
                .ltc
                .lock()
                .map_err(|e| format!("LTC state lock error: {}", e))?;
            ltc.running = false;
            ltc.stop_signal.store(true, Ordering::Relaxed);
            if let Some(handle) = ltc.scheduler_thread.take() {
                if let Err(e) = handle.join() {
                    warn!("LTC scheduler thread panicked on stop: {:?}", e);
                }
            }
        }
        drop(audio);
        // Release system wake lock
        if let Ok(mut wl) = self.wake_lock.lock() {
            if wl.is_some() {
                *wl = None;
                info!("System wake lock released (stop_ltc)");
            }
        }
        Ok(())
    }

    pub fn reset_ltc(&self, tc: Timecode) -> Result<(), String> {
        let audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        if let Some(ref output) = *audio {
            let mut ltc = output
                .ltc
                .lock()
                .map_err(|e| format!("LTC state lock error: {}", e))?;
            ltc.tc = tc;
            ltc.last_level = (1.0, 1.0);
            ltc.next_frame_time = Instant::now();
            info!(
                "LTC reset to {:02}:{:02}:{:02}:{:02} (drop_frame={})",
                tc.hours, tc.minutes, tc.seconds, tc.frames, ltc.drop_frame
            );
        } else {
            warn!("reset_ltc: audio not initialized");
        }
        Ok(())
    }

    pub fn current_timecode(&self) -> Timecode {
        let audio = match self.audio.lock() {
            Ok(a) => a,
            Err(_) => {
                return Timecode {
                    hours: 0,
                    minutes: 0,
                    seconds: 0,
                    frames: 0,
                }
            }
        };
        if let Some(ref output) = *audio {
            if let Ok(ltc) = output.ltc.lock() {
                return ltc.tc;
            }
        }
        Timecode {
            hours: 0,
            minutes: 0,
            seconds: 0,
            frames: 0,
        }
    }

    pub fn play_beep(
        &self,
        frequency: f32,
        duration: f32,
        volume: f32,
        channel: ChannelSel,
    ) -> Result<(), String> {
        let audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        // Route per F2: shared → the LTC stream's shared ring (today's
        // behaviour byte-for-byte), dedicated → the beep unit's own ring at
        // its own actual rate (F4), unavailable/absent audio → Err (SD4:
        // no silent fallback into the LTC ring).
        let (producer, unit): (&Arc<Mutex<HeapProd<f32>>>, &StreamUnit) = match audio.as_ref() {
            Some(out) => match &out.beep {
                BeepOutput::Shared => (&out.ltc_beep_producer, &out.ltc_unit),
                BeepOutput::Dedicated(b) => (&b.producer, &b.unit),
                BeepOutput::Unavailable(_) => {
                    return Err(
                        "beep output not available (dedicated beep device failed to open)"
                            .to_string(),
                    )
                }
            },
            None => return Err("beep output not available (audio not initialized)".to_string()),
        };

        // Synthesise at the beep output's own actual rate (F4): shared ring
        // uses the LTC stream's actual rate (byte-identical to today), a
        // dedicated unit its own.
        let samples = ltc_encoder::generate_beep_samples(
            unit.actual_rate,
            frequency,
            duration,
            volume,
            channel,
        );
        let mut producer = producer
            .lock()
            .map_err(|e| format!("Beep producer lock error: {}", e))?;
        let pushed = producer.push_slice(&samples);
        if pushed < samples.len() {
            warn!(
                "play_beep: ring buffer full, dropped {} beep samples",
                samples.len() - pushed
            );
        }
        drop(producer);
        // Ensure playback is active so the beep is audible even without
        // active LTC (self-start, exactly as today).
        if !unit.playing.load(Ordering::Relaxed) {
            unit.play()
                .map_err(|e| format!("Failed to start playback for beep: {}", e))?;
            unit.playing.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn push_samples(&self, samples: Vec<f32>) {
        let audio = match self.audio.lock() {
            Ok(a) => a,
            Err(e) => {
                warn!("push_samples: audio mutex poisoned: {}", e);
                return;
            }
        };
        if let Some(ref output) = *audio {
            let mut producer = match output.ltc_producer.lock() {
                Ok(p) => p,
                Err(e) => {
                    warn!("push_samples: producer mutex poisoned: {}", e);
                    return;
                }
            };
            let pushed = producer.push_slice(&samples);
            if pushed < samples.len() {
                warn!(
                    "push_samples: ring buffer full, dropped {} samples",
                    samples.len() - pushed
                );
            }
        }
    }

    pub fn stop_output(&self) -> Result<(), String> {
        let mut audio = self
            .audio
            .lock()
            .map_err(|e| format!("State lock error: {}", e))?;
        if let Some(output) = audio.take() {
            output.ltc_unit.streaming.store(false, Ordering::Relaxed);
            output.ltc_unit.playing.store(false, Ordering::Relaxed);
            {
                let mut ltc = output
                    .ltc
                    .lock()
                    .map_err(|e| format!("LTC state lock error: {}", e))?;
                ltc.running = false;
                ltc.stop_signal.store(true, Ordering::Relaxed);
                if let Some(handle) = ltc.scheduler_thread.take() {
                    if let Err(e) = handle.join() {
                        warn!("LTC scheduler thread panicked on stop_output: {:?}", e);
                    }
                }
            }
            // Dropping AudioOutputState drops both stream units (dedicated
            // beep included).
            drop(output);
            info!("Audio output stopped and stream(s) dropped");
        } else {
            warn!("stop_output: no audio output to stop");
        }
        drop(audio);
        // Release system wake lock
        if let Ok(mut wl) = self.wake_lock.lock() {
            if wl.is_some() {
                *wl = None;
                info!("System wake lock released (stop_output)");
            }
        }
        Ok(())
    }

    /// Returns whether the system wake lock is currently held (display+idle prevention).
    pub fn wake_lock_active(&self) -> bool {
        self.wake_lock
            .lock()
            .map(|wl| wl.is_some())
            .unwrap_or(false)
    }
}

impl Default for AudioCore {
    fn default() -> Self {
        Self::new()
    }
}

// ── Config selection & stream building ────────────────────────────────────

fn choose_buffer_size(param: u32) -> cpal::BufferSize {
    if param > 0 {
        cpal::BufferSize::Fixed(param)
    } else {
        cpal::BufferSize::Default
    }
}

fn sample_format_name(fmt: cpal::SampleFormat) -> &'static str {
    match fmt {
        cpal::SampleFormat::F32 => "f32",
        cpal::SampleFormat::I16 => "i16",
        cpal::SampleFormat::I32 => "i32",
        cpal::SampleFormat::U16 => "u16",
        cpal::SampleFormat::I8 => "i8",
        cpal::SampleFormat::U8 => "u8",
        cpal::SampleFormat::I24 => "i24",
        cpal::SampleFormat::U24 => "u24",
        cpal::SampleFormat::I64 => "i64",
        cpal::SampleFormat::U32 => "u32",
        cpal::SampleFormat::U64 => "u64",
        cpal::SampleFormat::F64 => "f64",
        cpal::SampleFormat::DsdU8 => "dsd_u8",
        cpal::SampleFormat::DsdU16 => "dsd_u16",
        _ => "other",
    }
}

fn try_find_config(
    configs: &[cpal::SupportedStreamConfigRange],
    desired_channels: u16,
    target_rate: u32,
    desired_buffer_size: cpal::BufferSize,
    format_priority: &impl Fn(cpal::SampleFormat) -> u8,
) -> Option<(cpal::StreamConfig, cpal::SampleFormat, u8)> {
    let mut best: Option<(cpal::StreamConfig, cpal::SampleFormat, u8)> = None;
    for cfg_range in configs.iter() {
        let fmt = cfg_range.sample_format();
        let priority = format_priority(fmt);
        if cfg_range.channels() >= desired_channels
            && cfg_range.min_sample_rate() <= target_rate
            && cfg_range.max_sample_rate() >= target_rate
        {
            let channels = desired_channels;
            let raw_config = cfg_range.with_sample_rate(target_rate).config();
            let stream_config = cpal::StreamConfig {
                channels,
                sample_rate: raw_config.sample_rate,
                buffer_size: desired_buffer_size,
            };
            let is_better = match &best {
                None => true,
                Some((_, _, best_prio)) => priority > *best_prio,
            };
            if is_better {
                best = Some((stream_config, fmt, priority));
            }
        }
    }
    best
}

fn try_fallback_config(
    configs: &[cpal::SupportedStreamConfigRange],
    desired_channels: u16,
    target_rate: u32,
    desired_buffer_size: cpal::BufferSize,
    format_priority: &impl Fn(cpal::SampleFormat) -> u8,
) -> Option<(cpal::StreamConfig, cpal::SampleFormat, u8)> {
    let mut best: Option<(cpal::StreamConfig, cpal::SampleFormat, u8)> = None;
    for cfg_range in configs.iter() {
        let fmt = cfg_range.sample_format();
        let priority = format_priority(fmt);
        if cfg_range.channels() >= desired_channels {
            let channels = desired_channels;
            let rate = cfg_range
                .min_sample_rate()
                .max(target_rate)
                .min(cfg_range.max_sample_rate());
            let raw_config = cfg_range.with_sample_rate(rate).config();
            let stream_config = cpal::StreamConfig {
                channels,
                sample_rate: raw_config.sample_rate,
                buffer_size: desired_buffer_size,
            };
            let is_better = match &best {
                None => true,
                Some((_, _, best_prio)) => priority > *best_prio,
            };
            if is_better {
                best = Some((stream_config, fmt, priority));
            }
        }
    }
    best
}

fn select_best_config(
    configs: &[cpal::SupportedStreamConfigRange],
    desired_channels: u16,
    desired_sample_rate: u32,
    desired_buffer_size: cpal::BufferSize,
) -> Result<(cpal::StreamConfig, cpal::SampleFormat), String> {
    let format_priority = |fmt: cpal::SampleFormat| -> u8 {
        match fmt {
            cpal::SampleFormat::F32 => 5,
            cpal::SampleFormat::I16 => 4,
            cpal::SampleFormat::I32 => 3,
            cpal::SampleFormat::U16 => 2,
            cpal::SampleFormat::I8 => 1,
            cpal::SampleFormat::U8 => 0,
            _ => 0,
        }
    };

    let mut best_config = try_find_config(
        configs,
        desired_channels,
        desired_sample_rate,
        desired_buffer_size,
        &format_priority,
    );

    if best_config.is_none() && desired_sample_rate >= 44100 {
        let fallback_rates = [48000u32, 44100];
        for &rate in &fallback_rates {
            if rate == desired_sample_rate {
                continue;
            }
            best_config = try_find_config(
                configs,
                desired_channels,
                rate,
                desired_buffer_size,
                &format_priority,
            );
            if best_config.is_some() {
                break;
            }
        }
    }

    if best_config.is_none() {
        best_config = try_fallback_config(
            configs,
            desired_channels,
            desired_sample_rate,
            desired_buffer_size,
            &format_priority,
        );
    }

    best_config
        .map(|(cfg, fmt, _)| (cfg, fmt))
        .ok_or_else(|| "No supported audio output config found for this device".to_string())
}

/// Which consumers the stream's callback pops (F2). The shared single
/// stream sums LTC + beep (`Both` — literally today's callback body); the
/// dedicated beep stream pops only its own ring (`BeepOnly`).
pub(crate) enum StreamRole {
    Both {
        ltc_consumer: HeapCons<f32>,
        beep_consumer: HeapCons<f32>,
    },
    BeepOnly {
        beep_consumer: HeapCons<f32>,
    },
}

/// One open request for the [`UnitBuilder`] seam.
pub(crate) struct OpenUnitRequest {
    pub(crate) device_id: String,
    pub(crate) sample_rate: u32,
    pub(crate) buffer_size: u32,
    /// Which stream kind is being opened (drives the err handler's event
    /// identity, F1).
    pub(crate) kind: AudioStreamKind,
    pub(crate) role: StreamRole,
    /// The core's shared event queue (callback errors/underruns land here).
    pub(crate) events: Arc<Mutex<Vec<AudioEvent>>>,
}

/// Stream-opening seam: production does the cpal device/config dance,
/// device-free tests return canned [`StreamUnit`]s.
pub(crate) trait UnitBuilder {
    fn open_unit(&self, req: OpenUnitRequest) -> Result<StreamUnit, String>;
}

/// Production builder: resolves the device, selects the best config, and
/// builds the role-aware cpal stream.
struct CpalUnitBuilder;

impl UnitBuilder for CpalUnitBuilder {
    fn open_unit(&self, req: OpenUnitRequest) -> Result<StreamUnit, String> {
        let OpenUnitRequest {
            device_id,
            sample_rate,
            buffer_size,
            kind,
            role,
            events,
        } = req;

        let host = cpal::default_host();
        let device = if device_id.is_empty() || device_id == "default" {
            host.default_output_device()
                .ok_or_else(|| "No default output device available".to_string())?
        } else {
            host.output_devices()
                .map_err(|e| format!("Failed to enumerate devices: {}", e))?
                .find(|d| d.to_string() == device_id)
                .ok_or_else(|| format!("Output device '{}' not found", device_id))?
        };

        let configs: Vec<cpal::SupportedStreamConfigRange> = device
            .supported_output_configs()
            .map(|c| c.collect())
            .unwrap_or_default();

        let buf_size = choose_buffer_size(buffer_size);

        let (stream_config, sample_format) =
            select_best_config(&configs, 2, sample_rate, buf_size)?;

        let fmt_name = sample_format_name(sample_format);

        info!(
            "Audio output initialized: device={}, channels={}, sample_rate={}, buffer_size={:?}, format={}, kind={:?}",
            device,
            stream_config.channels,
            stream_config.sample_rate,
            buf_size,
            fmt_name,
            kind,
        );

        let streaming = Arc::new(AtomicBool::new(false));
        let underrun_count = Arc::new(AtomicU64::new(0));
        let callback_counter = Arc::new(AtomicU64::new(0));

        let last_err_log = Arc::new(Mutex::new(Instant::now()));
        let events_for_err = events.clone();
        let err_handler = move |err: cpal::Error| {
            let now = Instant::now();
            let mut last = last_err_log.lock().unwrap_or_else(|e| e.into_inner());
            if now.duration_since(*last) > Duration::from_secs(1) {
                error!("Audio output stream error (kind {:?}): {}", kind, err);
                if let Ok(mut ev) = events_for_err.lock() {
                    ev.push(AudioEvent::StreamError {
                        kind,
                        message: err.to_string(),
                    });
                }
                *last = now;
            }
        };

        let ctx = StreamContext {
            streaming: streaming.clone(),
            underrun_count: underrun_count.clone(),
            callback_counter: callback_counter.clone(),
            kind,
            events,
            err_handler: Box::new(err_handler),
            last_underrun_emit: Arc::new(Mutex::new(None)),
        };

        let stream = build_stream_for_format(&device, &stream_config, sample_format, role, ctx)?;

        Ok(StreamUnit {
            stream: Box::new(CpalStream(stream)),
            streaming,
            underrun_count,
            callback_counter,
            playing: Arc::new(AtomicBool::new(false)),
            actual_rate: stream_config.sample_rate,
            format_name: fmt_name.to_string(),
        })
    }
}

/// Everything the audio callback and its bookkeeping need: the shared
/// flags/counters, the stream kind (event identity) and the error handler,
/// threaded into both stream builders as one request.
/// Production underrun-event throttle for the dedicated beep stream (F3).
const UNDERRUN_EVENT_THROTTLE: Duration = Duration::from_millis(500);

struct StreamContext {
    streaming: Arc<AtomicBool>,
    underrun_count: Arc<AtomicU64>,
    callback_counter: Arc<AtomicU64>,
    kind: AudioStreamKind,
    events: Arc<Mutex<Vec<AudioEvent>>>,
    err_handler: Box<dyn Fn(cpal::Error) + Send>,
    /// Last rate-limited underrun-event emission (dedicated beep only).
    last_underrun_emit: Arc<Mutex<Option<Instant>>>,
}

/// Dedicated beep callback body for one block: pops only its own ring
/// (sums nothing, F2), zero-fills beyond the ring. Returns whether the
/// block ran short (underrun).
fn beep_callback_block<T: cpal::SizedSample + cpal::FromSample<f32>>(
    beep_consumer: &mut HeapCons<f32>,
    data: &mut [T],
) -> bool {
    let mut underrun = false;
    for sample in data.iter_mut() {
        match beep_consumer.try_pop() {
            Some(v) => *sample = T::from_sample(v),
            None => {
                underrun = true;
                *sample = T::from_sample(0.0);
            }
        }
    }
    underrun
}

/// Rate-limit decision for the dedicated beep stream's underrun event
/// (F3): at most one `Underrun { kind: Beep }` per `throttle` window.
/// `last` is the instant of the last emitted event; `now` is injected so
/// tests drive a virtual clock. Strict `>` at the boundary.
fn beep_underrun_event_due(last: Option<Instant>, now: Instant, throttle: Duration) -> bool {
    match last {
        None => true,
        Some(t) => now.duration_since(t) > throttle,
    }
}

/// Emit the rate-limited underrun event and record the emission instant.
fn emit_beep_underrun_event(
    last: &mut Option<Instant>,
    now: Instant,
    throttle: Duration,
    events: &Arc<Mutex<Vec<AudioEvent>>>,
) {
    if !beep_underrun_event_due(*last, now, throttle) {
        return;
    }
    *last = Some(now);
    warn!("Dedicated beep stream: callback underrun (rate-limited report)");
    if let Ok(mut ev) = events.lock() {
        ev.push(AudioEvent::Underrun {
            kind: AudioStreamKind::Beep,
        });
    }
}

fn build_stream_for_format(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    role: StreamRole,
    ctx: StreamContext,
) -> Result<cpal::Stream, String> {
    match sample_format {
        cpal::SampleFormat::F32 => build_stream_generic::<f32>(device, config, role, ctx),
        cpal::SampleFormat::I16 => build_stream_generic::<i16>(device, config, role, ctx),
        cpal::SampleFormat::I32 => build_stream_generic::<i32>(device, config, role, ctx),
        cpal::SampleFormat::U16 => build_stream_generic::<u16>(device, config, role, ctx),
        other => Err(format!("Unsupported sample format: {:?}", other)),
    }
}

fn build_stream_generic<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    role: StreamRole,
    ctx: StreamContext,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let StreamContext {
        streaming,
        underrun_count,
        callback_counter,
        kind,
        events,
        err_handler,
        last_underrun_emit,
    } = ctx;
    let (ltc_consumer, beep_consumer) = match role {
        StreamRole::Both {
            ltc_consumer,
            beep_consumer,
        } => (Some(ltc_consumer), Some(beep_consumer)),
        StreamRole::BeepOnly { beep_consumer } => (None, Some(beep_consumer)),
    };
    let mut ltc_consumer = ltc_consumer;
    let mut beep_consumer = beep_consumer;
    let stream = device
        .build_output_stream::<T, _, _>(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                callback_counter.fetch_add(1, Ordering::Relaxed);

                let mut underrun_this_block = false;
                if let (Some(ltc), Some(beep)) = (&mut ltc_consumer, &mut beep_consumer) {
                    // The shared single stream: LTC + beep summed
                    // (byte-for-byte today's shared callback, F2).
                    for sample in data.iter_mut() {
                        let ltc_val = match ltc.try_pop() {
                            Some(v) => v,
                            None => {
                                underrun_this_block = true;
                                0.0
                            }
                        };
                        let beep_val = beep.try_pop().unwrap_or(0.0);
                        *sample = T::from_sample(ltc_val + beep_val);
                    }
                } else if let Some(beep) = &mut beep_consumer {
                    // Dedicated beep stream: pops only its ring, sums
                    // nothing (F2). Underruns are counted per unit and
                    // reported rate-limited (F3).
                    underrun_this_block = beep_callback_block(beep, data);
                }

                if underrun_this_block && streaming.load(Ordering::Relaxed) {
                    underrun_count.fetch_add(1, Ordering::Relaxed);
                    if kind == AudioStreamKind::Beep {
                        let mut last = last_underrun_emit.lock().unwrap_or_else(|e| e.into_inner());
                        emit_beep_underrun_event(
                            &mut last,
                            Instant::now(),
                            UNDERRUN_EVENT_THROTTLE,
                            &events,
                        );
                    }
                }
            },
            err_handler,
            None,
        )
        .map_err(|e| format!("Failed to build audio output stream: {}", e))?;

    Ok(stream)
}

// ── Error classification helpers ────────────────────────────────────────────

pub fn is_permanent_device_error(err: &str) -> bool {
    let keywords = ["Permission denied", "Access denied"];
    keywords.iter().any(|kw| err.contains(kw))
}

/// Returns the default sample rate for audio processing.
pub fn suggest_sample_rate() -> u32 {
    48000
}

/// Available sample rate options for UI display.
pub const SAMPLE_RATE_OPTIONS: &[u32] = &[44100, 48000];

// ── Device enumeration ─────────────────────────────────────────────────────

const PLUGIN_KEYWORDS: &[&str] = &[
    "Discard all samples",
    "Rate Converter Plugin",
    "Samplerate Library",
    "Speex Resampler",
    "JACK Audio",
    "Open Sound System",
    "PipeWire Sound Server",
    "PulseAudio Sound Server",
    "Speex DSP",
    "channel upmix",
    "channel downmix",
    "Plugin for",
];

fn is_valid_device(name: &str, host_id: &cpal::HostId) -> bool {
    let host_name = host_id.name();
    if host_name == "pipewire" || host_name == "pulseaudio" {
        return true;
    }
    !PLUGIN_KEYWORDS.iter().any(|kw| name.contains(kw))
}

/// Aggregated config ranges for one device. Sentinels: `u16::MAX`/`u32::MAX`
/// (and the matching MIN) when no configs are exposed; buffer `u32::MIN`
/// when the host reports Unknown.
struct DeviceConfigSummary {
    formats: Vec<String>,
    channels_min: u16,
    channels_max: u16,
    rate_min: u32,
    rate_max: u32,
    buffer_min: u32,
    buffer_max: u32,
}

impl AudioDeviceInfo {
    /// Build from raw aggregated ranges, normalizing the "no data" sentinels
    /// to 0 — previously hand-inlined at all three construction sites.
    fn from_summary(id: String, name: String, is_default: bool, s: DeviceConfigSummary) -> Self {
        AudioDeviceInfo {
            id,
            name,
            is_default,
            formats: s.formats,
            channels_min: if s.channels_min != u16::MAX {
                s.channels_min
            } else {
                0
            },
            channels_max: if s.channels_max != u16::MIN {
                s.channels_max
            } else {
                0
            },
            sample_rate_min: if s.rate_min != u32::MAX {
                s.rate_min
            } else {
                0
            },
            sample_rate_max: if s.rate_max != u32::MIN {
                s.rate_max
            } else {
                0
            },
            buffer_min: if s.buffer_min != u32::MAX {
                s.buffer_min
            } else {
                0
            },
            buffer_max: if s.buffer_max != u32::MIN {
                s.buffer_max
            } else {
                0
            },
        }
    }
}

fn collect_device_configs(device: &cpal::Device) -> DeviceConfigSummary {
    let configs: Vec<_> = device
        .supported_output_configs()
        .map(|c| c.collect())
        .unwrap_or_default();
    let mut formats: Vec<String> = Vec::new();
    let mut min_channels = u16::MAX;
    let mut max_channels = u16::MIN;
    let mut min_rate = u32::MAX;
    let mut max_rate = u32::MIN;
    let mut min_buffer = u32::MAX;
    let mut max_buffer = u32::MIN;
    for cfg in &configs {
        let f = sample_format_name(cfg.sample_format());
        if !formats.iter().any(|x| x == f) {
            formats.push(f.to_string());
        }
        min_channels = min_channels.min(cfg.channels());
        max_channels = max_channels.max(cfg.channels());
        min_rate = min_rate.min(cfg.min_sample_rate());
        max_rate = max_rate.max(cfg.max_sample_rate());
        match cfg.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => {
                min_buffer = min_buffer.min(*min);
                max_buffer = max_buffer.max(*max);
            }
            cpal::SupportedBufferSize::Unknown => {}
        }
    }
    DeviceConfigSummary {
        formats,
        channels_min: min_channels,
        channels_max: max_channels,
        rate_min: min_rate,
        rate_max: max_rate,
        buffer_min: min_buffer,
        buffer_max: max_buffer,
    }
}

/// Format the aggregated config ranges of one device into the log.
fn log_device_supported_configs(label: &str, summary: &DeviceConfigSummary) {
    let ch_range = if summary.channels_min == summary.channels_max {
        format!("{}", summary.channels_min)
    } else {
        format!("{}-{}", summary.channels_min, summary.channels_max)
    };
    let rate_range = if summary.rate_min == summary.rate_max {
        format!("{}", summary.rate_min)
    } else {
        format!("{}-{}", summary.rate_min, summary.rate_max)
    };
    let buf = if summary.buffer_min <= summary.buffer_max && summary.buffer_min != u32::MAX {
        if summary.buffer_min == summary.buffer_max {
            format!("buffer={}", summary.buffer_min)
        } else {
            format!("buffer={}-{}", summary.buffer_min, summary.buffer_max)
        }
    } else {
        String::from("buffer=unknown")
    };
    info!(
        "  Device {}: formats=[{}], channels={}, rates={}, {}",
        label,
        summary.formats.join(", "),
        ch_range,
        rate_range,
        buf,
    );
}

/// Shared probe path for the default device and the enumeration loop:
/// permanent config error → `None` (skip), non-permanent → proceed (empty
/// configs yield a zeroed entry), then log + collect + construct.
fn probe_device(
    device: &cpal::Device,
    id: String,
    display_name: String,
    is_default: bool,
    label: String,
) -> Option<AudioDeviceInfo> {
    match device.supported_output_configs() {
        Ok(_) => {}
        Err(e) => {
            let err_str = e.to_string();
            if is_permanent_device_error(&err_str) {
                warn!("Skipping device '{}': {}", display_name, err_str);
                return None;
            }
        }
    }
    let summary = collect_device_configs(device);
    log_device_supported_configs(&label, &summary);
    Some(AudioDeviceInfo::from_summary(
        id,
        display_name,
        is_default,
        summary,
    ))
}

/// Cheap real-init probe for deviceless-host detection: enumeration can
/// succeed on hosts that have no usable output (cpal's ALSA host exposes
/// pseudo-devices like `default` even where the card is missing), so the
/// only reliable check is to actually build an output stream. This goes
/// through the production [`AudioCore::init_output`] path on the default
/// device and drops the stream immediately; it allocates the ring buffers
/// but never starts playback. Returns `true` only if the stream was
/// constructed successfully.
pub fn default_output_stream_available() -> bool {
    AudioCore::new().init_output("default", 48_000, 512).is_ok()
}

pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    let host = cpal::default_host();
    let host_id = host.id();
    let default_device = host.default_output_device();
    let default_name = default_device.as_ref().map(|d| d.to_string());

    let mut seen = HashSet::new();
    let mut devices: Vec<AudioDeviceInfo> = Vec::new();

    if let Some(ref dev) = default_device {
        let name = dev.to_string();
        if !name.is_empty() {
            if let Some(info) = probe_device(
                dev,
                String::from("default"),
                format!("{} (Default)", name),
                true,
                format!("\"{}\" (Default)", name),
            ) {
                seen.insert(name.clone());
                devices.push(info);
            }
        }
    }

    for device in host
        .output_devices()
        .map_err(|e| format!("Failed to enumerate output devices: {}", e))?
    {
        let name = device.to_string();
        if name.is_empty() || !is_valid_device(&name, &host_id) {
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(info) = probe_device(
            &device,
            name.clone(),
            name.clone(),
            default_name.as_deref() == Some(&name),
            format!("\"{}\"", name),
        ) {
            devices.push(info);
        }
    }

    devices.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.cmp(&b.name)));

    info!("Found {} audio devices", devices.len());

    Ok(devices)
}

// ── LTC scheduler thread ───────────────────────────────────────────────────

/// Callback-stall watchdog state machine, extracted from
/// `ltc_scheduler_thread` so the recovery ladder is testable without a
/// device. The event push and any sleeping stay in the thread.
mod watchdog {
    use std::time::{Duration, Instant};

    /// Production stall timeout (also baked into the recovery-reason text).
    pub(crate) const STALL_TIMEOUT: Duration = Duration::from_millis(500);
    /// Production recovery-attempt budget.
    pub(crate) const MAX_ATTEMPTS: u8 = 3;

    /// Byte-exact recovery-reason text formatted into
    /// `AudioEvent::RecoveryNeeded { reason }` by the scheduler thread.
    /// The event text is a contract (engine log line), so it lives here next
    /// to the payload ingredients it is derived from.
    pub(crate) fn watchdog_reason(
        stall_timeout: Duration,
        attempt: u8,
        max_attempts: u8,
    ) -> String {
        format!(
            "callback stalled for {}ms (attempt {}/{})",
            stall_timeout.as_millis(),
            attempt,
            max_attempts
        )
    }

    /// Decision for one scheduler iteration.
    #[derive(Debug)]
    pub(crate) enum WatchdogAction {
        /// Callback healthy, or stall not yet confirmed — generate the next frame.
        Continue,
        /// Stall confirmed: emit `AudioEvent::RecoveryNeeded { reason }`, then
        /// wait `backoff` before the next check.
        Recover { attempt: u8, backoff: Duration },
        /// Recovery budget exhausted: emit `AudioEvent::StreamDead`, stop the thread.
        Dead,
    }

    pub(crate) struct CallbackWatchdog {
        stall_timeout: Duration,
        max_attempts: u8,
        window: Duration,
        backoff: Duration,
        last_callback_value: u64,
        last_check: Instant,
        recovery_attempts: u8,
        first_failure: Option<Instant>,
    }

    impl CallbackWatchdog {
        /// Production constants: 500 ms stall timeout, 3 recovery attempts,
        /// 10 s sliding reset window, 100 ms recovery backoff.
        pub(crate) fn new() -> Self {
            Self::with_constants(
                STALL_TIMEOUT,
                MAX_ATTEMPTS,
                Duration::from_secs(10),
                Duration::from_millis(100),
            )
        }

        pub(crate) fn with_constants(
            stall_timeout: Duration,
            max_attempts: u8,
            window: Duration,
            backoff: Duration,
        ) -> Self {
            Self {
                stall_timeout,
                max_attempts,
                window,
                backoff,
                last_callback_value: 0,
                last_check: Instant::now(),
                recovery_attempts: 0,
                first_failure: None,
            }
        }

        /// `now` injected — tests drive a virtual clock.
        pub(crate) fn tick(&mut self, now: Instant, current_callback: u64) -> WatchdogAction {
            if current_callback != self.last_callback_value {
                // Callback is alive — reset recovery state.
                self.last_callback_value = current_callback;
                self.last_check = now;
                self.recovery_attempts = 0;
                self.first_failure = None;
                return WatchdogAction::Continue;
            }
            if now.duration_since(self.last_check) <= self.stall_timeout {
                // Stall not yet confirmed.
                return WatchdogAction::Continue;
            }
            // Stall confirmed. Sliding window: reset the attempt counter if
            // the first failure is older than the window.
            if let Some(first) = self.first_failure {
                if now.duration_since(first) > self.window {
                    self.recovery_attempts = 0;
                    self.first_failure = None;
                }
            }
            if self.recovery_attempts < self.max_attempts {
                self.recovery_attempts += 1;
                if self.first_failure.is_none() {
                    self.first_failure = Some(now);
                }
                let attempt = self.recovery_attempts;
                // Reset the stall timer so we don't immediately re-trigger.
                self.last_callback_value = current_callback;
                self.last_check = now;
                WatchdogAction::Recover {
                    attempt,
                    backoff: self.backoff,
                }
            } else {
                WatchdogAction::Dead
            }
        }
    }
}

use watchdog::{watchdog_reason, CallbackWatchdog, WatchdogAction, MAX_ATTEMPTS, STALL_TIMEOUT};

/// Scheduler push bookkeeping (drop counting + event cadence).
struct FramePushStats {
    frame_count: u64,
    drop_count: u64,
    last_drop_event: u64,
}

/// Push one generated stereo frame into the ring; returns the event to emit,
/// if any (`FramesDropped { total }` every 100 cumulative drops). Works on a
/// plain `HeapRb` — no device needed.
fn push_frame(
    producer: &mut HeapProd<f32>,
    frame: &[f32],
    stats: &mut FramePushStats,
) -> Option<AudioEvent> {
    let needed = frame.len();
    let pushed = producer.push_slice(frame);
    if pushed < needed {
        stats.drop_count += 1;
        if stats.drop_count <= 1 || stats.drop_count.is_multiple_of(100) {
            warn!("LTC scheduler: ring buffer full, dropped frame #{} (pushed {}/{}, total drops: {})",
                stats.frame_count, pushed, needed, stats.drop_count);
        }
        if stats.drop_count - stats.last_drop_event >= 100 {
            stats.last_drop_event = stats.drop_count;
            return Some(AudioEvent::FramesDropped {
                total: stats.drop_count,
            });
        }
    }
    None
}

/// Hybrid deadline wait: OS sleep until 2 ms before the deadline, then
/// spin-loop for the remainder (tight timing without burning the core
/// for the whole frame gap).
fn wait_for_deadline(deadline: Instant) {
    let now = Instant::now();
    if now >= deadline {
        return;
    }
    let sleep = deadline - now;
    if sleep > Duration::from_millis(2) {
        std::thread::sleep(sleep - Duration::from_millis(2));
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

/// Outcome of one callback-watchdog tick.
enum WatchdogOutcome {
    /// Callback is alive — keep going.
    Continue,
    /// Callback stalled — recovery event was queued; sleep `backoff` and retry.
    Recover { backoff: Duration },
    /// Recovery ladder exhausted — StreamDead queued; the thread must exit.
    Dead,
}

/// Run one watchdog tick against the audio-callback counter; on a stall or
/// death, queue the matching event on `events`.
fn run_watchdog_tick(
    wd: &mut CallbackWatchdog,
    callback_counter: &AtomicU64,
    events: &Arc<Mutex<Vec<AudioEvent>>>,
) -> WatchdogOutcome {
    let current_callback = callback_counter.load(Ordering::Relaxed);
    match wd.tick(Instant::now(), current_callback) {
        WatchdogAction::Continue => WatchdogOutcome::Continue,
        WatchdogAction::Recover { attempt, backoff } => {
            error!("LTC scheduler: audio callback has not fired for 500ms — stream appears dead");
            warn!("LTC scheduler: recovery attempt {}/3", attempt);
            let reason = watchdog_reason(STALL_TIMEOUT, attempt, MAX_ATTEMPTS);
            if let Ok(mut ev) = events.lock() {
                ev.push(AudioEvent::RecoveryNeeded {
                    kind: AudioStreamKind::Ltc,
                    reason,
                });
            }
            WatchdogOutcome::Recover { backoff }
        }
        WatchdogAction::Dead => {
            error!("LTC scheduler: audio callback has not fired for 500ms — stream appears dead");
            error!("LTC scheduler: 3 recovery attempts exhausted — stream permanently dead");
            if let Ok(mut ev) = events.lock() {
                ev.push(AudioEvent::StreamDead {
                    kind: AudioStreamKind::Ltc,
                });
            }
            WatchdogOutcome::Dead
        }
    }
}

/// Emit an Underrun event when the callback's underrun counter advanced.
fn detect_underruns(
    underrun_count: &AtomicU64,
    last_underrun_value: &mut u64,
    events: &Arc<Mutex<Vec<AudioEvent>>>,
) {
    let current_underrun = underrun_count.load(Ordering::Relaxed);
    if current_underrun > *last_underrun_value {
        let new_underruns = current_underrun - *last_underrun_value;
        warn!(
            "LTC scheduler: detected {} callback underruns (total: {})",
            new_underruns, current_underrun
        );
        if let Ok(mut ev) = events.lock() {
            ev.push(AudioEvent::Underrun {
                kind: AudioStreamKind::Ltc,
            });
        }
        *last_underrun_value = current_underrun;
    }
}

/// Generate one stereo LTC frame into `frame_buf` and push it into the ring.
/// Returns `false` when the producer mutex is poisoned (thread must exit).
fn generate_and_push_frame(
    ltc_producer: &Arc<Mutex<HeapProd<f32>>>,
    frame_buf: &mut Vec<f32>,
    needed: usize,
    params: crate::ltc_encoder::LtcFrameParams<'_>,
    last_level: &mut (f32, f32),
    push_stats: &mut FramePushStats,
    events: &Arc<Mutex<Vec<AudioEvent>>>,
) -> bool {
    frame_buf.resize(needed, 0.0);

    generate_ltc_frame_stereo(
        crate::ltc_encoder::LtcFrameParams {
            total_samples: needed / 2,
            ..params
        },
        last_level,
        &mut frame_buf[..needed],
    );

    // ── Push samples into lock-free ring buffer ──
    {
        let mut producer = match ltc_producer.lock() {
            Ok(p) => p,
            Err(e) => {
                error!("LTC scheduler: producer mutex poisoned: {}", e);
                return false;
            }
        };
        if let Some(ev) = push_frame(&mut producer, &frame_buf[..needed], push_stats) {
            if let Ok(mut evq) = events.lock() {
                evq.push(ev);
            }
        }
    }
    true
}

fn ltc_scheduler_thread(
    ltc_producer: Arc<Mutex<HeapProd<f32>>>,
    ltc: Arc<Mutex<LtcStreamState>>,
    stop_signal: Arc<AtomicBool>,
    underrun_count: Arc<AtomicU64>,
    callback_counter: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<AudioEvent>>>,
) {
    info!("LTC scheduler thread started");

    // Attempt to elevate thread priority for tighter scheduling
    #[cfg(not(target_os = "macos"))]
    match thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max) {
        Ok(_) => info!("LTC scheduler thread priority elevated to Max"),
        Err(e) => warn!("Could not set thread priority: {:?}", e),
    }
    #[cfg(target_os = "macos")]
    info!("LTC scheduler thread priority not elevated (macOS)");

    let mut frame_buf: Vec<f32> = Vec::new();
    let mut last_underrun_value: u64 = 0;
    let mut wd = CallbackWatchdog::new();
    let mut push_stats = FramePushStats {
        frame_count: 0,
        drop_count: 0,
        last_drop_event: 0,
    };

    loop {
        if stop_signal.load(Ordering::Relaxed) {
            info!("LTC scheduler thread stopped via stop signal");
            return;
        }

        let (
            tc,
            fps,
            drop_frame,
            ltc_channel,
            ltc_volume,
            frame_dur,
            total_samples,
            samples_per_bit,
            mut last_level,
            new_accumulator,
        ) = {
            let state = match ltc.lock() {
                Ok(s) => s,
                Err(e) => {
                    error!("LTC scheduler: state mutex poisoned: {}", e);
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            if !state.running {
                drop(state);
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }

            let now = Instant::now();
            if now < state.next_frame_time {
                let target = state.next_frame_time;
                drop(state);
                wait_for_deadline(target);
                continue;
            }

            let tc = state.tc;
            let fps = state.fps;
            let drop_frame = state.drop_frame;
            let ltc_channel = state.ltc_channel;
            let ltc_volume = state.ltc_volume;
            let frame_dur = state.frame_duration;
            let last_level = state.last_level;

            let (frame_samples, spb, acc) = ltc_encoder::compute_frame_sample_count(
                state.exact_samples_per_frame,
                state.base_samples,
                state.samples_accumulator,
            );

            (
                tc,
                fps,
                drop_frame,
                ltc_channel,
                ltc_volume,
                frame_dur,
                frame_samples,
                spb,
                last_level,
                acc,
            )
        };

        // ── Watchdog: check if audio callback is still alive ──
        match run_watchdog_tick(&mut wd, &callback_counter, &events) {
            WatchdogOutcome::Continue => {}
            WatchdogOutcome::Recover { backoff } => {
                // Sleep a short time before checking again so the main thread can act
                std::thread::sleep(backoff);
                continue;
            }
            WatchdogOutcome::Dead => return,
        }

        // ── Watchdog: check for underruns ──
        detect_underruns(&underrun_count, &mut last_underrun_value, &events);

        // ── Generate LTC frame + push into the ring buffer ──
        let needed = total_samples * 2;
        if !generate_and_push_frame(
            &ltc_producer,
            &mut frame_buf,
            needed,
            crate::ltc_encoder::LtcFrameParams {
                tc: &tc,
                drop_frame,
                total_samples: needed / 2,
                samples_per_bit,
                volume: ltc_volume,
                channel: ltc_channel,
            },
            &mut last_level,
            &mut push_stats,
            &events,
        ) {
            return;
        }

        push_stats.frame_count += 1;
        if push_stats.frame_count.is_multiple_of(1000) {
            info!(
                "LTC scheduler: frame={}, drops={}, channel={}, fps={}, tc={:02}:{:02}:{:02}:{:02}",
                push_stats.frame_count,
                push_stats.drop_count,
                ltc_channel.as_str(),
                fps,
                tc.hours,
                tc.minutes,
                tc.seconds,
                tc.frames
            );
        }

        {
            let mut state = match ltc.lock() {
                Ok(s) => s,
                Err(e) => {
                    error!("LTC scheduler: state mutex poisoned updating state: {}", e);
                    return;
                }
            };
            state.last_level = last_level;
            state.tc = increment_timecode(&state.tc, fps, drop_frame);
            state.next_frame_time += frame_dur;
            state.samples_accumulator = new_accumulator;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use watchdog::{watchdog_reason, CallbackWatchdog, WatchdogAction};

    // ── CallbackWatchdog (virtual clock, device-free) ─────────────────────

    fn wd_fast() -> CallbackWatchdog {
        // Accelerated constants for the recovery-ladder walk; behavior is
        // identical to the production constants under the virtual clock.
        CallbackWatchdog::with_constants(
            Duration::from_millis(500),
            3,
            Duration::from_secs(10),
            Duration::from_millis(100),
        )
    }

    #[test]
    fn test_watchdog_healthy_counter_continues_and_resets() {
        let mut wd = wd_fast();
        let t0 = Instant::now();
        assert!(matches!(wd.tick(t0, 0), WatchdogAction::Continue));
        // Counter advances → healthy; internal state resets.
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(1), 10),
            WatchdogAction::Continue
        ));
        // Now a long stall: because the counter advanced at t0+1ms, the
        // stall clock restarted there.
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(400), 10),
            WatchdogAction::Continue
        ));
        match wd.tick(t0 + Duration::from_millis(901), 10) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("expected Recover, got {:?}", other),
        }
    }

    #[test]
    fn test_watchdog_stall_not_confirmed_before_timeout() {
        let mut wd = wd_fast();
        let t0 = Instant::now();
        assert!(matches!(wd.tick(t0, 0), WatchdogAction::Continue));
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(499), 0),
            WatchdogAction::Continue
        ));
    }

    #[test]
    fn test_watchdog_exactly_500ms_is_not_a_stall() {
        // Pin the strict `>`: a stall of exactly the timeout is not confirmed.
        let mut wd = wd_fast();
        let t0 = Instant::now();
        // Advance the counter once so the stall clock baseline is t0+1ms.
        assert!(matches!(wd.tick(t0, 0), WatchdogAction::Continue));
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(1), 1),
            WatchdogAction::Continue
        ));
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(501), 1),
            WatchdogAction::Continue
        ));
        // One microsecond past the timeout → confirmed.
        match wd.tick(t0 + Duration::from_millis(501_001), 1) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("expected Recover, got {:?}", other),
        }
    }

    #[test]
    fn test_watchdog_recovery_ladder_then_dead() {
        let mut wd = wd_fast();
        let t0 = Instant::now();
        wd.tick(t0, 0);
        let t1 = t0 + Duration::from_millis(600);
        match wd.tick(t1, 0) {
            WatchdogAction::Recover {
                attempt, backoff, ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff, Duration::from_millis(100));
            }
            other => panic!("expected Recover, got {:?}", other),
        }
        // Each Recover resets the stall clock, so a fresh 500 ms wait is
        // needed before the next confirmation.
        match wd.tick(t1 + Duration::from_millis(501), 0) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 2),
            other => panic!("expected Recover, got {:?}", other),
        }
        match wd.tick(t1 + Duration::from_millis(1002), 0) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 3),
            other => panic!("expected Recover, got {:?}", other),
        }
        assert!(matches!(
            wd.tick(t1 + Duration::from_millis(1503), 0),
            WatchdogAction::Dead
        ));
    }

    #[test]
    fn test_watchdog_recovery_resets_when_callback_resumes() {
        let mut wd = wd_fast();
        let t0 = Instant::now();
        wd.tick(t0, 0);
        match wd.tick(t0 + Duration::from_millis(600), 0) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("expected Recover, got {:?}", other),
        }
        // Callback resumes → attempts and first_failure reset.
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(700), 5),
            WatchdogAction::Continue
        ));
        // Counter stalls again → ladder restarts at attempt 1.
        match wd.tick(t0 + Duration::from_millis(1300), 5) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("expected Recover(1) after resume, got {:?}", other),
        }
    }

    #[test]
    fn test_watchdog_sliding_window_resets_attempts() {
        let mut wd = wd_fast();
        let t0 = Instant::now();
        wd.tick(t0, 0);
        match wd.tick(t0 + Duration::from_millis(600), 0) {
            WatchdogAction::Recover { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("expected Recover, got {:?}", other),
        }
        // No progress; next stall check happens just past the 10 s window
        // from the first failure → the attempt counter was reset to 0.
        match wd.tick(t0 + Duration::from_millis(10_601), 0) {
            WatchdogAction::Recover { attempt, .. } => {
                assert_eq!(attempt, 1, "window reset must restart the ladder")
            }
            other => panic!("expected Recover, got {:?}", other),
        }
    }

    #[test]
    fn test_watchdog_recover_payload() {
        let mut wd = CallbackWatchdog::with_constants(
            Duration::from_millis(500),
            3,
            Duration::from_secs(10),
            Duration::from_millis(100),
        );
        let t0 = Instant::now();
        wd.tick(t0, 0);
        match wd.tick(t0 + Duration::from_millis(600), 0) {
            WatchdogAction::Recover {
                attempt, backoff, ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff, Duration::from_millis(100));
            }
            other => panic!("expected Recover, got {:?}", other),
        }
    }

    /// The exact event text is a contract: the scheduler formats it into
    /// `AudioEvent::RecoveryNeeded { reason }` and the engine logs it.
    #[test]
    fn test_watchdog_reason_string_byte_exact() {
        assert_eq!(
            watchdog_reason(Duration::from_millis(500), 1, 3),
            "callback stalled for 500ms (attempt 1/3)"
        );
        assert_eq!(
            watchdog_reason(Duration::from_millis(750), 2, 4),
            "callback stalled for 750ms (attempt 2/4)"
        );
    }

    // ── push_frame ────────────────────────────────────────────────────────

    fn stats() -> FramePushStats {
        FramePushStats {
            frame_count: 0,
            drop_count: 0,
            last_drop_event: 0,
        }
    }

    #[test]
    fn test_push_frame_non_full_ring_returns_none() {
        let rb = HeapRb::<f32>::new(1024);
        let (mut prod, _cons) = rb.split();
        let mut st = stats();
        let frame = vec![0.0f32; 64];
        for i in 0..10 {
            assert!(push_frame(&mut prod, &frame, &mut st).is_none());
            st.frame_count += 1;
            assert_eq!(st.frame_count, i + 1);
        }
        assert_eq!(st.drop_count, 0);
    }

    #[test]
    fn test_push_frame_full_ring_counts_drop_without_event() {
        let rb = HeapRb::<f32>::new(8);
        let (mut prod, _cons) = rb.split();
        let mut st = stats();
        let frame = vec![0.0f32; 64]; // bigger than the ring
        assert!(
            push_frame(&mut prod, &frame, &mut st).is_none(),
            "first drop emits no event"
        );
        assert_eq!(st.drop_count, 1);
    }

    #[test]
    fn test_push_frame_drop_event_cadence_every_100() {
        let rb = HeapRb::<f32>::new(2);
        let (mut prod, _cons) = rb.split();
        let mut st = stats();
        let frame = vec![0.0f32; 64];
        let mut events = Vec::new();
        for _ in 0..200 {
            if let Some(ev) = push_frame(&mut prod, &frame, &mut st) {
                events.push(ev);
            }
        }
        assert_eq!(st.drop_count, 200);
        let totals: Vec<u64> = events
            .iter()
            .map(|e| match e {
                AudioEvent::FramesDropped { total } => *total,
                other => panic!("unexpected event {:?}", other),
            })
            .collect();
        assert_eq!(
            totals,
            vec![100, 200],
            "FramesDropped every 100 cumulative drops"
        );
    }

    // ── AudioDeviceInfo::from_summary ─────────────────────────────────────

    fn summary(
        ch_min: u16,
        ch_max: u16,
        r_min: u32,
        r_max: u32,
        b_min: u32,
        b_max: u32,
    ) -> DeviceConfigSummary {
        DeviceConfigSummary {
            formats: vec!["f32".to_string()],
            channels_min: ch_min,
            channels_max: ch_max,
            rate_min: r_min,
            rate_max: r_max,
            buffer_min: b_min,
            buffer_max: b_max,
        }
    }

    #[test]
    fn test_from_summary_all_sentinels_become_zero() {
        let info = AudioDeviceInfo::from_summary(
            "id".into(),
            "name".into(),
            false,
            summary(u16::MAX, u16::MIN, u32::MAX, u32::MIN, u32::MAX, u32::MIN),
        );
        assert_eq!(info.channels_min, 0);
        assert_eq!(info.channels_max, 0);
        assert_eq!(info.sample_rate_min, 0);
        assert_eq!(info.sample_rate_max, 0);
        assert_eq!(info.buffer_min, 0);
        assert_eq!(info.buffer_max, 0);
        assert!(info.formats.contains(&"f32".to_string()));
    }

    #[test]
    fn test_from_summary_real_values_pass_through() {
        let info = AudioDeviceInfo::from_summary(
            "id".into(),
            "name".into(),
            true,
            summary(1, 2, 44100, 48000, 64, 4096),
        );
        assert_eq!(info.channels_min, 1);
        assert_eq!(info.channels_max, 2);
        assert_eq!(info.sample_rate_min, 44100);
        assert_eq!(info.sample_rate_max, 48000);
        assert_eq!(info.buffer_min, 64);
        assert_eq!(info.buffer_max, 4096);
        assert!(info.is_default);
    }

    #[test]
    fn test_from_summary_mixed_sentinels() {
        // Min sentinels, max real: only the sentinel sides normalize to 0.
        let info = AudioDeviceInfo::from_summary(
            "id".into(),
            "name".into(),
            false,
            summary(u16::MAX, 8, u32::MAX, 96000, 64, u32::MIN),
        );
        assert_eq!(info.channels_min, 0);
        assert_eq!(info.channels_max, 8);
        assert_eq!(info.sample_rate_min, 0);
        assert_eq!(info.sample_rate_max, 96000);
        assert_eq!(info.buffer_min, 64);
        assert_eq!(info.buffer_max, 0);
    }

    // ── sample_format_name ────────────────────────────────────────────────

    #[test]
    fn test_sample_format_name_f32() {
        assert_eq!(sample_format_name(cpal::SampleFormat::F32), "f32");
    }

    #[test]
    fn test_sample_format_name_i16() {
        assert_eq!(sample_format_name(cpal::SampleFormat::I16), "i16");
    }

    #[test]
    fn test_sample_format_name_i32() {
        assert_eq!(sample_format_name(cpal::SampleFormat::I32), "i32");
    }

    #[test]
    fn test_sample_format_name_u16() {
        assert_eq!(sample_format_name(cpal::SampleFormat::U16), "u16");
    }

    #[test]
    fn test_sample_format_name_i8() {
        assert_eq!(sample_format_name(cpal::SampleFormat::I8), "i8");
    }

    #[test]
    fn test_sample_format_name_u8() {
        assert_eq!(sample_format_name(cpal::SampleFormat::U8), "u8");
    }

    #[test]
    fn test_sample_format_name_f64() {
        assert_eq!(sample_format_name(cpal::SampleFormat::F64), "f64");
    }

    // ── choose_buffer_size ────────────────────────────────────────────────

    #[test]
    fn test_choose_buffer_size_zero_returns_default() {
        assert!(matches!(choose_buffer_size(0), cpal::BufferSize::Default));
    }

    #[test]
    fn test_choose_buffer_size_positive_returns_fixed() {
        assert!(matches!(
            choose_buffer_size(256),
            cpal::BufferSize::Fixed(256)
        ));
        assert!(matches!(
            choose_buffer_size(1024),
            cpal::BufferSize::Fixed(1024)
        ));
        assert!(matches!(
            choose_buffer_size(480),
            cpal::BufferSize::Fixed(480)
        ));
    }

    // ── is_permanent_device_error ─────────────────────────────────────────

    #[test]
    fn test_is_permanent_device_error_permission_denied() {
        assert!(is_permanent_device_error("Permission denied"));
    }

    #[test]
    fn test_is_permanent_device_error_access_denied() {
        assert!(is_permanent_device_error("Access denied"));
    }

    #[test]
    fn test_is_permanent_device_error_not_permanent() {
        assert!(!is_permanent_device_error("device temporarily busy"));
        assert!(!is_permanent_device_error("device not found"));
    }

    #[test]
    fn test_is_permanent_device_error_partial_context() {
        assert!(is_permanent_device_error("ALSA: Permission denied"));
        assert!(is_permanent_device_error(
            "Access denied: /dev/snd/pcmC0D0p"
        ));
    }

    #[test]
    fn test_is_permanent_device_error_empty() {
        assert!(!is_permanent_device_error(""));
    }

    // ── suggest_sample_rate ───────────────────────────────────────────────

    #[test]
    fn test_suggest_sample_rate_returns_valid() {
        let rate = suggest_sample_rate();
        assert!(
            SAMPLE_RATE_OPTIONS.contains(&rate),
            "suggested rate {} should be one of {:?}",
            rate,
            SAMPLE_RATE_OPTIONS,
        );
    }

    // ── is_valid_device ───────────────────────────────────────────────────

    #[test]
    fn test_is_valid_device_plugin_keyword_filtered() {
        let host = cpal::default_host();
        let host_id = host.id();
        assert!(
            !is_valid_device("Discard all samples", &host_id),
            "Discard all samples should be filtered"
        );
        assert!(
            !is_valid_device("Rate Converter Plugin", &host_id),
            "Rate Converter Plugin should be filtered"
        );
        assert!(
            !is_valid_device("Samplerate Library", &host_id),
            "Samplerate Library should be filtered"
        );
    }

    #[test]
    fn test_is_valid_device_clean_name_allowed() {
        let host = cpal::default_host();
        let host_id = host.id();
        assert!(is_valid_device("Built-in Audio Analog Stereo", &host_id));
        assert!(is_valid_device("UMC204HD", &host_id));
    }

    #[test]
    fn test_is_valid_device_pipewire_pulseaudio_always_allowed() {
        let host = cpal::default_host();
        let host_id = host.id();
        assert!(is_valid_device("Normal Device Name", &host_id));
    }

    // ── AudioCore: new / drain_events / sample_format_name / wake_lock ────

    #[test]
    fn test_audio_core_new_initial_state() {
        let core = AudioCore::new();
        assert!(core.drain_events().is_empty());
        assert!(core.sample_format_name().is_empty());
        assert!(!core.wake_lock_active());
    }

    #[test]
    fn test_audio_core_drain_events_idempotent() {
        let core = AudioCore::new();
        assert!(core.drain_events().is_empty());

        // Inject an event (same-crate test: direct field access) so the
        // second drain actually has something to observe.
        core.events.lock().unwrap().push(AudioEvent::Underrun {
            kind: AudioStreamKind::Ltc,
        });
        let drained = core.drain_events();
        assert_eq!(drained.len(), 1, "injected event must be drained once");
        assert!(matches!(
            drained[0],
            AudioEvent::Underrun {
                kind: AudioStreamKind::Ltc
            }
        ));

        assert!(core.drain_events().is_empty(), "drain must be consuming");
    }

    #[test]
    fn test_audio_core_current_timecode_when_not_initialized() {
        let core = AudioCore::new();
        let tc = core.current_timecode();
        assert_eq!(tc.hours, 0);
        assert_eq!(tc.minutes, 0);
        assert_eq!(tc.seconds, 0);
        assert_eq!(tc.frames, 0);
    }

    // ── AudioEvent types ──────────────────────────────────────────────────

    // ── Dedicated beep callback (WP1 step 3, device-free) ─────────────────

    #[test]
    fn test_beep_callback_block_pops_only_its_ring() {
        let rb = HeapRb::<f32>::new(64);
        let (mut prod, mut cons) = rb.split();
        // Interleaved stereo sine-ish content, nonzero.
        let samples: Vec<f32> = (0..40).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        assert_eq!(prod.push_slice(&samples), samples.len());

        let mut data = vec![0.0f32; 48];
        let underrun = beep_callback_block(&mut cons, &mut data);
        assert_eq!(
            &data[..40],
            &samples[..40],
            "ring content must pass through untouched"
        );
        assert!(
            data[40..].iter().all(|&v| v == 0.0),
            "samples beyond the ring must be silence"
        );
        assert!(underrun, "a short block must report an underrun");
    }

    #[test]
    fn test_beep_callback_block_full_block_no_underrun() {
        let rb = HeapRb::<f32>::new(64);
        let (mut prod, mut cons) = rb.split();
        let samples: Vec<f32> = vec![0.25; 32];
        prod.push_slice(&samples);
        let mut data = vec![0.0f32; 32];
        let underrun = beep_callback_block(&mut cons, &mut data);
        assert!(!underrun);
        assert!(data.iter().all(|&v| v == 0.25));
    }

    /// Throttle table (F3): at most one Underrun event per window. The
    /// clock is injected so the test is deterministic.
    #[test]
    fn test_beep_underrun_event_rate_limit() {
        let t0 = Instant::now();
        let throttle = Duration::from_millis(500);
        let mut last: Option<Instant> = None;

        // First underrun emits immediately.
        assert!(beep_underrun_event_due(last, t0, throttle));
        last = Some(t0);
        // Back-to-back block inside the window is throttled.
        assert!(!beep_underrun_event_due(
            last,
            t0 + Duration::from_millis(100),
            throttle
        ));
        // Exactly at the boundary: still throttled (strict >).
        assert!(!beep_underrun_event_due(last, t0 + throttle, throttle));
        // Past the window emits again.
        assert!(beep_underrun_event_due(
            last,
            t0 + throttle + Duration::from_millis(1),
            throttle
        ));
    }

    #[test]
    fn test_emit_beep_underrun_event_pushes_once_per_window() {
        let events: Arc<Mutex<Vec<AudioEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let throttle = Duration::from_millis(500);
        let mut last: Option<Instant> = None;

        emit_beep_underrun_event(&mut last, t0, throttle, &events);
        emit_beep_underrun_event(
            &mut last,
            t0 + Duration::from_millis(100),
            throttle,
            &events,
        );
        emit_beep_underrun_event(
            &mut last,
            t0 + Duration::from_millis(200),
            throttle,
            &events,
        );
        {
            let ev = events.lock().unwrap();
            assert_eq!(
                ev.len(),
                1,
                "back-to-back underrun blocks emit one event (F3)"
            );
            assert!(matches!(
                ev[0],
                AudioEvent::Underrun {
                    kind: AudioStreamKind::Beep
                }
            ));
        }
        emit_beep_underrun_event(
            &mut last,
            t0 + throttle + Duration::from_millis(1),
            throttle,
            &events,
        );
        assert_eq!(
            events.lock().unwrap().len(),
            2,
            "a block after the window emits another event"
        );
    }

    // ── Two-stream state (WP1 step 2, device-free fakes) ──────────────────

    struct FakeStream {
        plays: std::sync::atomic::AtomicUsize,
        alive: Arc<AtomicBool>,
    }
    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::Relaxed);
        }
    }
    impl OutputStream for FakeStream {
        fn play(&self) -> Result<(), String> {
            self.plays.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FakeBuilder {
        calls: Arc<Mutex<Vec<(String, AudioStreamKind)>>>,
        ltc_ok: bool,
        beep_ok: bool,
        rate: u32,
        // Consumers captured from the open requests so tests can drain the
        // rings exactly like an audio callback would.
        ltc_consumer: Arc<Mutex<Option<HeapCons<f32>>>>,
        shared_beep_consumer: Arc<Mutex<Option<HeapCons<f32>>>>,
        dedicated_beep_consumer: Arc<Mutex<Option<HeapCons<f32>>>>,
        ltc_alive: Arc<AtomicBool>,
        beep_alive: Arc<AtomicBool>,
    }

    impl Default for FakeBuilder {
        fn default() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                ltc_ok: true,
                beep_ok: true,
                rate: 8000,
                ltc_consumer: Arc::new(Mutex::new(None)),
                shared_beep_consumer: Arc::new(Mutex::new(None)),
                dedicated_beep_consumer: Arc::new(Mutex::new(None)),
                ltc_alive: Arc::new(AtomicBool::new(true)),
                beep_alive: Arc::new(AtomicBool::new(true)),
            }
        }
    }

    impl FakeBuilder {
        fn with_failure(ltc_ok: bool, beep_ok: bool) -> Self {
            Self {
                ltc_ok,
                beep_ok,
                ..Self::default()
            }
        }

        fn call_log(&self) -> Vec<(String, AudioStreamKind)> {
            self.calls.lock().unwrap().clone()
        }

        fn drain_shared_beep(&self) -> Vec<f32> {
            let mut cons = self.shared_beep_consumer.lock().unwrap();
            let mut out = Vec::new();
            while let Some(v) = cons.as_mut().unwrap().try_pop() {
                out.push(v);
            }
            out
        }

        fn drain_dedicated_beep(&self) -> Vec<f32> {
            let mut cons = self.dedicated_beep_consumer.lock().unwrap();
            let mut out = Vec::new();
            while let Some(v) = cons.as_mut().unwrap().try_pop() {
                out.push(v);
            }
            out
        }
    }

    impl UnitBuilder for FakeBuilder {
        fn open_unit(&self, req: OpenUnitRequest) -> Result<StreamUnit, String> {
            self.calls
                .lock()
                .unwrap()
                .push((req.device_id.clone(), req.kind));
            match req.role {
                StreamRole::Both {
                    ltc_consumer,
                    beep_consumer,
                } => {
                    *self.ltc_consumer.lock().unwrap() = Some(ltc_consumer);
                    *self.shared_beep_consumer.lock().unwrap() = Some(beep_consumer);
                }
                StreamRole::BeepOnly { beep_consumer } => {
                    *self.dedicated_beep_consumer.lock().unwrap() = Some(beep_consumer);
                }
            }
            let ok = match req.kind {
                AudioStreamKind::Ltc => self.ltc_ok,
                AudioStreamKind::Beep => self.beep_ok,
            };
            if !ok {
                return Err(format!("fake open failed for {}", req.device_id));
            }
            let alive = match req.kind {
                AudioStreamKind::Ltc => self.ltc_alive.clone(),
                AudioStreamKind::Beep => self.beep_alive.clone(),
            };
            Ok(StreamUnit {
                stream: Box::new(FakeStream {
                    plays: std::sync::atomic::AtomicUsize::new(0),
                    alive,
                }),
                streaming: Arc::new(AtomicBool::new(false)),
                underrun_count: Arc::new(AtomicU64::new(0)),
                callback_counter: Arc::new(AtomicU64::new(0)),
                playing: Arc::new(AtomicBool::new(false)),
                actual_rate: self.rate,
                format_name: String::new(),
            })
        }
    }

    fn beep_samples_len(rate: u32, duration: f32) -> usize {
        (rate as f32 * duration) as usize * 2
    }

    #[test]
    fn test_beep_route_table() {
        assert_eq!(beep_route(None, "dev"), BeepRoute::Shared);
        assert_eq!(beep_route(Some("dev"), "dev"), BeepRoute::Shared);
        assert_eq!(beep_route(Some("other"), "dev"), BeepRoute::Dedicated);
        // An empty beep id is "unspecified", not a second open of the LTC
        // device: resolving "" would hit the default device (likely the same
        // PCM), so it routes shared.
        assert_eq!(beep_route(Some(""), "dev"), BeepRoute::Shared);
    }

    #[test]
    fn test_init_outputs_ltc_failure_fails_whole_init_and_never_opens_beep() {
        let fb = FakeBuilder::with_failure(false, true);
        let core = AudioCore::new();
        let res = core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb);
        assert!(res.is_err(), "LTC failure must fail the whole init");
        let calls = fb.call_log();
        assert_eq!(
            calls,
            vec![("ltc".to_string(), AudioStreamKind::Ltc)],
            "beep must never be attempted after an LTC failure"
        );
    }

    #[test]
    fn test_init_outputs_no_beep_device_is_shared() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        let rate = core.init_outputs_with("ltc", None, 48000, 0, &fb).unwrap();
        assert_eq!(rate, 8000, "returned rate is the LTC unit's actual rate");
        assert_eq!(core.beep_status(), BeepOutputState::SharedWithLtc);
        assert_eq!(fb.call_log().len(), 1, "exactly one stream opened");
    }

    #[test]
    fn test_init_outputs_dedicated_beep_ok_opens_second_stream() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .unwrap();
        assert_eq!(
            core.beep_status(),
            BeepOutputState::Dedicated { actual_rate: 8000 }
        );
        let calls = fb.call_log();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], ("ltc".to_string(), AudioStreamKind::Ltc));
        assert_eq!(calls[1], ("beep".to_string(), AudioStreamKind::Beep));
    }

    #[test]
    fn test_init_outputs_beep_failure_keeps_ltc_and_never_falls_back() {
        let fb = FakeBuilder::with_failure(true, false);
        let core = AudioCore::new();
        let rate = core
            .init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .expect("beep failure must NOT fail the init (SD4: LTC is kept)");
        assert_eq!(rate, 8000, "the LTC unit's rate is returned");
        match core.beep_status() {
            BeepOutputState::Unavailable(_) => {}
            other => panic!("expected Unavailable, got {:?}", other),
        }
        let calls = fb.call_log();
        assert_eq!(
            calls.len(),
            2,
            "no third open: the LTC device id must never be retried as a beep fallback"
        );
        assert_eq!(calls[1], ("beep".to_string(), AudioStreamKind::Beep));
        assert!(
            !calls
                .iter()
                .any(|(id, kind)| *kind == AudioStreamKind::Beep && id == "ltc"),
            "SD4: the LTC device id is never attempted as a beep target"
        );
    }

    #[test]
    fn test_init_outputs_beep_id_equal_to_ltc_id_is_shared_single_stream() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("ltc"), 48000, 0, &fb)
            .unwrap();
        assert_eq!(core.beep_status(), BeepOutputState::SharedWithLtc);
        assert_eq!(
            fb.call_log().len(),
            1,
            "same device = one shared stream (SD1)"
        );
    }

    #[test]
    fn test_play_beep_dedicated_uses_unit_actual_rate_and_self_starts() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .unwrap();
        core.play_beep(1000.0, 0.01, 1.0, ChannelSel::Both)
            .expect("dedicated beep must play");
        let drained = fb.drain_dedicated_beep();
        assert_eq!(
            drained.len(),
            beep_samples_len(8000, 0.01),
            "samples must be synthesised at the dedicated unit's actual rate (8000), not the requested 48000"
        );
        assert!(drained.iter().any(|&v| v != 0.0), "beep must be non-silent");
    }

    #[test]
    fn test_play_beep_shared_pushes_into_shared_ring() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", None, 48000, 0, &fb).unwrap();
        core.play_beep(1000.0, 0.01, 1.0, ChannelSel::Both)
            .expect("shared beep must play");
        let drained = fb.drain_shared_beep();
        assert_eq!(
            drained.len(),
            beep_samples_len(8000, 0.01),
            "shared ring receives the beep at the LTC unit's actual rate"
        );
    }

    #[test]
    fn test_play_beep_unavailable_is_err_no_fallback() {
        let fb = FakeBuilder::with_failure(true, false);
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .unwrap();
        assert!(
            core.play_beep(1000.0, 0.01, 1.0, ChannelSel::Both).is_err(),
            "beep on a failed dedicated output must Err (SD4: no silent fallback)"
        );
        assert_eq!(
            fb.call_log().len(),
            2,
            "play_beep must not attempt any device open"
        );
    }

    #[test]
    fn test_play_beep_without_audio_is_err() {
        let core = AudioCore::new();
        assert!(core.play_beep(1000.0, 0.01, 1.0, ChannelSel::Both).is_err());
    }

    #[test]
    fn test_init_beep_stream_replaces_dedicated_unit_without_touching_ltc() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .unwrap();
        let calls_before = fb.call_log().len();
        let rate = core
            .init_beep_stream_with("beep2", 48000, 0, &fb)
            .expect("re-opening the dedicated beep unit must succeed");
        assert_eq!(rate, 8000);
        assert_eq!(
            core.beep_status(),
            BeepOutputState::Dedicated { actual_rate: 8000 }
        );
        let calls = fb.call_log();
        assert_eq!(
            calls[calls_before..],
            vec![("beep2".to_string(), AudioStreamKind::Beep)],
            "only the beep unit is (re)opened — the LTC stream is untouched (SD3)"
        );
    }

    #[test]
    fn test_close_beep_stream_flips_to_shared_and_drops_unit() {
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", Some("beep"), 48000, 0, &fb)
            .unwrap();
        core.close_beep_stream();
        assert_eq!(core.beep_status(), BeepOutputState::SharedWithLtc);
        assert!(
            !fb.beep_alive.load(Ordering::Relaxed),
            "the dedicated beep stream must be dropped on close"
        );
        assert!(
            fb.ltc_alive.load(Ordering::Relaxed),
            "the LTC stream must survive the beep close (SD3/F2)"
        );
        // Idempotent: closing again stays shared, no panic.
        core.close_beep_stream();
        assert_eq!(core.beep_status(), BeepOutputState::SharedWithLtc);
    }

    #[test]
    fn test_shared_to_dedicated_leaves_shared_ring_drainable() {
        // F2 in-flight semantics: a beep already in the shared ring finishes
        // through the LTC stream's still-attached consumer.
        let fb = FakeBuilder::default();
        let core = AudioCore::new();
        core.init_outputs_with("ltc", None, 48000, 0, &fb).unwrap();
        core.play_beep(1000.0, 0.01, 1.0, ChannelSel::Both).unwrap();
        core.init_beep_stream_with("beep", 48000, 0, &fb).unwrap();
        let drained = fb.drain_shared_beep();
        assert_eq!(
            drained.len(),
            beep_samples_len(8000, 0.01),
            "the shared ring (and its LTC-stream consumer) must survive the dedicated switch"
        );
    }

    // ── SAMPLE_RATE_OPTIONS ───────────────────────────────────────────────

    #[test]
    fn test_sample_rate_options_valid() {
        // Policy: the broadcast-standard rates the hardware path is tuned
        // for must remain offered. The list may grow, but not duplicate.
        assert!(SAMPLE_RATE_OPTIONS.contains(&44100));
        assert!(SAMPLE_RATE_OPTIONS.contains(&48000));
        let mut rates = SAMPLE_RATE_OPTIONS.to_vec();
        rates.sort_unstable();
        rates.dedup();
        assert_eq!(
            rates.len(),
            SAMPLE_RATE_OPTIONS.len(),
            "rates must be distinct"
        );
    }
}
