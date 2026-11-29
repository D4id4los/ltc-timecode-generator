//! Codec-level video encoder registry.
//!
//! The converter UI lets the user pick a *video codec* ("av1", "h265", …)
//! instead of a concrete ffmpeg encoder. At conversion time the codec is
//! resolved into an ordered chain of concrete ffmpeg encoders: hardware
//! accelerated candidates first (NVENC / QSV / AMF / MediaFoundation /
//! VAAPI / Vulkan / V4L2 mem2mem), software encoders last as fallbacks.
//!
//! Candidates that carry a non-[`None`] [`hw_frames`](EncoderCandidate::hw_frames)
//! need hw-frame plumbing — a `-init_hw_device` / `-filter_hw_device` prelude
//! and a `format=nv12,hwupload` filter stage.  Availability of these
//! candidates is gated by [`FfmpegCapabilities::hw`] so the dropdown and
//! readiness checks stay accurate without a real hardware device.

use crate::converter::FfmpegCapabilities;

// ── Registry types ───────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderClass {
    Hardware,
    Software,
}

/// Which kind of hardware-frame path an encoder requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwFramePath {
    /// VAAPI — needs a DRM render node path (`-init_hw_device vaapi=…`).
    Vaapi,
    /// Vulkan — needs `-init_hw_device vulkan` (no device path required).
    Vulkan,
}

/// A concrete ffmpeg encoder and its per-encoder argument requirements.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EncoderCandidate {
    pub name: &'static str,
    pub class: EncoderClass,
    /// Extra ffmpeg args required by this encoder (e.g. `-pix_fmt yuv420p`),
    /// applied after `-c:v` and after the codec-level args.
    pub args: &'static [(&'static str, &'static str)],
    /// When `Some`, this encoder requires hw-frame plumbing (pre-input device
    /// init + `-vf format=nv12,hwupload`). The variant selects the kind of
    /// device that must be initialized.
    pub hw_frames: Option<HwFramePath>,
}

/// A user-facing video codec: what the dropdown shows, which containers it
/// can be muxed into, and the priority-ordered encoder candidate chain.
#[derive(Clone, Copy, Debug)]
pub struct VideoCodecSpec {
    /// Stable id stored in settings/UI state ("av1", "h265", …).
    pub id: &'static str,
    /// Human-readable dropdown label.
    pub label: &'static str,
    /// Containers this codec may be muxed into.
    pub containers: &'static [&'static str],
    /// Codec-level args applied regardless of the chosen candidate
    /// (e.g. `-tag:v hvc1` for HEVC).
    pub codec_args: &'static [(&'static str, &'static str)],
    /// Priority-ordered candidates: hardware first, software last.
    pub candidates: &'static [EncoderCandidate],
}

const HW: EncoderClass = EncoderClass::Hardware;
const SW: EncoderClass = EncoderClass::Software;
const NO_ARGS: &[(&str, &str)] = &[];
const YUV420P: &[(&str, &str)] = &[("pix_fmt", "yuv420p")];
const NO_HW: Option<HwFramePath> = None;
const VAAPI_FRAMES: Option<HwFramePath> = Some(HwFramePath::Vaapi);
const VULKAN_FRAMES: Option<HwFramePath> = Some(HwFramePath::Vulkan);

pub static VIDEO_CODECS: &[VideoCodecSpec] = &[
    VideoCodecSpec {
        id: "prores",
        label: "ProRes — ideal for Resolve, larger files",
        containers: &["mov", "mkv"],
        codec_args: NO_ARGS,
        candidates: &[
            EncoderCandidate {
                name: "prores_ks",
                class: SW,
                args: &[("profile:v", "0"), ("pix_fmt", "yuv422p10le")],
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "prores_aw",
                class: SW,
                args: &[("pix_fmt", "yuv422p10le")],
                hw_frames: NO_HW,
            },
        ],
    },
    VideoCodecSpec {
        id: "dnxhd",
        label: "DNxHD — broadcast codec, ideal for MXF",
        containers: &["mxf", "mov", "mkv"],
        codec_args: NO_ARGS,
        candidates: &[EncoderCandidate {
            name: "dnxhd",
            class: SW,
            args: &[
                ("pix_fmt", "yuv422p"),
                ("profile:v", "dnxhd"),
                ("b:v", "36M"),
            ],
            hw_frames: NO_HW,
        }],
    },
    VideoCodecSpec {
        id: "h264",
        label: "H.264 — maximum compatibility",
        containers: &["mkv", "mov", "mp4", "mxf"],
        codec_args: NO_ARGS,
        candidates: &[
            EncoderCandidate {
                name: "h264_nvenc",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "h264_qsv",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "h264_amf",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "h264_mf",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "h264_vaapi",
                class: HW,
                args: NO_ARGS,
                hw_frames: VAAPI_FRAMES,
            },
            EncoderCandidate {
                name: "h264_vulkan",
                class: HW,
                args: NO_ARGS,
                hw_frames: VULKAN_FRAMES,
            },
            EncoderCandidate {
                name: "h264_v4l2m2m",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "libx264",
                class: SW,
                args: YUV420P,
                hw_frames: NO_HW,
            },
        ],
    },
    VideoCodecSpec {
        id: "h265",
        label: "H.265/HEVC — efficient, Resolve-compatible",
        // No `mxf`: ffmpeg ≥ 8's mxf muxer rejects HEVC for every encoder
        // in the chain — libx265 fails at muxer-header time and hevc_nvenc
        // fails with "could not find essence container ul, codec not
        // currently supported in container" (2026-11-29 runtime evidence
        // on ffmpeg 8.0.1). H.264 in mxf is fine and stays.
        containers: &["mkv", "mov", "mp4"],
        codec_args: &[("tag:v", "hvc1")],
        candidates: &[
            EncoderCandidate {
                name: "hevc_nvenc",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "hevc_qsv",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "hevc_amf",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "hevc_mf",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "hevc_vaapi",
                class: HW,
                args: NO_ARGS,
                hw_frames: VAAPI_FRAMES,
            },
            EncoderCandidate {
                name: "hevc_vulkan",
                class: HW,
                args: NO_ARGS,
                hw_frames: VULKAN_FRAMES,
            },
            EncoderCandidate {
                name: "hevc_v4l2m2m",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "libx265",
                class: SW,
                args: YUV420P,
                hw_frames: NO_HW,
            },
        ],
    },
    VideoCodecSpec {
        id: "av1",
        label: "AV1 — good compression, widely supported",
        // No `mov`: ffmpeg ≥ 8's movenc refuses AV1 ("av1 only supported in
        // MP4 and AVIF") and fails at muxer-header time for every encoder —
        // the av01 sample entry was never a sanctioned MOV mapping anyway.
        containers: &["mkv", "mp4"],
        codec_args: NO_ARGS,
        candidates: &[
            EncoderCandidate {
                name: "av1_nvenc",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "av1_qsv",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "av1_amf",
                class: HW,
                args: NO_ARGS,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "av1_vaapi",
                class: HW,
                args: NO_ARGS,
                hw_frames: VAAPI_FRAMES,
            },
            EncoderCandidate {
                name: "av1_vulkan",
                class: HW,
                args: NO_ARGS,
                hw_frames: VULKAN_FRAMES,
            },
            EncoderCandidate {
                name: "libsvtav1",
                class: SW,
                args: YUV420P,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "libaom-av1",
                class: SW,
                args: YUV420P,
                hw_frames: NO_HW,
            },
            EncoderCandidate {
                name: "librav1e",
                class: SW,
                args: YUV420P,
                hw_frames: NO_HW,
            },
        ],
    },
];

/// Codec selected by `select_best_combination` when nothing else matches.
pub const DEFAULT_VIDEO_CODEC: &str = "av1";

// ── Lookups ──────────────────────────────────────────────────────────────

pub fn find_codec(codec_id: &str) -> Option<&'static VideoCodecSpec> {
    VIDEO_CODECS.iter().find(|c| c.id == codec_id)
}

pub fn supported_video_codecs() -> Vec<(&'static str, &'static str)> {
    VIDEO_CODECS.iter().map(|c| (c.id, c.label)).collect()
}

pub fn codec_supports_container(codec_id: &str, container: &str) -> bool {
    find_codec(codec_id)
        .map(|c| c.containers.contains(&container))
        .unwrap_or(false)
}

/// True when `name` is a concrete encoder listed in the registry.
pub fn is_known_encoder(name: &str) -> bool {
    VIDEO_CODECS
        .iter()
        .any(|c| c.candidates.iter().any(|cand| cand.name == name))
}

/// Find a single [`EncoderCandidate`] by encoder name.
pub fn find_candidate(name: &str) -> Option<&'static EncoderCandidate> {
    VIDEO_CODECS
        .iter()
        .flat_map(|c| c.candidates.iter())
        .find(|cand| cand.name == name)
}

/// Returns the [`HwFramePath`] for an encoder when it requires hw frames, or
/// `None` if the encoder is unknown or accepts plain software frames.
pub fn hw_frames_for(encoder: &str) -> Option<HwFramePath> {
    find_candidate(encoder).and_then(|c| c.hw_frames)
}

/// Per-encoder args for a concrete encoder; empty for unknown names.
pub fn candidate_args(encoder: &str) -> &'static [(&'static str, &'static str)] {
    find_candidate(encoder)
        .map(|cand| cand.args)
        .unwrap_or(NO_ARGS)
}

/// Codec-level args for a codec id; empty for unknown ids.
pub fn codec_args(codec_id: &str) -> &'static [(&'static str, &'static str)] {
    find_codec(codec_id)
        .map(|c| c.codec_args)
        .unwrap_or(NO_ARGS)
}

pub fn encoder_class(encoder: &str) -> Option<EncoderClass> {
    find_candidate(encoder).map(|cand| cand.class)
}

// ── Resolution ───────────────────────────────────────────────────────────

/// Full static candidate chain for a codec, independent of ffmpeg
/// availability. Unknown ids resolve to a single-element chain containing
/// the id itself (passed through to ffmpeg as-is).
pub fn static_encoder_chain(codec_id: &str) -> Vec<String> {
    match find_codec(codec_id) {
        Some(spec) => spec.candidates.iter().map(|c| c.name.to_string()).collect(),
        None => vec![codec_id.to_string()],
    }
}

/// Ordered, ffmpeg-available encoder candidates for a codec: hardware
/// candidates first, software fallbacks last. Empty when the ffmpeg build
/// lists none of the codec's candidates.
///
/// Candidates that require hw-frame plumbing (VAAPI / Vulkan) are included
/// only when a suitable device is reported in [`FfmpegCapabilities::hw`].
pub fn resolve_encoder_chain(codec_id: &str, caps: &FfmpegCapabilities) -> Vec<String> {
    static_encoder_chain(codec_id)
        .into_iter()
        .filter(|name| {
            caps.available_encoders.contains(name.as_str())
                && match hw_frames_for(name) {
                    Some(HwFramePath::Vaapi) => caps.hw.vaapi_device.is_some(),
                    Some(HwFramePath::Vulkan) => caps.hw.vulkan_available,
                    None => true,
                }
        })
        .collect()
}

/// Returns true when the resolved encoder chain for a codec contains at least
/// one hardware encoder candidate.  Used by the GUI to flag HW-accelerated
/// codecs in the dropdown.
pub fn codec_has_available_hardware_encoder(codec_id: &str, caps: &FfmpegCapabilities) -> bool {
    resolve_encoder_chain(codec_id, caps)
        .iter()
        .any(|name| matches!(encoder_class(name), Some(EncoderClass::Hardware)))
}

/// Intersection of supported codecs with (a) container compatibility and
/// (b) at least one available ffmpeg encoder. This is the dropdown source.
///
/// Each tuple is `(codec_id, label, hw_available)`: the human-readable label
/// plus a flag telling whether the codec has a working hardware encoder —
/// UIs may render a `" [HW accel. available]"` suffix from it.
pub fn available_video_codecs(
    container: &str,
    caps: &FfmpegCapabilities,
) -> Vec<(String, String, bool)> {
    VIDEO_CODECS
        .iter()
        .filter(|c| c.containers.contains(&container))
        .filter(|c| !resolve_encoder_chain(c.id, caps).is_empty())
        .map(|c| {
            let hw = codec_has_available_hardware_encoder(c.id, caps);
            (c.id.to_string(), c.label.to_string(), hw)
        })
        .collect()
}

/// Map legacy concrete encoder names (and hardware variants that are not
/// registry candidates, like `*_vaapi` / `*_vulkan`) to their codec id.
/// Codec ids pass through unchanged; unknown strings pass through unchanged.
pub fn normalize_video_codec(input: &str) -> &str {
    for spec in VIDEO_CODECS {
        if spec.id == input || spec.candidates.iter().any(|c| c.name == input) {
            return spec.id;
        }
    }
    if input.starts_with("h264_") {
        return "h264";
    }
    if input.starts_with("hevc_") {
        return "h265";
    }
    if input.starts_with("av1_") {
        return "av1";
    }
    if input.starts_with("prores") {
        return "prores";
    }
    input
}

/// Human-readable summary of the resolution chain, e.g.
/// `"av1_nvenc (hardware) → libsvtav1 → libaom-av1"`, or a hint that no
/// candidate is available.
pub fn describe_chain(codec_id: &str, caps: &FfmpegCapabilities) -> String {
    let chain = resolve_encoder_chain(codec_id, caps);
    if chain.is_empty() {
        return format!(
            "no available encoder (needs one of: {})",
            static_encoder_chain(codec_id).join(", ")
        );
    }
    chain
        .iter()
        .map(|name| match encoder_class(name) {
            Some(EncoderClass::Hardware) => format!("{} (hardware)", name),
            _ => name.clone(),
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::HwDeviceCapabilities;
    use std::collections::BTreeSet;

    fn caps<I: IntoIterator<Item = &'static str>>(encoders: I) -> FfmpegCapabilities {
        FfmpegCapabilities {
            has_ffmpeg: true,
            available_encoders: encoders.into_iter().map(String::from).collect(),
            available_formats: BTreeSet::new(),
            error_message: None,
            ffmpeg_version: None,
            hw: HwDeviceCapabilities::default(),
        }
    }

    fn caps_with_hw<I: IntoIterator<Item = &'static str>>(
        encoders: I,
        vaapi_device: Option<&str>,
        vulkan: bool,
    ) -> FfmpegCapabilities {
        FfmpegCapabilities {
            has_ffmpeg: true,
            available_encoders: encoders.into_iter().map(String::from).collect(),
            available_formats: BTreeSet::new(),
            error_message: None,
            ffmpeg_version: None,
            hw: HwDeviceCapabilities {
                vaapi_device: vaapi_device.map(String::from),
                vulkan_available: vulkan,
            },
        }
    }

    /// Linux AV1 encoder list (from `ffmpeg -encoders` on Linux).
    const LINUX_AV1: &[&str] = &[
        "libaom-av1",
        "librav1e",
        "libsvtav1",
        "av1_nvenc",
        "av1_qsv",
        "av1_vaapi",
        "av1_vulkan",
    ];

    /// Windows AV1 encoder list.
    const WINDOWS_AV1: &[&str] = &["libaom-av1", "av1_nvenc", "av1_qsv", "av1_amf"];

    fn strs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    #[test]
    fn test_static_chain_orders_hardware_first() {
        assert_eq!(
            strs(&static_encoder_chain("av1")),
            vec![
                "av1_nvenc",
                "av1_qsv",
                "av1_amf",
                "av1_vaapi",
                "av1_vulkan",
                "libsvtav1",
                "libaom-av1",
                "librav1e",
            ]
        );
        assert_eq!(
            strs(&static_encoder_chain("h265")),
            vec![
                "hevc_nvenc",
                "hevc_qsv",
                "hevc_amf",
                "hevc_mf",
                "hevc_vaapi",
                "hevc_vulkan",
                "hevc_v4l2m2m",
                "libx265",
            ]
        );
        assert_eq!(
            strs(&static_encoder_chain("h264")),
            vec![
                "h264_nvenc",
                "h264_qsv",
                "h264_amf",
                "h264_mf",
                "h264_vaapi",
                "h264_vulkan",
                "h264_v4l2m2m",
                "libx264",
            ]
        );
        assert_eq!(
            strs(&static_encoder_chain("prores")),
            vec!["prores_ks", "prores_aw"]
        );
        assert_eq!(strs(&static_encoder_chain("dnxhd")), vec!["dnxhd"]);
    }

    #[test]
    fn test_resolve_chain_filters_availability_and_keeps_priority() {
        // av1_vaapi / av1_vulkan are in both the registry and the encoder
        // list, but no hw device is available → they must be filtered out.
        let c = caps(LINUX_AV1.iter().copied());
        assert_eq!(
            strs(&resolve_encoder_chain("av1", &c)),
            vec![
                "av1_nvenc",
                "av1_qsv",
                "libsvtav1",
                "libaom-av1",
                "librav1e"
            ]
        );
    }

    #[test]
    fn test_resolve_chain_includes_vaapi_when_device_available() {
        let c = caps_with_hw(
            ["av1_vaapi", "libsvtav1", "pcm_s24le"],
            Some("/dev/dri/renderD128"),
            false,
        );
        assert_eq!(
            strs(&resolve_encoder_chain("av1", &c)),
            vec!["av1_vaapi", "libsvtav1"]
        );
    }

    #[test]
    fn test_resolve_chain_includes_vulkan_when_available() {
        let c = caps_with_hw(["av1_vulkan", "libsvtav1", "pcm_s24le"], None, true);
        assert_eq!(
            strs(&resolve_encoder_chain("av1", &c)),
            vec!["av1_vulkan", "libsvtav1"]
        );
    }

    #[test]
    fn test_resolve_chain_excludes_vaapi_when_device_not_available() {
        let c = caps_with_hw(["av1_vaapi", "libsvtav1", "pcm_s24le"], None, false);
        assert_eq!(strs(&resolve_encoder_chain("av1", &c)), vec!["libsvtav1"]);
    }

    #[test]
    fn test_resolve_chain_windows_av1() {
        let c = caps(WINDOWS_AV1.iter().copied());
        assert_eq!(
            strs(&resolve_encoder_chain("av1", &c)),
            vec!["av1_nvenc", "av1_qsv", "av1_amf", "libaom-av1"]
        );
    }

    #[test]
    fn test_resolve_chain_software_only() {
        let c = caps(["libsvtav1"]);
        assert_eq!(strs(&resolve_encoder_chain("av1", &c)), vec!["libsvtav1"]);
    }

    #[test]
    fn test_resolve_chain_empty_when_none_available() {
        let c = caps(["libx264"]);
        assert!(resolve_encoder_chain("av1", &c).is_empty());
    }

    #[test]
    fn test_static_chain_unknown_codec_passthrough() {
        assert_eq!(strs(&static_encoder_chain("weird")), vec!["weird"]);
    }

    #[test]
    fn test_codec_supports_container_matrix() {
        assert!(codec_supports_container("av1", "mkv"));
        assert!(codec_supports_container("av1", "mp4"));
        assert!(!codec_supports_container("av1", "mxf"));
        assert!(codec_supports_container("prores", "mov"));
        assert!(codec_supports_container("prores", "mkv"));
        assert!(!codec_supports_container("prores", "mp4"));
        assert!(codec_supports_container("dnxhd", "mxf"));
        assert!(!codec_supports_container("dnxhd", "mp4"));
        // ffmpeg ≥ 8's mxf muxer rejects HEVC (libx265 and hevc_nvenc both
        // fail at muxer-header time; 2026-11-29 runtime evidence on 8.0.1).
        assert!(!codec_supports_container("h265", "mxf"));
        // h264 in mxf is fine (libx264 and h264_nvenc verified 2026-11-29).
        assert!(codec_supports_container("h264", "mxf"));
        assert!(!codec_supports_container("unknown", "mkv"));
    }

    #[test]
    fn test_av1_container_matrix_excludes_mov() {
        // ffmpeg ≥ 8's movenc refuses AV1 ("av1 only supported in MP4 and
        // AVIF"): planning av1 into mov fails at muxer-header time for
        // every encoder candidate, so the registry must not offer the pair.
        assert!(!codec_supports_container("av1", "mov"));
        assert!(codec_supports_container("av1", "mkv"));
        assert!(codec_supports_container("av1", "mp4"));
    }

    #[test]
    fn test_av1_dropdown_not_offered_for_mov() {
        // Even with AV1 encoders installed, mov must not offer av1; mp4
        // and mkv still do.
        let c = caps(["libsvtav1", "pcm_s24le"]);
        let ids = |container: &str| -> Vec<String> {
            available_video_codecs(container, &c)
                .into_iter()
                .map(|(k, _, _)| k)
                .collect()
        };
        assert!(
            !ids("mov").iter().any(|k| k == "av1"),
            "av1 must not be offered for mov"
        );
        assert!(ids("mp4").iter().any(|k| k == "av1"));
        assert!(ids("mkv").iter().any(|k| k == "av1"));
    }

    #[test]
    fn test_available_video_codecs_for_container() {
        // mov: prores, dnxhd, h264, h265 — av1 excluded by the registry
        // (ffmpeg ≥ 8 movenc rejects it); only h264/h265 have candidates
        let c = caps(["libx264", "libx265", "pcm_s24le"]);
        let available = available_video_codecs("mov", &c);
        let ids: Vec<&str> = available.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(ids, vec!["h264", "h265"]);
    }

    #[test]
    fn test_available_video_codecs_excludes_codec_without_candidates() {
        // av1 listed in mkv but no AV1 encoder installed
        let c = caps(["libx264"]);
        let available = available_video_codecs("mkv", &c);
        let ids: Vec<&str> = available.iter().map(|(k, _, _)| k.as_str()).collect();
        assert!(!ids.contains(&"av1"));
        assert!(ids.contains(&"h264"));
    }

    #[test]
    fn test_normalize_video_codec() {
        // Already codec ids
        assert_eq!(normalize_video_codec("av1"), "av1");
        assert_eq!(normalize_video_codec("h264"), "h264");
        // Legacy concrete encoder names
        assert_eq!(normalize_video_codec("libsvtav1"), "av1");
        assert_eq!(normalize_video_codec("libx264"), "h264");
        assert_eq!(normalize_video_codec("libx265"), "h265");
        assert_eq!(normalize_video_codec("prores_ks"), "prores");
        assert_eq!(normalize_video_codec("dnxhd"), "dnxhd");
        // VAAPI / Vulkan names (now in the registry but also caught by prefix)
        assert_eq!(normalize_video_codec("h264_vaapi"), "h264");
        assert_eq!(normalize_video_codec("hevc_vaapi"), "h265");
        assert_eq!(normalize_video_codec("av1_vulkan"), "av1");
        // Unknown passthrough
        assert_eq!(normalize_video_codec("mystery"), "mystery");
    }

    #[test]
    fn test_candidate_and_codec_args() {
        assert_eq!(candidate_args("libx264"), YUV420P);
        assert_eq!(candidate_args("av1_nvenc"), NO_ARGS);
        assert_eq!(candidate_args("av1_vaapi"), NO_ARGS);
        assert_eq!(candidate_args("nonexistent"), NO_ARGS);
        assert_eq!(codec_args("h265"), &[("tag:v", "hvc1")]);
        assert_eq!(codec_args("h264"), NO_ARGS);
    }

    #[test]
    fn test_encoder_class() {
        assert_eq!(encoder_class("av1_nvenc"), Some(EncoderClass::Hardware));
        assert_eq!(encoder_class("av1_vaapi"), Some(EncoderClass::Hardware));
        assert_eq!(encoder_class("av1_vulkan"), Some(EncoderClass::Hardware));
        assert_eq!(encoder_class("libsvtav1"), Some(EncoderClass::Software));
        assert_eq!(encoder_class("nope"), None);
    }

    #[test]
    fn test_find_candidate_and_hw_frames() {
        let cand = find_candidate("av1_vaapi").unwrap();
        assert_eq!(cand.name, "av1_vaapi");
        assert_eq!(cand.hw_frames, Some(HwFramePath::Vaapi));

        let cand = find_candidate("hevc_vulkan").unwrap();
        assert_eq!(cand.name, "hevc_vulkan");
        assert_eq!(cand.hw_frames, Some(HwFramePath::Vulkan));

        assert_eq!(find_candidate("no_such_encoder"), None);
        assert_eq!(hw_frames_for("av1_nvenc"), None);
        assert_eq!(hw_frames_for("no_such_encoder"), None);
    }

    #[test]
    fn test_describe_chain() {
        let c = caps(["av1_nvenc", "libsvtav1"]);
        assert_eq!(
            describe_chain("av1", &c),
            "av1_nvenc (hardware) → libsvtav1"
        );
        let empty = caps(["libx264"]);
        assert!(describe_chain("av1", &empty).contains("no available encoder"));
    }

    #[test]
    fn test_supported_video_codecs_ids_unique() {
        let mut ids: Vec<&str> = supported_video_codecs().iter().map(|(k, _)| *k).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), supported_video_codecs().len());
    }

    #[test]
    fn test_available_video_codecs_hw_flag() {
        let c = caps(["av1_nvenc", "libsvtav1", "pcm_s24le", "matroska"]);
        let available = available_video_codecs("mkv", &c);
        let av1 = available.iter().find(|(k, _, _)| k == "av1").unwrap();
        assert!(av1.2, "av1 has a working hardware encoder (av1_nvenc)");
        // h264 only has libx264 (software) → no HW availability
        let c2 = caps(["libx264", "pcm_s24le"]);
        let available2 = available_video_codecs("mp4", &c2);
        let h264 = available2.iter().find(|(k, _, _)| k == "h264").unwrap();
        assert!(!h264.2, "h264 has only a software encoder here");
    }
}
