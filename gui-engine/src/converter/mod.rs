pub use crate::naming::DEFAULT_AUDIO_SUFFIX;
pub use crate::naming::DEFAULT_PREFIX;
pub use crate::naming::DEFAULT_VIDEO_SUFFIX;

pub(crate) mod channel_map;
pub use channel_map::ChannelMap;

pub(crate) mod timecode;
pub use timecode::{
    build_per_file_start_timecodes, build_per_file_trim_and_timecode, find_timecode_at_offset,
    format_ffmpeg_timecode, read_wav_sample_rate, read_wav_sample_rate_from_file,
    start_timecode_from_ltc, time_reference_samples, TimecodeMetadata,
};

pub(crate) mod capabilities;
pub use capabilities::{
    probe_caps_report, query_ffmpeg_capabilities, query_ffmpeg_capabilities_timed,
    FfmpegCapabilities, HwDeviceCapabilities, ProbeTimings,
};

pub(crate) mod formats;
pub use formats::{
    apply_available_defaults, available_audio_encoders_for_container, available_containers,
    container_supports_audio_encoder, container_to_ffmpeg_format, extension_for_container,
    select_best_combination, supported_audio_encoders, supported_containers,
};

pub(crate) mod settings;
pub use settings::{ConversionPipeline, ConverterSettings, RecordingType};

pub(crate) mod planning;
pub use planning::{
    duplicate_output_names, duplicate_output_warning, ltc_source_guard, output_collision_warning,
    plan_concat_outputs, plan_video_outputs, preview_output_files, stream_layout, AudioKeep,
    LtcSourceGuardInput, LtcSourceIssue, OutputKind, PreviewOutput, VideoOutputStep,
};

pub(crate) mod checks;
pub use checks::{
    conversion_sanity_check, conversion_sanity_check_metadata_only,
    conversion_sanity_check_metadata_only_pure, conversion_sanity_check_pure, evaluate_readiness,
    format_blockers, validate_conversion_paths, ConversionCheckError, ConvertBlocker,
    ConvertReadiness, ReadinessInput, SanityCheckInput,
};

pub(crate) mod args;

pub(crate) mod process;
pub use process::StepFailure;

pub(crate) mod runner;
pub use runner::{
    run_conversion, spawn_conversion_job, ConversionReport, FailureKind, JobConversionReport,
    StepFailureRecord, StepOutcome, TestReport,
};

#[cfg(test)]
pub(crate) mod test_fixtures;
