//! audio-core: raw audio engine for LTC generation, playback, and decoding.
//!
//! This crate is the front door: shared types live in [`types`], byte-level
//! WAV chunk reading in [`wav_chunk_reader`], the chunked LTC decode
//! pipeline in [`chunked_decode`], the audio device/stream lifecycle in
//! [`audio_output`], and the LTC codecs in [`ltc_encoder`], [`ltc_decoder`],
//! and [`ltc_decoder_libltc`].

pub mod audio_output;
pub mod chunked_decode;
pub mod decoder;
pub mod ltc_decoder;
pub mod ltc_decoder_libltc;
pub mod ltc_encoder;
pub(crate) mod ltc_integrity;
pub mod types;
pub mod wav_chunk_reader;

use std::sync::atomic::AtomicBool;

// ── Types ──────────────────────────────────────────────────────────────────

pub use types::{
    AudioDeviceInfo, AudioEvent, AudioStreamKind, ChannelSel, DecodeConfig, DecodeProgress,
    LtcDecodeError, Timecode,
};

// ── Chunked LTC decode ────────────────────────────────────────────────────

pub use chunked_decode::{
    count_chunks, count_chunks_in_wav, decode_ltc_chunked, decode_ltc_chunked_channel,
};
pub use wav_chunk_reader::WavChunkReader;

// ── LTC encoder ───────────────────────────────────────────────────────────

pub use ltc_encoder::{
    compute_frame_sample_count, dbfs_to_ui_volume, generate_ltc_frame_stereo,
    generate_ltc_lead_in_stereo, get_ltc_bits, increment_timecode, ui_volume_to_dbfs, LeadInParams,
    LEAD_IN_BITS,
};

// ── Audio output ──────────────────────────────────────────────────────────

pub use audio_output::{
    default_output_stream_available, is_permanent_device_error, list_audio_devices,
    suggest_sample_rate, AudioCore, BeepOutputState, SAMPLE_RATE_OPTIONS,
};

// ── LTC decoder re-exports ────────────────────────────────────────────────

pub use ltc_decoder::{
    compute_ltc_quality, decode_ltc_from_wav, decode_ltc_from_wav_with_progress,
    find_first_coherent_index, ChunkSummary, FrameTimecode, LtcDecodeStatus, LtcDetectionResult,
    LtcQualityReport, CONFIDENCE_LOW_THRESHOLD, CONFIDENCE_SUCCESS_THRESHOLD,
};
pub use ltc_decoder_libltc::decode_ltc_from_wav_libltc;
pub use types::DecodeProgressCb;

/// Decode LTC from a WAV file, selecting the decoder implementation.
pub fn decode_ltc_with_decoder(
    path: &std::path::Path,
    use_libltc: bool,
    fps: f64,
    drop_frame: bool,
    cancel: Option<&AtomicBool>,
) -> Result<LtcDetectionResult, LtcDecodeError> {
    decoder::decoder_for(use_libltc).decode_wav(path, fps, drop_frame, cancel)
}

/// [`decode_ltc_with_decoder`] with a fine-grained progress callback: the
/// decoder reports the fraction of the file processed while it decodes, so
/// a caller can move a progress bar during (not only after) the decode.
pub fn decode_ltc_with_decoder_progress(
    path: &std::path::Path,
    use_libltc: bool,
    fps: f64,
    drop_frame: bool,
    cancel: Option<&AtomicBool>,
    progress: Option<decoder::DecodeProgressCb<'_>>,
) -> Result<LtcDetectionResult, LtcDecodeError> {
    decoder::decoder_for(use_libltc)
        .decode_wav_with_progress(path, fps, drop_frame, cancel, progress)
}
