use std::collections::HashMap;
use std::fs;
use std::io::{Error, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate};
use log::{debug, info, warn};

use crate::device_name;
pub use crate::device_name::DeviceNameSource;
#[cfg(target_os = "linux")]
use crate::subprocess::no_window_command;

/// Extract drive letters from a `GetLogicalDrives` bitmask (bit 0 = 'A').
/// Platform-independent so the parsing logic is unit-testable off-Windows.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn drive_letters_from_mask(mask: u32) -> Vec<char> {
    (0..26u32)
        .filter(|i| (mask >> i) & 1 == 1)
        .map(|i| char::from_u32(b'A' as u32 + i).unwrap_or('?'))
        .collect()
}

// ── Windows drive enumeration helper ─────────────────────────────────

#[cfg(target_os = "windows")]
mod win_driver {
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem;
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE,
        DRIVE_REMOVABLE as WIN32_DRIVE_REMOVABLE, DRIVE_UNKNOWN,
    };

    pub struct DriveCandidate {
        pub letter: char,
        pub kind: u32,
        pub root: PathBuf,
    }

    pub fn enumerate() -> Vec<DriveCandidate> {
        let mut candidates = Vec::new();
        let mask = unsafe { FileSystem::GetLogicalDrives() };
        if mask == 0 {
            return candidates;
        }
        for letter in super::drive_letters_from_mask(mask) {
            let root = format!("{}:\\", letter);
            let root_wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
            let kind = unsafe { FileSystem::GetDriveTypeW(root_wide.as_ptr()) };
            candidates.push(DriveCandidate {
                letter,
                kind,
                root: PathBuf::from(root),
            });
        }
        candidates
    }

    pub const DRIVE_REMOVABLE: u32 = WIN32_DRIVE_REMOVABLE;

    pub fn drive_type_name(kind: u32) -> &'static str {
        match kind {
            DRIVE_UNKNOWN => "unknown",
            DRIVE_NO_ROOT_DIR => "no_root_dir",
            WIN32_DRIVE_REMOVABLE => "removable",
            DRIVE_FIXED => "fixed",
            DRIVE_REMOTE => "remote",
            DRIVE_CDROM => "cdrom",
            DRIVE_RAMDISK => "ramdisk",
            _ => "invalid",
        }
    }
}

/// Buffer size for file copy (1 MiB).
const COPY_BUF_SIZE: usize = 1 << 20;

/// Target platform for pure I/O error classification (testable off-platform).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Unix,
    Windows,
}

/// Which I/O operation produced a copy error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOp {
    SourceOpen,
    SourceRead,
    DestCreate,
    DestWrite,
    DestSync,
    DestRename,
}

/// Typed verification failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyFailure {
    SizeMismatch { expected: u64, actual: u64 },
    Checksum,
    Io(String),
}

/// Errors from [`copy_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyError {
    Io(String),
    Cancelled,
    SourceMissing(String),
    CardGone(String),
    CardSwapped(String),
    SourceUnreadable {
        detail: String,
        corruption_hint: bool,
    },
    DestinationUnavailable(String),
    Transient(String),
    ChangedSinceScan {
        expected: u64,
        actual: u64,
    },
    VerifyFailed(VerifyFailure),
}

impl CopyError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, CopyError::Cancelled)
    }

    /// True when retrying the whole file may succeed (e.g. transient lock or card busy).
    pub fn retryable(&self) -> bool {
        matches!(self, CopyError::Transient(_))
    }

    /// Actionable user-facing message for display boundaries (Error-Handling R3).
    pub fn user_message(&self) -> String {
        match self {
            CopyError::Io(s) => s.clone(),
            CopyError::Cancelled => "cancelled".to_string(),
            CopyError::SourceMissing(detail) => format!("source file missing: {}", detail),
            CopyError::CardGone(_) => {
                "card removed or being checked by the system — re-insert, wait, Rescan".to_string()
            }
            CopyError::CardSwapped(_) => {
                "a different card is now mounted at this path — Rescan".to_string()
            }
            CopyError::SourceUnreadable {
                detail,
                corruption_hint: true,
            } => format!(
                "{} — the card's file system is damaged — run chkdsk / fsck before recording to it again",
                detail
            ),
            CopyError::SourceUnreadable {
                detail,
                corruption_hint: false,
            } => detail.clone(),
            CopyError::DestinationUnavailable(detail) => {
                format!("destination cannot take the file: {}", detail)
            }
            CopyError::Transient(detail) => detail.clone(),
            CopyError::ChangedSinceScan { expected, actual } => format!(
                "file changed since scan (expected {} bytes, found {} bytes) — Rescan",
                expected, actual
            ),
            CopyError::VerifyFailed(VerifyFailure::SizeMismatch { expected, actual }) => format!(
                "verification failed: size mismatch (expected {} bytes, got {})",
                expected, actual
            ),
            CopyError::VerifyFailed(VerifyFailure::Checksum) => {
                "verification failed: checksum mismatch".to_string()
            }
            CopyError::VerifyFailed(VerifyFailure::Io(s)) => {
                format!("verification failed: {}", s)
            }
        }
    }
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

/// Pure I/O error classifier for copy operations. `Platform` is a parameter so
/// Windows error codes are unit-tested on Linux and vice versa.
pub(crate) fn classify_copy_io(
    op: CopyOp,
    raw_os_error: Option<i32>,
    kind: std::io::ErrorKind,
    platform: Platform,
    source_available: bool,
    detail: String,
) -> CopyError {
    match op {
        CopyOp::SourceOpen | CopyOp::SourceRead => {
            if kind == std::io::ErrorKind::NotFound {
                return if !source_available {
                    CopyError::CardGone(detail)
                } else {
                    CopyError::SourceMissing(detail)
                };
            }
            let is_corruption_code = matches!(
                (platform, raw_os_error),
                (Platform::Unix, Some(5 | 116 | 117 | 123))
                    | (Platform::Windows, Some(23 | 1117 | 1392 | 1393))
            );
            if is_corruption_code {
                return CopyError::SourceUnreadable {
                    detail,
                    corruption_hint: true,
                };
            }
            if platform == Platform::Windows && matches!(raw_os_error, Some(21 | 32))
                || (platform == Platform::Windows
                    && op == CopyOp::SourceOpen
                    && raw_os_error == Some(5))
            {
                return CopyError::Transient(detail);
            }
            CopyError::SourceUnreadable {
                detail,
                corruption_hint: false,
            }
        }
        CopyOp::DestCreate | CopyOp::DestWrite | CopyOp::DestSync | CopyOp::DestRename => {
            if platform == Platform::Windows
                && matches!(op, CopyOp::DestCreate | CopyOp::DestRename)
                && matches!(raw_os_error, Some(5 | 21 | 32))
            {
                return CopyError::Transient(detail);
            }
            CopyError::DestinationUnavailable(detail)
        }
    }
}

/// Maximum depth when scanning a card for media files.
const CARD_SCAN_DEPTH: usize = 6;

/// Maximum files to enumerate on a card.
const MAX_CARD_FILES: usize = 10_000;

/// Per-scan timeout — if a single card scan (including all mount probes) takes
/// longer than this, remaining mounts are skipped.
const CARD_SCAN_BUDGET: Duration = Duration::from_secs(120);

// ── Public types ────────────────────────────────────────────────────────

/// Information about a single media file found on a card.
#[derive(Debug, Clone, PartialEq)]
pub struct OffloadFileInfo {
    /// Full filesystem path.
    pub path: PathBuf,
    /// File name for display.
    pub name: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// File modification time (recording date/time) in local time, if available.
    pub modified: Option<DateTime<Local>>,
}

/// Sanitise a user-supplied folder component (device folder name or date subfolder).
///
/// - Trims leading/trailing whitespace.
/// - Returns `None` for empty strings, `.`, or `..` (caller keeps previous value).
/// - Replaces path separators (`/`, `\`) and control characters with `_`.
/// - Appends `_` to Windows-reserved device names (`CON`, `PRN`, `AUX`, `NUL`,
///   `COM1`–`COM9`, `LPT1`–`LPT9`, case-insensitive, with or without extension).
/// - Caps at 80 Unicode scalar values on a char boundary.
pub fn sanitize_folder_component(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }

    let mut sanitized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '/' || ch == '\\' || ch.is_control() {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
        if sanitized.chars().count() >= 80 {
            break;
        }
    }

    let trimmed_after = sanitized.trim();
    if trimmed_after.is_empty() || trimmed_after == "." || trimmed_after == ".." {
        return None;
    }

    let stem = trimmed_after.split('.').next().unwrap_or(trimmed_after);
    let upper = stem.to_ascii_uppercase();
    let is_windows_reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );

    let mut result = trimmed_after.to_string();
    if is_windows_reserved {
        if let Some(dot_pos) = result.find('.') {
            result.insert(dot_pos, '_');
        } else {
            result.push('_');
        }
        // Re-cap at 80 chars if suffix pushed over.
        if result.chars().count() > 80 {
            result = result.chars().take(80).collect();
        }
    }

    Some(result)
}

/// Classification of a non-fatal scan issue encountered while enumerating a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanIssueKind {
    DirectoryUnreadable,
    EntryUnreadable,
    MetadataUnavailable,
}

/// A single problem encountered during a card scan (surfaced in the UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadScanIssue {
    pub path: PathBuf,
    pub kind: ScanIssueKind,
    pub detail: String,
}

/// Minimal directory entry metadata returned by the injectable `list_dir` seam.
pub struct DirEntryInfo {
    pub path: PathBuf,
    pub file_name: std::ffi::OsString,
    pub file_type: std::io::Result<fs::FileType>,
}

/// Result of scanning a card root: discovered media files plus any non-fatal issues.
#[derive(Debug, Default)]
pub struct ScanOutcome {
    pub files: Vec<OffloadFileInfo>,
    pub issues: Vec<OffloadScanIssue>,
}

/// Volume identity of a mounted card, used to detect a swapped card before copying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardIdentity {
    /// Device id (`MetadataExt::dev()`) on Unix, volume serial on Windows.
    pub volume_id: u64,
    /// Optional block device path on Linux (e.g. `/dev/sdc1`).
    pub source_device: Option<String>,
}

/// Probe the current volume identity of `mount` (best-effort).
pub fn probe_card_identity(mount: &Path) -> Option<CardIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(mount).ok()?;
        Some(CardIdentity {
            volume_id: meta.dev(),
            source_device: None,
        })
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
        let wide: Vec<u16> = mount
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut vol_root = vec![0u16; 260];
        let root_ok = unsafe {
            GetVolumePathNameW(wide.as_ptr(), vol_root.as_mut_ptr(), vol_root.len() as u32)
        };
        if root_ok == 0 {
            return None;
        }
        let mut serial: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                vol_root.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ok != 0 {
            Some(CardIdentity {
                volume_id: serial as u64,
                source_device: None,
            })
        } else {
            None
        }
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = mount;
        None
    }
}

/// Per-device copy specification for [`run_offload_copy_job_for_devices`].
#[derive(Debug, Clone)]
pub struct DeviceCopySpec {
    pub name: String,
    pub plans: Vec<CopyPlanItem>,
    pub mount_root: Option<PathBuf>,
    pub expected_identity: Option<CardIdentity>,
}

/// Information about a detected media card.
#[derive(Debug, Clone, PartialEq)]
pub struct SdCardInfo {
    /// Mount point of the card (e.g. `/run/media/viktoria/EOS_DIGITAL`).
    pub mount: PathBuf,
    /// Volume label (best-effort; may be empty).
    pub volume_label: String,
    /// Resolved device folder name (user-editable in the snapshot).
    pub device_name: String,
    /// Source of the device name.
    pub name_source: DeviceNameSource,
    /// Number of media files found on the card.
    pub media_file_count: usize,
    /// Total size in bytes of all media files.
    pub total_bytes: u64,
    /// Per-file metadata collected during scan.
    pub files: Vec<OffloadFileInfo>,
    /// Per-file selection (aligned with `files`). Filled by engine on scan.
    pub selected: Vec<bool>,
    /// Number of selected files (engine-derived, updated on selection changes).
    pub selected_count: usize,
    /// Total bytes of selected files (engine-derived).
    pub selected_bytes: u64,
    /// Non-fatal issues encountered while scanning this card.
    pub issues: Vec<OffloadScanIssue>,
    /// Whether the volume's dirty bit is set (Windows `FSCTL_IS_VOLUME_DIRTY`).
    pub volume_dirty: Option<bool>,
    /// Volume identity captured at scan time (None in synthetic test fixtures).
    pub identity: Option<CardIdentity>,
}

/// Per-device copy totals captured from the plans at `StartOffload`.
#[derive(Debug, Clone, PartialEq)]
pub struct OffloadDeviceTotals {
    pub name: String,
    pub files_total: usize,
    pub bytes_total: u64,
}

/// One file-level failure recorded during an offload copy run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadFileFailure {
    pub device: String,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub error: CopyError,
}

/// Outcome summary of the most recent offload run, composed by the engine
/// when the copy job finishes. Distinguishes full success from partial
/// (per-device / per-file failures) and from user cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OffloadRunSummary {
    /// Devices whose files were fully copied and verified.
    pub completed_devices: Vec<String>,
    /// Devices that failed mid-copy (named, in plan order).
    pub failed_devices: Vec<String>,
    /// Individual files that failed to copy or verify.
    pub failures: Vec<OffloadFileFailure>,
    /// Non-fatal warnings collected during the run (e.g. incomplete scan, renamed destination).
    pub warnings: Vec<String>,
    /// True when the run ended because the user cancelled it.
    pub cancelled: bool,
}

/// Published snapshot of the entire offload subsystem.
#[derive(Debug, Clone, PartialEq)]
pub struct OffloadSnapshot {
    /// Detected cards from the most recent scan.
    pub cards: Vec<SdCardInfo>,
    /// User-chosen parent directory (base folder for ISO-date subfolder).
    pub parent_folder: Option<PathBuf>,
    /// Editable folder name (defaults to today's ISO date).
    pub parent_name: String,
    /// Per-device totals captured from copy plans at StartOffload.
    pub device_totals: Vec<OffloadDeviceTotals>,
    /// Device names that have been fully offloaded this session.
    pub completed_devices: Vec<String>,
    /// The last parent folder that was written to (for converter auto-switch).
    pub last_offload_parent: Option<PathBuf>,
    /// Monotonically increasing version — increment on each offload completion.
    pub last_offload_version: u64,
    /// Global error message (e.g. no parent folder set).
    pub error: Option<String>,
    /// Typed counterpart of [`OffloadSnapshot::error`] for the offload
    /// start-guard branches (no cards / no parent folder / plan failure).
    /// Cleared wherever `error` is cleared for those branches.
    pub plan_error: Option<OffloadPlanError>,
    /// Per-file durations (seconds) for offload-scope files (card contents),
    /// probed asynchronously after scan. Keyed by full file path; value is
    /// `None` when probing failed or is pending. Separate from the
    /// converter-scope `AppStateSnapshot::file_durations` (different
    /// clearing points: `OffloadScan` vs `ProbeFileDurations`).
    pub file_durations: HashMap<PathBuf, Option<f64>>,
    /// Monotonically increasing version — incremented on each duration insertion.
    pub durations_version: u64,
    /// Outcome summary of the most recent copy run; `None` while no run has
    /// finished since the last `StartOffload`.
    pub run_summary: Option<OffloadRunSummary>,
    /// The recording day (ISO date) the post-scan default selection covers,
    /// if any — explains to the user why only part of a card's files are
    /// pre-selected. Cleared when the user overrides the selection manually.
    pub selected_day: Option<String>,
}

impl OffloadSnapshot {
    pub fn initial() -> Self {
        OffloadSnapshot {
            cards: Vec::new(),
            parent_folder: None,
            parent_name: default_parent_name(),
            device_totals: Vec::new(),
            completed_devices: Vec::new(),
            last_offload_parent: None,
            last_offload_version: 0,
            error: None,
            plan_error: None,
            file_durations: HashMap::new(),
            durations_version: 0,
            run_summary: None,
            selected_day: None,
        }
    }
}

/// Shared cell for scan progress: the scan thread writes per-drive messages,
/// the engine forwards them into the scan job's `ProgressTracker`, which is
/// polled each tick and published as `jobs[OffloadScan].message`.
pub struct ScanProgress {
    inner: Arc<Mutex<Option<String>>>,
    forward: Option<Box<dyn Fn(String) + Send + Sync>>,
}

impl ScanProgress {
    pub fn new() -> Self {
        ScanProgress {
            inner: Arc::new(Mutex::new(None)),
            forward: None,
        }
    }

    /// Create a ScanProgress that also calls `f` on every `set()`.
    /// Used to forward per-drive scan messages to a ProgressTracker.
    pub fn with_forward<F>(f: F) -> Self
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        ScanProgress {
            inner: Arc::new(Mutex::new(None)),
            forward: Some(Box::new(f)),
        }
    }

    pub fn set(&self, msg: String) {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg.clone());
        if let Some(ref forward) = self.forward {
            forward(msg);
        }
    }

    pub fn clear(&self) {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn read(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Default for ScanProgress {
    fn default() -> Self {
        Self::new()
    }
}

/// Verification mode for copied files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyMode {
    /// Compare source and destination file sizes.
    SizeOnly,
    /// Hash bytes written with xxh3-128 and re-read the synced temp file before rename.
    Checksum,
}

// ── A single copy item ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CopyPlanItem {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub size: u64,
}

// ── Default parent name (ISO date) ─────────────────────────────────────

/// Default parent subfolder name: today's date in ISO 8601 format.
pub fn default_parent_name() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

// ── Media file check ────────────────────────────────────────────────────

/// Returns true if `path` has a recognised media extension.
pub fn is_media_file(path: &Path) -> bool {
    crate::media_ext::is_video(path) || crate::media_ext::is_audio(path)
}

// ── Card detection ──────────────────────────────────────────────────────

/// Detect media cards, optionally reporting per-drive progress into the
/// given `ScanProgress` (whose `set()` forwards to `ctx.progress` when
/// called from `run_offload_scan_job`).
#[cfg(target_os = "linux")]
pub fn detect_cards_with_progress(progress: Option<&ScanProgress>) -> Vec<SdCardInfo> {
    let deadline = Instant::now() + CARD_SCAN_BUDGET;
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let sys_root = Path::new("/sys");

    // 1. Detect already-mounted cards.
    let mut cards = detect_cards_from_mounts(&mounts, sys_root, deadline, progress);

    // 2. Find unmounted card-like partitions and try to auto-mount.
    let unmounted = find_unmounted_card_partitions(&mounts, sys_root);
    for dev_name in &unmounted {
        if Instant::now() >= deadline {
            warn!(
                "detect_cards: budget exceeded — skipping auto-mount of /dev/{}",
                dev_name
            );
            break;
        }
        let dev_path = format!("/dev/{}", dev_name);
        if let Some(p) = progress {
            p.set(format!("Mounting /dev/{dev_name}…"));
        }
        match udisks_mount(&dev_path) {
            Ok(Some(mount_point)) => {
                info!(
                    "Auto-mounted {} at {:?} via udisksctl",
                    dev_path, mount_point
                );
                let updated_mounts =
                    fs::read_to_string("/proc/mounts").unwrap_or_else(|_| mounts.clone());
                let new_cards =
                    detect_cards_from_mounts(&updated_mounts, sys_root, deadline, progress);
                let existing: std::collections::HashSet<PathBuf> =
                    cards.iter().map(|c| c.mount.clone()).collect();
                for c in new_cards {
                    if !existing.contains(&c.mount) {
                        cards.push(c);
                    }
                }
            }
            Ok(None) => {
                info!(
                    "Found unmounted removable /dev/{} — udisksctl auto-mount \
                     returned no mount point; consider mounting manually",
                    dev_name
                );
            }
            Err(e) => {
                info!(
                    "Found unmounted removable /dev/{} but could not auto-mount: \
                     {} (is udisks2 installed? Try: udisksctl mount -b /dev/{})",
                    dev_name, e, dev_name
                );
            }
        }
    }

    cards
}

/// Collect the set of mounted `/dev/…` paths from `/proc/mounts` content.
fn collect_mounted_devices(mounts_content: &str) -> std::collections::HashSet<String> {
    let mut mounted = std::collections::HashSet::new();
    for line in mounts_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let device = parts[0];
        if device.starts_with("/dev/") {
            mounted.insert(device.to_string());
        }
    }
    mounted
}

/// Walk `/sys/class/block` for card-like device partitions that are not
/// listed in the given mounts content. Returns a list of partition device
/// names (e.g. `sdb1`, `mmcblk0p1`).
fn find_unmounted_card_partitions(mounts_content: &str, sys_root: &Path) -> Vec<String> {
    let mounted = collect_mounted_devices(mounts_content);
    let mut result = Vec::new();

    let block_dir = sys_root.join("class").join("block");
    let entries = match fs::read_dir(&block_dir) {
        Ok(e) => e,
        Err(_) => return result,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = match name.to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        // Skip loop, dm-, md, zram, nbd — never physical cards.
        if name_str.starts_with("loop")
            || name_str.starts_with("dm-")
            || name_str.starts_with("md")
            || name_str.starts_with("zram")
            || name_str.starts_with("nbd")
        {
            continue;
        }

        let full_dev = format!("/dev/{}", name_str);
        if mounted.contains(&full_dev) {
            continue;
        }

        // Only consider partitions (have `partition` sysfs attribute).
        let part_path = block_dir.join(&name_str).join("partition");
        if !part_path.exists() {
            continue;
        }

        // Size check: must be > 0 (ignore empty card slots).
        let size_path = block_dir.join(&name_str).join("size");
        let size_ok = fs::read_to_string(&size_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|sz| sz > 0)
            .unwrap_or(false);
        if !size_ok {
            continue;
        }

        // Card-like check.
        if !is_card_like_device(&full_dev, sys_root) {
            continue;
        }

        result.push(name_str);
    }

    result
}

/// Per-mount timeout — a single hung `udisksctl` must not stall the scan
/// thread past this (the outer `CARD_SCAN_BUDGET` is only checked between
/// mounts).
const UDISKS_MOUNT_TIMEOUT: Duration = Duration::from_secs(15);

/// Try to mount a block device via `udisksctl mount`.
/// Returns the mount point on success, `Ok(None)` if the device was already
/// mounted (so we shouldn't retry), or `Err` on failure.
#[cfg(target_os = "linux")]
fn udisks_mount(dev_path: &str) -> std::io::Result<Option<PathBuf>> {
    udisks_mount_with_retry(
        dev_path,
        &mut |args| {
            let mut cmd = no_window_command("udisksctl");
            cmd.args(args)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            crate::subprocess::run_output_with_timeout(&mut cmd, UDISKS_MOUNT_TIMEOUT)
        },
        &mut || fs::read_to_string("/proc/mounts").unwrap_or_default(),
        &mut std::thread::sleep,
    )
}

/// Retry wrapper around [`udisks_mount_with`]: retries up to 3 times on
/// `Err` or `Ok(None)` with 200 ms / 500 ms / 1 s backoff, re-reading
/// `/proc/mounts` after each attempt so a mount completed by udisks or the
/// desktop automounter counts as success.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn udisks_mount_with_retry(
    dev_path: &str,
    runner: &mut dyn FnMut(
        &[String],
    )
        -> Result<std::process::Output, crate::subprocess::SubprocessFailure>,
    read_mounts: &mut dyn FnMut() -> String,
    sleep_fn: &mut dyn FnMut(Duration),
) -> std::io::Result<Option<PathBuf>> {
    const DELAYS: [Duration; 3] = [
        Duration::from_millis(200),
        Duration::from_millis(500),
        Duration::from_secs(1),
    ];
    let needle = format!("{} ", dev_path);
    let mut last_err: Option<std::io::Error> = None;

    let total_attempts = DELAYS.len() + 1;
    for attempt in 0..total_attempts {
        match udisks_mount_with(dev_path, runner) {
            Ok(Some(mp)) => return Ok(Some(mp)),
            Ok(None) => {
                if let Some(mp) = find_mount_for_device(&read_mounts(), &needle) {
                    return Ok(Some(mp));
                }
            }
            Err(e) => {
                if let Some(mp) = find_mount_for_device(&read_mounts(), &needle) {
                    return Ok(Some(mp));
                }
                last_err = Some(e);
            }
        }
        if let Some(&delay) = DELAYS.get(attempt) {
            sleep_fn(delay);
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn find_mount_for_device(mounts_content: &str, needle: &str) -> Option<PathBuf> {
    for line in mounts_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[0] == needle.trim_end() {
            let bytes = decode_mount_field(parts[1]);
            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt;
                return Some(PathBuf::from(OsStr::from_bytes(&bytes)));
            }
            #[cfg(not(unix))]
            {
                return Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    None
}

/// Injectable-runner variant of [`udisks_mount`] for testability; also holds
/// the shared exit-status/mountpoint parsing.
fn udisks_mount_with(
    dev_path: &str,
    runner: &mut dyn FnMut(
        &[String],
    )
        -> Result<std::process::Output, crate::subprocess::SubprocessFailure>,
) -> std::io::Result<Option<PathBuf>> {
    let args = ["mount".to_string(), "-b".to_string(), dev_path.to_string()];
    let output = runner(&args).map_err(|e| Error::other(e.to_string()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::other(stderr.trim().to_string()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // udisksctl prints: "Mounted /dev/sdb1 at /run/media/viktoria/disk"
    if let Some(pos) = stdout.find(" at ") {
        let path_str = stdout[pos + 4..].trim();
        let mp = PathBuf::from(path_str);
        if mp.is_dir() {
            return Ok(Some(mp));
        }
    }
    Ok(None)
}

/// Fallback for non-Linux: enumerate common mount roots.
/// Reports per-drive progress into `progress` when provided.
#[cfg(not(target_os = "linux"))]
pub fn detect_cards_with_progress(progress: Option<&ScanProgress>) -> Vec<SdCardInfo> {
    let deadline = Instant::now() + CARD_SCAN_BUDGET;
    let mut cards = Vec::new();
    let start = std::time::Instant::now();

    #[cfg(target_os = "windows")]
    scan_windows_drives(&mut cards, deadline, progress);

    #[cfg(target_os = "macos")]
    scan_macos_volumes(&mut cards, deadline, progress);

    info!(
        "Card scan finished in {:.2?}: {} card(s)",
        start.elapsed(),
        cards.len()
    );
    cards
}

/// Windows arm of [`detect_cards_with_progress`]: probe each removable drive
/// found via `GetLogicalDrives` and append accepted cards to `cards`.
#[cfg(all(not(target_os = "linux"), target_os = "windows"))]
fn scan_windows_drives(
    cards: &mut Vec<SdCardInfo>,
    deadline: Instant,
    progress: Option<&ScanProgress>,
) {
    let candidates = win_driver::enumerate();
    info!(
        "Windows card scan: {} drive(s) detected via GetLogicalDrives",
        candidates.len()
    );
    for cand in &candidates {
        let tname = win_driver::drive_type_name(cand.kind);
        if cand.kind != win_driver::DRIVE_REMOVABLE {
            debug!("Skipping drive {}: type={}", cand.letter, tname);
            continue;
        }
        if Instant::now() >= deadline {
            warn!(
                "Windows card scan: budget exceeded — skipping drive {}",
                cand.letter
            );
            break;
        }
        if let Some(p) = progress {
            p.set(format!("Scanning drive {}:…", cand.letter));
        }
        debug!("Probing removable drive {}: {:?}", cand.letter, cand.root);
        if let Some(info) = classify_mount(&cand.root, &cand.root, deadline) {
            info!(
                "Drive {} → card: {} files, {} bytes, name='{}'",
                cand.letter, info.media_file_count, info.total_bytes, info.device_name
            );
            cards.push(info);
        } else {
            debug!("Drive {}: no media files found", cand.letter);
        }
    }
}

/// macOS arm of [`detect_cards_with_progress`]: probe each volume under
/// `/Volumes` and append accepted cards to `cards`.
#[cfg(all(not(target_os = "linux"), target_os = "macos"))]
fn scan_macos_volumes(
    cards: &mut Vec<SdCardInfo>,
    deadline: Instant,
    progress: Option<&ScanProgress>,
) {
    match fs::read_dir("/Volumes") {
        Ok(entries) => {
            for entry in entries.flatten() {
                let mp = entry.path();
                if !mp.is_dir() {
                    continue;
                }
                if Instant::now() >= deadline {
                    warn!("macOS card scan: budget exceeded — skipping {:?}", mp);
                    break;
                }
                if let Some(p) = progress {
                    let label = volume_label_for(&mp);
                    if label.is_empty() {
                        p.set(format!("Scanning {}…", mp.display()));
                    } else {
                        p.set(format!("Scanning drive {label} ({})…", mp.display()));
                    }
                }
                debug!("Probing macOS volume: {:?}", mp);
                if let Some(info) = classify_mount(&mp, &mp, deadline) {
                    info!(
                        "macOS volume {:?} → card: {} files, {} bytes, name='{}'",
                        mp, info.media_file_count, info.total_bytes, info.device_name
                    );
                    cards.push(info);
                } else {
                    debug!("macOS volume {:?}: no media files found", mp);
                }
            }
            info!("macOS /Volumes scan: {} volume(s) processed", cards.len());
        }
        Err(e) => {
            log::warn!("Cannot read /Volumes: {} — only real volumes skipped", e);
        }
    }
}

/// Parse `/proc/mounts` content and return detected cards.
/// `sys_root` is typically `/sys` on Linux.  `deadline` caps the overall
/// time budget for the mount probes.
fn detect_cards_from_mounts(
    mounts_content: &str,
    sys_root: &Path,
    deadline: Instant,
    progress: Option<&ScanProgress>,
) -> Vec<SdCardInfo> {
    let user = whoami_fallback();
    let (candidates, skipped) = mount_candidates(mounts_content, sys_root, user.as_deref());

    info!(
        "Linux mount scan: {} candidate(s), {} skipped",
        candidates.len(),
        skipped
    );

    let (cards, rejected, budget_exhausted) = probe_candidates(&candidates, deadline, progress);

    info!(
        "Mount scan complete: {} card(s), {} rejected{}",
        cards.len(),
        rejected,
        if budget_exhausted > 0 {
            format!(", {} budget-exhausted", budget_exhausted)
        } else {
            String::new()
        },
    );
    cards
}

/// Decode Linux `/proc/mounts` octal escape sequences (`\040`, `\011`, `\012`, `\134`).
/// Any other sequence stays literal.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn decode_mount_field(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(b' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push(b'\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push(b'\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push(b'\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Pure prefix for `/run/media/<user>/` mount matching; when `user` is `None`,
/// accepts any `/run/media/<user>/` mount.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn user_media_prefix(user: Option<&str>) -> String {
    match user {
        Some(u) if !u.is_empty() => format!("/run/media/{}/", u),
        _ => "/run/media/".to_string(),
    }
}

/// Pure set-difference helper: returns mount paths in `after` not present in `before`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn new_mount_paths(before: &[PathBuf], after: &[PathBuf]) -> Vec<PathBuf> {
    let seen: std::collections::HashSet<&Path> = before.iter().map(|p| p.as_path()).collect();
    after
        .iter()
        .filter(|p| !seen.contains(p.as_path()))
        .cloned()
        .collect()
}

/// Pure filter chain over `/proc/mounts` content: keep real-device mounts
/// under recognised media roots that look like removable cards. Returns the
/// candidate mount points and the number of skipped lines.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mount_candidates(
    mounts_content: &str,
    sys_root: &Path,
    user: Option<&str>,
) -> (Vec<PathBuf>, u32) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut skipped = 0u32;

    for line in mounts_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let device_bytes = decode_mount_field(parts[0]);
        let mount_bytes = decode_mount_field(parts[1]);
        let device = String::from_utf8_lossy(&device_bytes);
        let mp: PathBuf = {
            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt;
                PathBuf::from(OsStr::from_bytes(&mount_bytes))
            }
            #[cfg(not(unix))]
            {
                PathBuf::from(String::from_utf8_lossy(&mount_bytes).into_owned())
            }
        };
        let mp = mp.as_path();

        // Skip non-real devices.
        if !device.starts_with("/dev/") || device.contains("/loop") || device == "systemd-1" {
            skipped += 1;
            continue;
        }
        // Skip non-removable system paths; whitelist /run/media (udisks2).
        if mp == Path::new("/")
            || mp.starts_with("/boot")
            || mp.starts_with("/proc")
            || mp.starts_with("/sys")
            || mp.starts_with("/dev")
        {
            skipped += 1;
            continue;
        }
        // Whitelist /run/media before checking the generic /run skip.
        let run_media_prefix = user_media_prefix(user);
        let in_user_run_media = mp.starts_with(&run_media_prefix);
        if !in_user_run_media && mp.starts_with("/run") {
            skipped += 1;
            continue;
        }

        // Must be under a recognised media mount root.
        let in_media =
            mp.starts_with("/media") || mp.starts_with("/run/media") || mp.starts_with("/mnt");
        let in_user_media = user
            .filter(|u| !u.is_empty())
            .map(|u| mp.starts_with(format!("/media/{}/", u)) || in_user_run_media)
            .unwrap_or(in_user_run_media);
        if !in_media && !in_user_media {
            skipped += 1;
            continue;
        }

        // Card-like check: removable flag / USB-MMC bus.
        // Mounts under /run/media/$USER are also checked — the bus heuristic
        // correctly excludes internal disks (nvme, SATA) even if mounted there.
        if !is_card_like_device(&device, sys_root) {
            skipped += 1;
            continue;
        }
        candidates.push(mp.to_path_buf());
    }

    (candidates, skipped)
}

/// Probe candidate mounts into cards: dedup, respect the time budget,
/// classify each mount, and report progress. Returns the cards plus the
/// rejected and budget-exhausted counters.
fn probe_candidates(
    candidates: &[PathBuf],
    deadline: Instant,
    progress: Option<&ScanProgress>,
) -> (Vec<SdCardInfo>, u32, u32) {
    let mut seen = std::collections::HashSet::new();
    let mut cards = Vec::new();
    let mut rejected = 0u32;
    let mut budget_exhausted = 0u32;
    for mp in candidates {
        if !seen.insert(mp.clone()) {
            continue;
        }
        if Instant::now() >= deadline {
            warn!(
                "detect_cards_from_mounts: budget exceeded — skipping {:?}",
                mp
            );
            budget_exhausted += 1;
            continue;
        }
        debug!("Probing mount candidate: {:?}", mp);
        if let Some(p) = progress {
            let label = volume_label_for(mp);
            if label.is_empty() {
                p.set(format!("Scanning drive {}…", mp.display()));
            } else {
                p.set(format!("Scanning drive {label} ({})…", mp.display()));
            }
        }
        if let Some(info) = classify_mount(mp, mp, deadline) {
            info!(
                "Mount {:?} → card: {} files, {} bytes, name='{}'",
                mp, info.media_file_count, info.total_bytes, info.device_name
            );
            cards.push(info);
        } else {
            rejected += 1;
            info!("Mount {:?}: rejected — no recognized media files", mp);
        }
    }
    (cards, rejected, budget_exhausted)
}

/// Classify a mount point as a media card: shallow media scan + device name guess.
/// `deadline` caps the overall time spent on I/O-heavy probe steps.
fn classify_mount(mount: &Path, _label_source: &Path, deadline: Instant) -> Option<SdCardInfo> {
    let outcome = scan_media_files(mount);
    let mut infos = outcome.files;
    infos.sort_by_key(|i| std::cmp::Reverse(i.modified));
    let media_files: Vec<PathBuf> = infos.iter().map(|f| f.path.clone()).collect();
    let total_bytes: u64 = infos.iter().map(|f| f.size_bytes).sum();
    let volume_label = volume_label_for(mount);

    if media_files.is_empty() && outcome.issues.is_empty() {
        debug!(
            "Mount {:?} rejected: no media files or scan issues found (label='{}')",
            mount, volume_label
        );
        return None;
    }

    debug!(
        "Resolving device name from {} file(s) with budget until {:?}",
        media_files.len(),
        deadline
    );
    let budget = deadline.saturating_duration_since(Instant::now());
    let (device_name, name_source, pattern_name) =
        device_name::resolve_device_name_with_budget(&media_files, &volume_label, None, budget);

    debug!(
        "Mount {:?} accepted: {} files, {} bytes, {} issues, label='{}', device='{}', source={:?}, pattern={:?}",
        mount,
        media_files.len(),
        total_bytes,
        outcome.issues.len(),
        volume_label,
        device_name,
        name_source,
        pattern_name,
    );

    Some(SdCardInfo {
        mount: mount.to_path_buf(),
        volume_label,
        device_name,
        name_source,
        media_file_count: media_files.len(),
        total_bytes,
        files: infos,
        selected: Vec::new(),
        selected_count: 0,
        selected_bytes: 0,
        issues: outcome.issues,
        volume_dirty: {
            #[cfg(target_os = "windows")]
            {
                volume_is_dirty(mount)
            }
            #[cfg(not(target_os = "windows"))]
            {
                None
            }
        },
        identity: probe_card_identity(mount),
    })
}

/// Scan `root` for media files using the real filesystem lister, returning
/// both discovered files and any non-fatal scan issues.
pub(crate) fn scan_media_files(root: &Path) -> ScanOutcome {
    scan_media_files_with(root, &|dir| {
        let rd = fs::read_dir(dir)?;
        let mut entries = Vec::new();
        for entry in rd {
            match entry {
                Ok(e) => {
                    let ft = e.file_type();
                    entries.push(Ok(DirEntryInfo {
                        path: e.path(),
                        file_name: e.file_name(),
                        file_type: ft,
                    }));
                }
                Err(e) => {
                    entries.push(Err(e));
                    // OS directory iterators stop after an error; mirror that here.
                    break;
                }
            }
        }
        Ok(entries)
    })
}

/// Testable variant of [`scan_media_files`] with an injectable directory lister.
pub(crate) fn scan_media_files_with(
    root: &Path,
    list_dir: &dyn Fn(&Path) -> std::io::Result<Vec<std::io::Result<DirEntryInfo>>>,
) -> ScanOutcome {
    let mut files = Vec::new();
    let mut issues = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut visited_dirs: u32 = 0;
    let mut skipped_symlinks: u32 = 0;
    let is_root = |p: &Path| p == root;

    while let Some(dir) = stack.pop() {
        if files.len() >= MAX_CARD_FILES {
            break;
        }
        visited_dirs += 1;
        let entries = match list_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    debug!("Skipping unreadable dir {:?}: {}", dir, e);
                } else if e.kind() != std::io::ErrorKind::NotFound {
                    issues.push(OffloadScanIssue {
                        path: dir,
                        kind: ScanIssueKind::DirectoryUnreadable,
                        detail: e.to_string(),
                    });
                }
                continue;
            }
        };
        for entry in entries {
            if files.len() >= MAX_CARD_FILES {
                break;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    issues.push(OffloadScanIssue {
                        path: dir.clone(),
                        kind: ScanIssueKind::EntryUnreadable,
                        detail: e.to_string(),
                    });
                    // Entry iterator ended for this directory; move to siblings.
                    break;
                }
            };
            if entry.file_name.to_string_lossy().starts_with('.') {
                continue;
            }
            let ft = match entry.file_type {
                Ok(ft) => ft,
                Err(e) => {
                    issues.push(OffloadScanIssue {
                        path: entry.path,
                        kind: ScanIssueKind::EntryUnreadable,
                        detail: e.to_string(),
                    });
                    continue;
                }
            };
            if ft.is_symlink() {
                skipped_symlinks += 1;
                continue;
            }
            if ft.is_dir() {
                let rel_depth = entry
                    .path
                    .strip_prefix(root)
                    .map(|p| p.components().count())
                    .unwrap_or(CARD_SCAN_DEPTH + 1);
                if rel_depth <= CARD_SCAN_DEPTH {
                    stack.push(entry.path);
                }
                continue;
            }
            if is_media_file(&entry.path) {
                match fs::metadata(&entry.path) {
                    Ok(meta) => {
                        let modified = meta.modified().ok().map(DateTime::<Local>::from);
                        files.push(OffloadFileInfo {
                            path: entry.path,
                            name: entry.file_name.to_string_lossy().into_owned(),
                            size_bytes: meta.len(),
                            modified,
                        });
                    }
                    Err(e) => {
                        issues.push(OffloadScanIssue {
                            path: entry.path.clone(),
                            kind: ScanIssueKind::MetadataUnavailable,
                            detail: e.to_string(),
                        });
                        files.push(OffloadFileInfo {
                            path: entry.path,
                            name: entry.file_name.to_string_lossy().into_owned(),
                            size_bytes: 0,
                            modified: None,
                        });
                    }
                }
            }
        }
        let _ = is_root;
    }

    debug!(
        "collect_media_files({:?}): {} files, {} issues, {} dirs visited, {} symlinks skipped",
        root,
        files.len(),
        issues.len(),
        visited_dirs,
        skipped_symlinks
    );
    ScanOutcome { files, issues }
}

/// Shallow recursive scan for media files (up to CARD_SCAN_DEPTH).
fn collect_media_files_shallow(root: &Path) -> Vec<OffloadFileInfo> {
    scan_media_files(root).files
}

/// Best-effort volume label from the mount point's parent (Linux).
/// On Linux the last component of `/run/media/user/LABEL` is the volume label.
fn volume_label_for(mount: &Path) -> String {
    if let Some(name) = mount.file_name().and_then(|n| n.to_str()) {
        name.to_string()
    } else {
        String::new()
    }
}

// ── Copy planning ───────────────────────────────────────────────────────

/// Plan copies for a single card: flat layout, collision handling.
/// Scans the mount point fresh; for selection-aware planning use
/// [`plan_copies_for_files`] with pre-selected file paths.
pub fn plan_copies_for_card(
    mount: &Path,
    device_name: &str,
    dest_parent: &Path,
) -> Vec<CopyPlanItem> {
    let infos = collect_media_files_shallow(mount);
    let files: Vec<PathBuf> = infos.iter().map(|f| f.path.clone()).collect();
    plan_copies_for_files(&files, device_name, dest_parent)
}

/// Plan copies for a given set of file paths (no extra scan).
/// Collision handling, flat device dir layout.
/// Uses `fs::metadata` per file to determine sizes.
pub fn plan_copies_for_files(
    files: &[PathBuf],
    device_name: &str,
    dest_parent: &Path,
) -> Vec<CopyPlanItem> {
    let files_with_sizes: Vec<(PathBuf, u64)> = files
        .iter()
        .map(|p| {
            let size = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            (p.clone(), size)
        })
        .collect();
    plan_copies_for_files_with_sizes(&files_with_sizes, device_name, dest_parent)
}

/// Plan copies using pre-determined sizes (no filesystem I/O).
/// Collision handling, flat device dir layout.
/// Use this when sizes are already known (e.g. from a prior scan)
/// to avoid the `fs::metadata` per file that `plan_copies_for_files` does.
pub fn plan_copies_for_files_with_sizes(
    files: &[(PathBuf, u64)],
    device_name: &str,
    dest_parent: &Path,
) -> Vec<CopyPlanItem> {
    let mut used_names: HashMap<String, u32> = HashMap::new();
    plan_copies_for_files_with_sizes_and_used(files, device_name, dest_parent, &mut used_names)
}

/// Plan copies using pre-determined sizes and a caller-owned `used_names` map,
/// enabling run-wide collision resolution across multiple cards sharing a
/// device folder name.
fn plan_copies_for_files_with_sizes_and_used(
    files: &[(PathBuf, u64)],
    device_name: &str,
    dest_parent: &Path,
    used_names: &mut HashMap<String, u32>,
) -> Vec<CopyPlanItem> {
    let dest_dir = dest_parent.join(device_name);

    // Collision suffixes must be reproducible: assign them in sorted src
    // order, never in the (filesystem-dependent) order the files arrived.
    let mut sorted: Vec<(PathBuf, u64)> = files.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let mut plans = Vec::new();

    for (src, size) in &sorted {
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());

        let dst_name = resolve_collision(&name, used_names);
        let dst = dest_dir.join(&dst_name);
        plans.push(CopyPlanItem {
            src: src.clone(),
            dst,
            size: *size,
        });
    }

    plans
}

// ── Copy-plan aggregation (engine-facing) ───────────────────────────────

/// Everything the engine needs to spawn an `OffloadCopy` job, precomputed
/// from the current card selection state.
#[derive(Debug, Clone)]
pub struct OffloadCopyPlan {
    pub device_names: Vec<String>,
    pub device_plans: Vec<Vec<CopyPlanItem>>,
    pub dest_parent: PathBuf,
    pub device_totals: Vec<OffloadDeviceTotals>,
    pub total_bytes: u64,
}

impl OffloadCopyPlan {
    pub fn total_files(&self) -> usize {
        self.device_plans.iter().map(|p| p.len()).sum()
    }
}

/// Why a copy plan could not be built from the current selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffloadPlanError {
    NoCards,
    NoParentFolder,
    NoFilesSelected,
}

impl OffloadPlanError {
    pub fn user_message(&self) -> &'static str {
        match self {
            OffloadPlanError::NoCards => "No media cards detected.",
            OffloadPlanError::NoParentFolder => "No parent folder selected.",
            OffloadPlanError::NoFilesSelected => "No files selected.",
        }
    }
}

/// Build per-device copy plans from the selected files of `cards`, destined
/// for `<parent_folder>/<parent_name>/<device>/`. Returns a typed error so
/// the engine can map it to a user-facing message.
pub fn build_copy_plan(
    cards: &[SdCardInfo],
    parent_folder: &Path,
    parent_name: &str,
) -> Result<OffloadCopyPlan, OffloadPlanError> {
    if cards.is_empty() {
        return Err(OffloadPlanError::NoCards);
    }
    let dest_parent = parent_folder.join(parent_name);

    let device_names: Vec<String> = cards.iter().map(|c| c.device_name.clone()).collect();
    let mut used_by_device: HashMap<String, HashMap<String, u32>> = HashMap::new();
    let device_plans: Vec<Vec<CopyPlanItem>> = cards
        .iter()
        .map(|card| {
            let selected_with_sizes: Vec<(PathBuf, u64)> = card
                .files
                .iter()
                .zip(card.selected.iter())
                .filter(|(_, &sel)| sel)
                .map(|(f, _)| (f.path.clone(), f.size_bytes))
                .collect();
            let used = used_by_device.entry(card.device_name.clone()).or_default();
            plan_copies_for_files_with_sizes_and_used(
                &selected_with_sizes,
                &card.device_name,
                &dest_parent,
                used,
            )
        })
        .collect();

    if device_plans.iter().all(|p| p.is_empty()) {
        return Err(OffloadPlanError::NoFilesSelected);
    }

    let device_totals: Vec<OffloadDeviceTotals> = device_names
        .iter()
        .zip(device_plans.iter())
        .map(|(name, plans)| OffloadDeviceTotals {
            name: name.clone(),
            files_total: plans.len(),
            bytes_total: plans.iter().map(|p| p.size).sum(),
        })
        .collect();
    let total_bytes = device_plans
        .iter()
        .flat_map(|p| p.iter().map(|i| i.size))
        .sum();

    Ok(OffloadCopyPlan {
        device_names,
        device_plans,
        dest_parent,
        device_totals,
        total_bytes,
    })
}

// ── Selection helpers ────────────────────────────────────────────────────

/// Find the latest date (in local time) for which any file has a recording.
/// Returns `None` if no files have a valid modification time.
pub fn latest_recording_date(files: &[OffloadFileInfo]) -> Option<NaiveDate> {
    files
        .iter()
        .filter_map(|f| f.modified)
        .map(|dt| dt.date_naive())
        .max()
}

/// Build a default selection: select all files whose recording date (mtime in
/// local time) matches the latest date present.
pub fn default_selection(files: &[OffloadFileInfo]) -> Vec<bool> {
    let latest = match latest_recording_date(files) {
        Some(d) => d,
        None => return vec![false; files.len()],
    };
    files
        .iter()
        .map(|f| {
            f.modified
                .map(|dt| dt.date_naive() == latest)
                .unwrap_or(false)
        })
        .collect()
}

/// Apply a selection vector to a card: update `selected`, `selected_count`,
/// and `selected_bytes`. Panics if the selection length doesn't match.
pub fn apply_selection(card: &mut SdCardInfo, selection: Vec<bool>) {
    assert_eq!(
        selection.len(),
        card.files.len(),
        "selection length mismatch"
    );
    card.selected = selection;
    card.selected_count = card.selected.iter().filter(|&&s| s).count();
    card.selected_bytes = card
        .files
        .iter()
        .zip(card.selected.iter())
        .filter(|(_, &sel)| sel)
        .map(|(f, _)| f.size_bytes)
        .sum();
}

/// If `name` has been seen before, append ` (N)` before the extension.
fn resolve_collision(name: &str, used: &mut HashMap<String, u32>) -> String {
    let entry = used.entry(name.to_string()).or_insert(0);
    *entry += 1;
    let count = *entry;

    if count == 1 {
        return name.to_string();
    }

    // Append ` (2)`, ` (3)`, etc. before the extension.
    if let Some(dot) = name.rfind('.') {
        let base = &name[..dot];
        let ext = &name[dot..];
        format!("{} ({}){}", base, count, ext)
    } else {
        format!("{} ({})", name, count)
    }
}

// ── Copy execution ──────────────────────────────────────────────────────

/// Copy a single file with 1 MiB chunked IO.
///
/// Reads the source in `COPY_BUF_SIZE` chunks, writes each chunk to a
/// `.offload_tmp` file beside the destination, preserves the source's
/// timestamps, then atomically renames.
/// Checks `cancel` per chunk and calls `on_progress` with the cumulative
/// bytes written so far.
fn copy_file(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64),
) -> Result<(), CopyError> {
    copy_file_with_verify(
        src,
        dst,
        cancel,
        on_progress,
        VerifyMode::Checksum,
        &mut |_| {},
    )
}

/// Copy `src` to `dst` via `<dst>.offload_tmp`, optionally verifying the
/// synced temp file with xxh3-128 readback before atomic rename.
/// `after_sync` is an injectable test hook invoked after `sync_all()` and
/// before readback verification.
fn copy_file_with_verify(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64),
    mode: VerifyMode,
    after_sync: &mut dyn FnMut(&Path),
) -> Result<(), CopyError> {
    use xxhash_rust::xxh3::Xxh3;

    let host_platform = if cfg!(target_os = "windows") {
        Platform::Windows
    } else {
        Platform::Unix
    };
    let src_file = fs::File::open(src).map_err(|e| {
        classify_copy_io(
            CopyOp::SourceOpen,
            e.raw_os_error(),
            e.kind(),
            host_platform,
            true,
            format!("Cannot open {:?}: {}", src, e),
        )
    })?;
    // Stat before the read loop: reading the source can bump its access
    // time, and the pre-read value is the one worth preserving.
    let src_meta = src_file.metadata().ok();
    let mut src_file = std::io::BufReader::with_capacity(COPY_BUF_SIZE, src_file);

    let tmp = dst.with_extension("offload_tmp");
    let mut dst_file = fs::File::create(&tmp)
        .map_err(|e| CopyError::Io(format!("Cannot create {:?}: {}", tmp, e)))?;

    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut total: u64 = 0;
    let mut write_hasher = Xxh3::new();

    let copy_res: Result<(), CopyError> = (|| {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CopyError::Cancelled);
            }

            let n = src_file.read(&mut buf).map_err(|e| {
                classify_copy_io(
                    CopyOp::SourceRead,
                    e.raw_os_error(),
                    e.kind(),
                    host_platform,
                    true,
                    format!("Read error on {:?}: {}", src, e),
                )
            })?;
            if n == 0 {
                break;
            }
            dst_file
                .write_all(&buf[..n])
                .map_err(|e| CopyError::Io(format!("Write error on {:?}: {}", tmp, e)))?;
            if mode == VerifyMode::Checksum {
                write_hasher.update(&buf[..n]);
            }
            total += n as u64;
            on_progress(total);
        }

        dst_file
            .sync_all()
            .map_err(|e| CopyError::Io(format!("Sync error on {:?}: {}", tmp, e)))?;
        if let Some(meta) = &src_meta {
            apply_source_attributes(&dst_file, meta);
        }
        Ok(())
    })();

    // Close dst_file before readback, removal, or rename (required on Windows).
    drop(dst_file);

    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if mode == VerifyMode::Checksum {
        after_sync(&tmp);
        let expected = write_hasher.digest128();
        let readback = hash_file_xxh3(&tmp);
        match readback {
            Ok(actual) if actual == expected => {}
            Ok(_) => {
                let _ = fs::remove_file(&tmp);
                return Err(CopyError::VerifyFailed(VerifyFailure::Checksum));
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(CopyError::VerifyFailed(VerifyFailure::Io(e)));
            }
        }
    }

    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(CopyError::Io(format!(
            "Rename {:?} → {:?}: {}",
            tmp, dst, e
        )));
    }
    Ok(())
}

fn hash_file_xxh3(path: &Path) -> Result<u128, String> {
    use xxhash_rust::xxh3::Xxh3;
    let mut f = fs::File::open(path).map_err(|e| format!("open {:?}: {}", path, e))?;
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut hasher = Xxh3::new();
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {:?}: {}", path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.digest128())
}

#[cfg(target_os = "macos")]
use std::os::macos::fs::FileTimesExt;
/// Best-effort preservation of the source file's timestamps on the freshly
/// written copy: modified + accessed on every platform, created additionally
/// where std supports setting it (Windows, macOS — Linux has no creation-time
/// API in std). Failures are warn-logged, never fail the copy: a byte-verified
/// file with a wrong timestamp beats a failed offload on a filesystem that
/// rejects timestamps (exFAT, network mounts). Applied to the temp file
/// before the atomic rename, so the destination is never visible with copy
/// timestamps; rename carries the times across unchanged.
#[cfg(target_os = "windows")]
use std::os::windows::fs::FileTimesExt;
fn apply_source_attributes(dst_file: &fs::File, src_meta: &fs::Metadata) {
    let mut times = fs::FileTimes::new();
    if let Ok(t) = src_meta.modified() {
        times = times.set_modified(t);
    }
    if let Ok(t) = src_meta.accessed() {
        times = times.set_accessed(t);
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if let Ok(t) = src_meta.created() {
        times = times.set_created(t);
    }
    if let Err(e) = dst_file.set_times(times) {
        warn!("Could not preserve timestamps: {}", e);
    }
}

// ── Verification ────────────────────────────────────────────────────────

/// Verify that a copied file matches the source.
/// Currently only size-based verification; checksum variants reserved.
pub fn verify_copy(src: &Path, dst: &Path, mode: &VerifyMode) -> Result<(), String> {
    match mode {
        VerifyMode::SizeOnly => {
            let src_len = fs::metadata(src)
                .map_err(|e| format!("Cannot stat source {:?}: {}", src, e))?
                .len();
            let dst_len = fs::metadata(dst)
                .map_err(|e| format!("Cannot stat destination {:?}: {}", dst, e))?
                .len();
            if src_len != dst_len {
                return Err(format!(
                    "Size mismatch: source {} bytes, destination {} bytes",
                    src_len, dst_len
                ));
            }
            Ok(())
        }
        VerifyMode::Checksum => {
            let src_hash = hash_file_xxh3(src)?;
            let dst_hash = hash_file_xxh3(dst)?;
            if src_hash != dst_hash {
                return Err(format!("Checksum mismatch between {:?} and {:?}", src, dst));
            }
            Ok(())
        }
    }
}

/// Resolve the base (whole-disk) device name from a partition or device name.
/// Uses the sysfs `partition` attribute to detect partitions:
/// returns the input unchanged if it's already a whole-disk device.
///
/// Examples with mock sysfs:
///   sda1 → sda, nvme0n1p3 → nvme0n1, mmcblk0p1 → mmcblk0,
///   sda → sda, nvme0n1 → nvme0n1, mmcblk0 → mmcblk0
fn base_device_name<'a>(dev_part: &'a str, sys_root: &'a Path) -> &'a str {
    // Not a partition → return as-is.
    let is_partition = sys_root
        .join("class")
        .join("block")
        .join(dev_part)
        .join("partition")
        .exists();
    if !is_partition {
        return dev_part;
    }
    // Strip trailing digits, then a trailing 'p' if the remainder ends in a digit.
    let trimmed = dev_part.trim_end_matches(|c: char| c.is_ascii_digit());
    if let Some(stripped) = trimmed.strip_suffix('p') {
        if !stripped.is_empty() && stripped.ends_with(|c: char| c.is_ascii_digit()) {
            return stripped;
        }
    }
    trimmed
}

/// Check whether a block device is card-like: either the kernel's removable
/// flag is set, or the device is on a USB or MMC bus (the two common card-reader
/// transports).
fn is_card_like_device(device_path: &str, sys_root: &Path) -> bool {
    let dev_part = device_path.trim_start_matches("/dev/");
    let base = base_device_name(dev_part, sys_root);
    if is_dev_removable(base, sys_root) {
        return true;
    }
    // Bus heuristic: check the resolved device path for /usb or /mmc.
    let dev_path = sys_root.join("class").join("block").join(base);
    if let Ok(real) = dev_path.canonicalize() {
        let s = real.to_string_lossy();
        if s.contains("/usb") || s.contains("/mmc") {
            return true;
        }
    }
    false
}

/// Helper: check `/sys/class/block/<base>/removable`.
fn is_dev_removable(base_dev: &str, sys_root: &Path) -> bool {
    let sys_paths = [
        format!("class/block/{}", base_dev),
        format!("block/{}", base_dev),
    ];
    for sys_path in &sys_paths {
        let removable_path = sys_root.join(sys_path).join("removable");
        if let Ok(val) = fs::read_to_string(&removable_path) {
            return val.trim() == "1";
        }
    }
    false
}

// ── Helper to get current username (used in mount detection) ────────────

#[cfg(target_os = "linux")]
fn whoami_fallback() -> Option<String> {
    std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            let mut cmd = no_window_command("id");
            cmd.arg("-un");
            crate::subprocess::run_output_with_timeout(&mut cmd, Duration::from_secs(2))
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

#[cfg(not(target_os = "linux"))]
fn whoami_fallback() -> Option<String> {
    None
}

// ── Windows dirty-volume query ──────────────────────────────────────────

#[cfg(target_os = "windows")]
fn volume_is_dirty(root: &Path) -> Option<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::System::Ioctl::FSCTL_IS_VOLUME_DIRTY;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
        .ok()?;
    let handle = file.as_raw_handle();
    let mut dirty_mask: u32 = 0;
    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_IS_VOLUME_DIRTY,
            std::ptr::null(),
            0,
            (&mut dirty_mask as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(dirty_mask != 0)
    } else {
        None
    }
}

/// Pure dirty-volume warning text for display in the UI.
pub fn dirty_warning(volume_dirty: Option<bool>) -> Option<&'static str> {
    if volume_dirty == Some(true) {
        Some("Volume is flagged dirty — run chkdsk <drive>: /f before recording to it again")
    } else {
        None
    }
}

// ── Job-wrapped functions (for use with spawn_job) ──────────────────────

use crate::job::{JobContext, JobError, JobFinal, UnitState};

pub fn run_offload_scan_job(ctx: &JobContext) -> Result<JobFinal, JobError> {
    run_offload_scan_job_with(ctx, |_cancel, progress| {
        Ok(detect_cards_with_progress(progress))
    })
}

/// Testable variant of [`run_offload_scan_job`]: the card-detection source is
/// injectable via the `detect` closure (the project's `_with` seam convention).
/// Job mechanics — cancel checks, progress units, `JobFinal::OffloadScan`
/// construction — stay engine/offload-owned; the closure only produces cards.
/// A detector error becomes a failed job outcome; a cancelled token becomes
/// [`JobError::Cancelled`]. Long-running detectors can poll `cancel` and
/// return an error of their choosing to abort.
pub fn run_offload_scan_job_with(
    ctx: &JobContext,
    detect: impl Fn(&crate::job::CancelToken, Option<&ScanProgress>) -> Result<Vec<SdCardInfo>, String>,
) -> Result<JobFinal, JobError> {
    ctx.cancel.check()?;
    ctx.progress.set_indeterminate(true);
    ctx.progress.set_message("Scanning media cards…");

    let scan_progress = ScanProgress::with_forward({
        let tracker = ctx.progress.clone();
        move |msg| tracker.set_message(msg)
    });

    let cards = match detect(&ctx.cancel, Some(&scan_progress)) {
        Ok(cards) => cards,
        Err(msg) => {
            // Cancellation takes precedence over a detector error: a
            // detector that aborts because its token fired reports
            // Cancelled, not Failed.
            ctx.cancel.check()?;
            ctx.progress.set_message(format!("Scan failed: {msg}"));
            return Err(JobError::Failed(msg));
        }
    };

    ctx.progress
        .set_message(format!("Found {} card(s)", cards.len()));
    ctx.progress.set_indeterminate(false);
    ctx.progress.grow_to(1);
    ctx.progress.unit(0).finish();

    Ok(JobFinal::OffloadScan { cards })
}

/// Per-device `UnitSpec`s for the copy job: one unit per device, weight
/// proportional to the device's planned byte share of the grand total so the
/// overall bar moves byte-linearly across devices of unequal size. All-empty
/// plans (degenerate, the runner early-returns) fall back to equal weights.
pub fn offload_copy_unit_specs(
    device_plans: &[Vec<CopyPlanItem>],
    device_names: &[String],
) -> Vec<crate::job::UnitSpec> {
    let total: u64 = device_plans
        .iter()
        .flat_map(|p| p.iter())
        .map(|i| i.size)
        .sum();
    device_plans
        .iter()
        .zip(device_names.iter())
        .map(|(plans, name)| {
            let bytes: u64 = plans.iter().map(|i| i.size).sum();
            let weight = if total > 0 {
                bytes as f32 / total as f32
            } else {
                1.0 / device_plans.len() as f32
            };
            crate::job::UnitSpec {
                weight,
                label: name.clone(),
            }
        })
        .collect()
}

/// Run the full offload copy job, reporting progress via `ctx.progress`.
/// Units = devices, per-unit state mirrors the device state machine
/// (Pending/Running/Done/Failed/Skipped). Overall progress is byte-weighted
/// across devices via [`offload_copy_unit_specs`] and advances with the bytes
/// actually moved (the copy backend's chunk callback is forwarded to the
/// device unit after every chunk).
pub fn run_offload_copy_job(
    ctx: &JobContext,
    device_plans: Vec<Vec<CopyPlanItem>>,
    device_names: Vec<String>,
    dest_parent: std::path::PathBuf,
) -> Result<JobFinal, JobError> {
    run_offload_copy_job_with(ctx, device_plans, device_names, dest_parent, &mut copy_file)
}

/// Injectable copy backend for [`run_offload_copy_job_with`] — the shape of
/// [`copy_file`] (the project's `_with` seam convention).
pub type CopyFileFn<'a> =
    &'a mut dyn FnMut(&Path, &Path, &AtomicBool, &mut dyn FnMut(u64)) -> Result<(), CopyError>;

/// Bounded retry policy for transient per-file copy failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u8,
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            delays: vec![
                Duration::from_millis(250),
                Duration::from_secs(1),
                Duration::from_secs(3),
            ],
        }
    }
}

/// Options controlling offload copy execution (retry + verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyJobOptions {
    pub retry: RetryPolicy,
    pub verify: VerifyMode,
}

impl Default for CopyJobOptions {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            verify: VerifyMode::Checksum,
        }
    }
}

/// Testable variant of [`run_offload_copy_job`]: the copy backend is
/// injectable via `copy_file_fn`. Job mechanics — cancel checks, progress
/// units, `JobFinal::OffloadCopy` construction — stay engine/offload-owned.
pub fn run_offload_copy_job_with(
    ctx: &JobContext,
    device_plans: Vec<Vec<CopyPlanItem>>,
    device_names: Vec<String>,
    dest_parent: std::path::PathBuf,
    copy_file_fn: CopyFileFn<'_>,
) -> Result<JobFinal, JobError> {
    let options = CopyJobOptions::default();
    run_offload_copy_job_with_options(
        ctx,
        device_plans,
        device_names,
        dest_parent,
        copy_file_fn,
        &options,
        &mut std::thread::sleep,
    )
}

/// Append ` (N)` before the extension (or at the end if no extension).
fn append_collision_suffix(name: &str, n: u32) -> String {
    if let Some(dot) = name.rfind('.') {
        let base = &name[..dot];
        let ext = &name[dot..];
        format!("{} ({}){}", base, n, ext)
    } else {
        format!("{} ({})", name, n)
    }
}

/// Find the next non-existing destination path by appending ` (2)`, ` (3)`, ...
/// before the file extension. Never overwrites an existing file.
fn next_available_destination(dst: &Path) -> PathBuf {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    for n in 2u32.. {
        let candidate = parent.join(append_collision_suffix(&file_name, n));
        if !candidate.exists() {
            return candidate;
        }
    }
    dst.to_path_buf()
}

/// True when `dst` already exists with the same byte length and a modified
/// timestamp within 2 seconds of `src` (our own earlier copy).
fn is_identical_existing_copy(src: &Path, dst: &Path) -> bool {
    let (Ok(src_meta), Ok(dst_meta)) = (fs::metadata(src), fs::metadata(dst)) else {
        return false;
    };
    if src_meta.len() != dst_meta.len() {
        return false;
    }
    let (Ok(src_mod), Ok(dst_mod)) = (src_meta.modified(), dst_meta.modified()) else {
        return false;
    };
    let diff = src_mod
        .duration_since(dst_mod)
        .or_else(|e| Ok::<_, std::convert::Infallible>(e.duration()))
        .unwrap_or(Duration::MAX);
    diff <= Duration::from_secs(2)
}

/// Full-options variant of [`run_offload_copy_job_with`] with injectable
/// retry policy, verify mode, and sleeper (so unit tests never sleep).
pub fn run_offload_copy_job_with_options(
    ctx: &JobContext,
    device_plans: Vec<Vec<CopyPlanItem>>,
    device_names: Vec<String>,
    dest_parent: std::path::PathBuf,
    copy_file_fn: CopyFileFn<'_>,
    options: &CopyJobOptions,
    sleep_fn: &mut dyn FnMut(Duration),
) -> Result<JobFinal, JobError> {
    let devices = device_names
        .into_iter()
        .zip(device_plans)
        .map(|(name, plans)| DeviceCopySpec {
            name,
            plans,
            mount_root: None,
            expected_identity: None,
        })
        .collect();
    run_offload_copy_job_for_devices(ctx, devices, dest_parent, copy_file_fn, options, sleep_fn)
}

/// Per-device copy runner with mount-root and card-identity verification
/// before each device is copied.
pub fn run_offload_copy_job_for_devices(
    ctx: &JobContext,
    devices: Vec<DeviceCopySpec>,
    dest_parent: std::path::PathBuf,
    copy_file_fn: CopyFileFn<'_>,
    options: &CopyJobOptions,
    sleep_fn: &mut dyn FnMut(Duration),
) -> Result<JobFinal, JobError> {
    ctx.cancel.check()?;

    let device_plans: Vec<Vec<CopyPlanItem>> = devices.iter().map(|d| d.plans.clone()).collect();
    let device_names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();

    let grand_total: u64 = device_plans
        .iter()
        .flat_map(|p| p.iter())
        .map(|i| i.size)
        .sum();
    if grand_total == 0 || device_names.is_empty() {
        return Ok(JobFinal::OffloadCopy {
            completed_devices: Vec::new(),
            failures: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let dev_count = device_names.len();
    ctx.progress.grow_to(dev_count);

    let mut completed: Vec<String> = Vec::new();
    let mut failures: Vec<OffloadFileFailure> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut speed_meter = crate::job::SpeedMeter::new();
    let mut cumulative_bytes: u64 = 0;

    for (dev_idx, spec) in devices.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            break;
        }

        let name = &spec.name;
        let plans = &spec.plans;
        let dev_unit = ctx.progress.unit(dev_idx);
        if plans.is_empty() {
            dev_unit.set_state(UnitState::Skipped);
            dev_unit.set_message("No files selected");
            continue;
        }

        // Pre-device card presence and identity check.
        if let Some(ref root) = spec.mount_root {
            if !root.exists() {
                let err = CopyError::CardGone(format!("{} is no longer mounted", root.display()));
                warn!("Offload device '{}' skipped: {}", name, err);
                failures.push(OffloadFileFailure {
                    device: name.clone(),
                    src: plans[0].src.clone(),
                    dst: plans[0].dst.clone(),
                    error: err.clone(),
                });
                dev_unit.set_state(UnitState::Failed);
                dev_unit.set_message(err.user_message());
                continue;
            }
            if let Some(ref expected) = spec.expected_identity {
                if let Some(actual) = probe_card_identity(root) {
                    if &actual != expected {
                        let err = CopyError::CardSwapped(format!(
                            "{} changed identity (expected {:#x}, found {:#x})",
                            root.display(),
                            expected.volume_id,
                            actual.volume_id
                        ));
                        warn!("Offload device '{}' skipped: {}", name, err);
                        failures.push(OffloadFileFailure {
                            device: name.clone(),
                            src: plans[0].src.clone(),
                            dst: plans[0].dst.clone(),
                            error: err.clone(),
                        });
                        dev_unit.set_state(UnitState::Failed);
                        dev_unit.set_message(err.user_message());
                        continue;
                    }
                }
            }
        }

        dev_unit.set_state(UnitState::Running);
        dev_unit.set_message(format!("Starting device '{}'…", name));

        let dest_parent_dev = plans
            .first()
            .and_then(|p| p.dst.parent())
            .unwrap_or(&dest_parent)
            .to_path_buf();

        if let Err(e) = std::fs::create_dir_all(&dest_parent_dev) {
            warn!(
                "Offload device '{}' ({}): failed to create destination dir '{}': {}",
                name,
                dev_idx,
                dest_parent_dev.display(),
                e
            );
            dev_unit.set_state(UnitState::Failed);
            dev_unit.set_message(format!("Failed to create directory: {}", e));
            continue;
        }

        let dev_bytes_total: u64 = plans.iter().map(|i| i.size).sum();
        let mut dev_done_bytes: u64 = 0;
        let mut dev_ok = true;
        let dev_total = plans.len();
        let cancel_flag = ctx.cancel.inner().clone();
        let verify_mode = &options.verify;
        let max_attempts = options.retry.max_attempts.max(1);
        let mut missing_count: usize = 0;

        for (item_idx, item) in plans.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                dev_ok = false;
                break;
            }

            // Pre-copy source check: verify the file still exists and matches
            // the size observed at scan time.
            match fs::metadata(&item.src) {
                Ok(meta) => {
                    let actual = meta.len();
                    if actual != item.size {
                        let err = CopyError::ChangedSinceScan {
                            expected: item.size,
                            actual,
                        };
                        warn!(
                            "Offload device '{}' [{}/{}] source changed since scan ('{}'): {}",
                            name,
                            item_idx + 1,
                            dev_total,
                            item.src.display(),
                            err
                        );
                        failures.push(OffloadFileFailure {
                            device: name.clone(),
                            src: item.src.clone(),
                            dst: item.dst.clone(),
                            error: err.clone(),
                        });
                        dev_unit.set_state(UnitState::Failed);
                        dev_unit.set_message(err.user_message());
                        dev_ok = false;
                        continue;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing_count += 1;
                    let err = CopyError::SourceMissing(format!("{}", item.src.display()));
                    warn!(
                        "Offload device '{}' [{}/{}] source missing ('{}')",
                        name,
                        item_idx + 1,
                        dev_total,
                        item.src.display(),
                    );
                    failures.push(OffloadFileFailure {
                        device: name.clone(),
                        src: item.src.clone(),
                        dst: item.dst.clone(),
                        error: err,
                    });
                    dev_unit.set_state(UnitState::Failed);
                    dev_unit.set_message(format!("Source missing: {}", item.src.display()));
                    dev_ok = false;
                    continue;
                }
                Err(_) => {
                    // Non-NotFound metadata error: let copy_file classify it.
                }
            }

            // Existing-destination policy: never overwrite an existing file.
            let effective_dst: PathBuf = if item.dst.exists() {
                if is_identical_existing_copy(&item.src, &item.dst) {
                    // Already copied by an earlier run: skip without overwriting.
                    dev_done_bytes = cap_in_flight(dev_done_bytes + item.size, dev_bytes_total);
                    dev_unit.set_bytes(
                        cap_in_flight(dev_done_bytes, dev_bytes_total),
                        dev_bytes_total,
                    );
                    continue;
                }
                let alt = next_available_destination(&item.dst);
                warnings.push(format!(
                    "{} already existed; saved as {}",
                    item.dst.display(),
                    alt.display()
                ));
                alt
            } else {
                item.dst.clone()
            };

            dev_unit.set_message(format!(
                "[{}/{}] {}",
                item_idx + 1,
                dev_total,
                effective_dst.display()
            ));

            let done_before_item = cumulative_bytes + dev_done_bytes;
            let dev_done_before_item = dev_done_bytes;
            let mut max_bytes_reported: u64 = 0;
            let mut final_result: Result<u64, CopyError> = Ok(0);

            for attempt in 1..=max_attempts {
                let mut bytes_copied: u64 = 0;
                let unit_for_chunks = dev_unit.clone();
                let result = copy_file_fn(&item.src, &effective_dst, &cancel_flag, &mut |total| {
                    let clamped = total.max(max_bytes_reported);
                    max_bytes_reported = clamped;
                    bytes_copied = clamped;
                    // Progress contract: forward the chunk callback while
                    // the file is still copying, so the device fraction and
                    // the speed readout advance with the bytes actually
                    // moved — not once per completed file.
                    unit_for_chunks.set_bytes(
                        cap_in_flight(dev_done_before_item + clamped, dev_bytes_total),
                        dev_bytes_total,
                    );
                    let speed = speed_meter.update(
                        (done_before_item + clamped) as usize,
                        std::time::Instant::now(),
                    );
                    ctx.progress.set_speed(speed);
                });
                match result {
                    Ok(()) => {
                        cumulative_bytes += bytes_copied;
                        dev_done_bytes += bytes_copied;
                        dev_unit.set_bytes(
                            cap_in_flight(dev_done_bytes, dev_bytes_total),
                            dev_bytes_total,
                        );
                        final_result = Ok(bytes_copied);
                        break;
                    }
                    Err(CopyError::VerifyFailed(VerifyFailure::Checksum))
                        if attempt < max_attempts =>
                    {
                        warn!(
                            "Offload device '{}' [{}/{}] checksum readback mismatch on attempt {} — retrying",
                            name,
                            item_idx + 1,
                            dev_total,
                            attempt
                        );
                    }
                    Err(CopyError::Cancelled) => {
                        final_result = Err(CopyError::Cancelled);
                        break;
                    }
                    Err(err) if err.retryable() && attempt < max_attempts => {
                        let delay_idx = (attempt - 1) as usize;
                        if let Some(&delay) = options
                            .retry
                            .delays
                            .get(delay_idx)
                            .or_else(|| options.retry.delays.last())
                        {
                            sleep_fn(delay);
                        }
                    }
                    Err(err) => {
                        final_result = Err(err);
                        break;
                    }
                }
            }

            match final_result {
                Ok(bytes_copied) => {
                    if bytes_copied > 0 && bytes_copied != item.size {
                        let _ = fs::remove_file(&effective_dst);
                        let err = CopyError::ChangedSinceScan {
                            expected: item.size,
                            actual: bytes_copied,
                        };
                        warn!(
                            "Offload device '{}' [{}/{}] byte count changed during copy ('{}'): {}",
                            name,
                            item_idx + 1,
                            dev_total,
                            item.src.display(),
                            err
                        );
                        failures.push(OffloadFileFailure {
                            device: name.clone(),
                            src: item.src.clone(),
                            dst: effective_dst.clone(),
                            error: err.clone(),
                        });
                        dev_unit.set_state(UnitState::Failed);
                        dev_unit.set_message(err.user_message());
                        dev_ok = false;
                        continue;
                    }
                    if let Err(reason) = verify_copy(&item.src, &effective_dst, verify_mode) {
                        warn!(
                            "Offload device '{}' [{}/{}] verify failed for '{}': {}",
                            name,
                            item_idx + 1,
                            dev_total,
                            effective_dst.display(),
                            reason
                        );
                        let err = CopyError::VerifyFailed(VerifyFailure::Io(reason));
                        failures.push(OffloadFileFailure {
                            device: name.clone(),
                            src: item.src.clone(),
                            dst: effective_dst.clone(),
                            error: err.clone(),
                        });
                        dev_unit.set_state(UnitState::Failed);
                        dev_unit.set_message(format!("Verify failed: {}", effective_dst.display()));
                        dev_ok = false;
                        continue;
                    }
                }
                Err(CopyError::Cancelled) => {
                    dev_ok = false;
                    break;
                }
                Err(err @ (CopyError::CardGone(_) | CopyError::CardSwapped(_))) => {
                    warn!(
                        "Offload device '{}' [{}/{}] card unavailable ('{}'): {}",
                        name,
                        item_idx + 1,
                        dev_total,
                        item.src.display(),
                        err
                    );
                    failures.push(OffloadFileFailure {
                        device: name.clone(),
                        src: item.src.clone(),
                        dst: item.dst.clone(),
                        error: err.clone(),
                    });
                    dev_unit.set_state(UnitState::Failed);
                    dev_unit.set_message(err.user_message());
                    dev_ok = false;
                    break;
                }
                Err(err) => {
                    warn!(
                        "Offload device '{}' [{}/{}] copy error ('{}' -> '{}'): {}",
                        name,
                        item_idx + 1,
                        dev_total,
                        item.src.display(),
                        item.dst.display(),
                        err
                    );
                    failures.push(OffloadFileFailure {
                        device: name.clone(),
                        src: item.src.clone(),
                        dst: item.dst.clone(),
                        error: err.clone(),
                    });
                    dev_unit.set_state(UnitState::Failed);
                    dev_unit.set_message(format!("Copy error: {}", err.user_message()));
                    dev_ok = false;
                    continue;
                }
            }
        }

        if missing_count == dev_total && dev_total > 0 {
            failures.push(OffloadFileFailure {
                device: name.clone(),
                src: plans[0].src.clone(),
                dst: plans[0].dst.clone(),
                error: CopyError::CardGone(format!("all {} files missing", dev_total)),
            });
            dev_unit.set_state(UnitState::Failed);
            dev_unit.set_message(CopyError::CardGone(String::new()).user_message());
            dev_ok = false;
        }

        if dev_ok {
            completed.push(name.clone());
            dev_unit.finish();
            dev_unit.set_message("");
        }
    }

    if ctx.cancel.is_cancelled() {
        // Typed cancellation (Error-Handling R2): a cancelled offload must
        // never be recorded as a successful run — the engine's Cancelled
        // branch keys on this variant. Devices completed before the cancel
        // remain visible via their Done unit states.
        return Err(JobError::Cancelled);
    }

    Ok(JobFinal::OffloadCopy {
        completed_devices: completed,
        failures,
        warnings,
    })
}

/// Keep the *in-flight* device byte count below the device total: a full
/// byte report from the copy backend means the bytes left the write buffer,
/// not that the file is synced, verified and renamed. The exact full
/// fraction is published only by `UnitProgress::finish()` after the device
/// actually completed. A zero-byte total needs no cap (finish() follows
/// immediately).
fn cap_in_flight(bytes: u64, total: u64) -> u64 {
    if total > 0 {
        bytes.min(total - 1)
    } else {
        bytes
    }
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // ── build_copy_plan ──────────────────────────────────────────────────

    fn card(name: &str, files: Vec<(&str, u64)>, select: Vec<bool>) -> SdCardInfo {
        SdCardInfo {
            mount: PathBuf::from("/mnt/card"),
            volume_label: String::new(),
            device_name: name.to_string(),
            name_source: DeviceNameSource::VolumeLabel,
            media_file_count: files.len(),
            total_bytes: files.iter().map(|f| f.1).sum(),
            files: files
                .iter()
                .map(|(n, sz)| OffloadFileInfo {
                    path: PathBuf::from(n),
                    name: (*n).to_string(),
                    size_bytes: *sz,
                    modified: None,
                })
                .collect(),
            selected_count: select.iter().filter(|&&s| s).count(),
            selected_bytes: files
                .iter()
                .zip(select.iter())
                .filter(|(_, &s)| s)
                .map(|(f, _)| f.1)
                .sum(),
            selected: select,
            issues: Vec::new(),
            volume_dirty: None,
            identity: None,
        }
    }

    #[test]
    fn build_copy_plan_rejects_empty_cards() {
        let err = build_copy_plan(&[], Path::new("/parent"), "2026-01-01").unwrap_err();
        assert_eq!(err, OffloadPlanError::NoCards);
    }

    #[test]
    fn build_copy_plan_rejects_no_selection() {
        let cards = vec![card("CAM_A", vec![("/a/clip1.mp4", 100)], vec![false])];
        let err = build_copy_plan(&cards, Path::new("/parent"), "2026-01-01").unwrap_err();
        assert_eq!(err, OffloadPlanError::NoFilesSelected);
    }

    #[test]
    fn build_copy_plan_aggregates_selected_files_per_device() {
        let cards = vec![
            card(
                "CAM_A",
                vec![("/a/c1.mp4", 100), ("/a/c2.mp4", 200)],
                vec![true, false],
            ),
            card("CAM_B", vec![("/b/c1.mp4", 50)], vec![true]),
        ];
        let plan = build_copy_plan(&cards, Path::new("/parent"), "2026-01-01").unwrap();
        assert_eq!(plan.device_names, vec!["CAM_A", "CAM_B"]);
        assert_eq!(plan.device_plans.len(), 2);
        assert_eq!(
            plan.device_plans[0].len(),
            1,
            "only the selected file is planned"
        );
        assert_eq!(plan.device_plans[0][0].src, PathBuf::from("/a/c1.mp4"));
        assert_eq!(plan.device_plans[1].len(), 1);
        assert_eq!(plan.total_files(), 2);
        assert_eq!(plan.total_bytes, 150);
        assert_eq!(plan.dest_parent, PathBuf::from("/parent/2026-01-01"));
        assert_eq!(plan.device_totals.len(), 2);
        assert_eq!(plan.device_totals[0].name, "CAM_A");
        assert_eq!(plan.device_totals[0].files_total, 1);
        assert_eq!(plan.device_totals[0].bytes_total, 100);
        // Destination layout: dest_parent/<device>/<filename>
        assert_eq!(
            plan.device_plans[0][0].dst,
            PathBuf::from("/parent/2026-01-01/CAM_A/c1.mp4")
        );
    }

    use super::*;
    use crate::job::{
        spawn_job, CancelToken, JobEvent, JobKind, JobOutcome, JobSpec, ProgressTracker, UnitSpec,
    };
    use std::fs;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tempfile::TempDir;

    // ── default_parent_name ──────────────────────────────────────────

    #[test]
    fn test_default_parent_name_format() {
        let name = default_parent_name();
        assert_eq!(name.len(), 10, "Expected ISO date format YYYY-MM-DD");
        assert_eq!(&name[4..5], "-");
        assert_eq!(&name[7..8], "-");
    }

    // ── is_media_file ────────────────────────────────────────────────

    #[test]
    fn test_is_media_file_wav() {
        assert!(is_media_file(Path::new("foo.wav")));
        assert!(is_media_file(Path::new("bar.WAV")));
        assert!(!is_media_file(Path::new("foo.wav.bak")));
    }

    #[test]
    fn test_is_media_file_video() {
        assert!(is_media_file(Path::new("clip.mp4")));
        assert!(is_media_file(Path::new("clip.MOV")));
        assert!(is_media_file(Path::new("clip.m4v")));
        assert!(is_media_file(Path::new("clip.mts")));
        assert!(is_media_file(Path::new("clip.MXF")));
        assert!(!is_media_file(Path::new("readme.txt")));
        assert!(!is_media_file(Path::new("image.jpg")));
    }

    // ── resolve_collision ──────────────────────────────────────────────

    #[test]
    fn test_no_collision_first_use() {
        let mut used = HashMap::new();
        assert_eq!(resolve_collision("C0001.MP4", &mut used), "C0001.MP4");
    }

    #[test]
    fn test_collision_adds_suffix() {
        let mut used = HashMap::new();
        resolve_collision("C0001.MP4", &mut used);
        assert_eq!(resolve_collision("C0001.MP4", &mut used), "C0001 (2).MP4");
        assert_eq!(resolve_collision("C0001.MP4", &mut used), "C0001 (3).MP4");
    }

    #[test]
    fn test_no_extension_collision() {
        let mut used = HashMap::new();
        resolve_collision("README", &mut used);
        assert_eq!(resolve_collision("README", &mut used), "README (2)");
    }

    // ── plan_copies_for_card (flat layout, collision) ─────────────────

    #[test]
    fn test_plan_copies_flat_layout() {
        let card = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();

        fs::write(card.path().join("C0001.MP4"), b"data").unwrap();
        fs::write(card.path().join("C0002.MP4"), b"data").unwrap();

        let plans = plan_copies_for_card(card.path(), "A6700", dest.path());

        assert_eq!(plans.len(), 2);
        assert!(plans[0].dst.starts_with(dest.path().join("A6700")));
        assert!(plans[1].dst.starts_with(dest.path().join("A6700")));
        assert_eq!(plans[0].dst.file_name().unwrap(), "C0001.MP4");
        assert_eq!(plans[1].dst.file_name().unwrap(), "C0002.MP4");
    }

    #[test]
    fn test_plan_copies_numbering_independent_of_input_order() {
        // Regression test: collision suffixes used to be assigned in the
        // order the files arrived (raw readdir order), so the "(2)" landed
        // on a different file depending on the filesystem.  Numbering must
        // follow the sorted src order regardless of input order.
        let files = vec![
            PathBuf::from("/card/DCIM/101MSDCF/C0001.MP4"),
            PathBuf::from("/card/C0001.MP4"),
            PathBuf::from("/card/DCIM/100MSDCF/C0001.MP4"),
        ];
        let dest = TempDir::new().unwrap();
        let plans = plan_copies_for_files(&files, "A6100", dest.path());

        assert_eq!(plans.len(), 3);
        // Sorted src order: root, DCIM/100MSDCF, DCIM/101MSDCF.
        assert_eq!(plans[0].src, PathBuf::from("/card/C0001.MP4"));
        assert_eq!(plans[1].src, PathBuf::from("/card/DCIM/100MSDCF/C0001.MP4"));
        assert_eq!(plans[2].src, PathBuf::from("/card/DCIM/101MSDCF/C0001.MP4"));
        assert!(plans[0].dst.to_string_lossy().ends_with("C0001.MP4"));
        assert!(plans[1].dst.to_string_lossy().ends_with("C0001 (2).MP4"));
        assert!(plans[2].dst.to_string_lossy().ends_with("C0001 (3).MP4"));
    }

    #[test]
    fn test_plan_copies_collision_handling() {
        let card = TempDir::new().unwrap();
        // Same filename in different subdirs — both should land in device dir
        // with collision suffix.
        let sub1 = card.path().join("DCIM").join("100MSDCF");
        let sub2 = card.path().join("DCIM").join("101MSDCF");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        fs::write(sub1.join("C0001.MP4"), b"data_a").unwrap();
        fs::write(sub2.join("C0001.MP4"), b"data_b").unwrap();
        // Add a file at root level too.
        fs::write(card.path().join("C0001.MP4"), b"data_c").unwrap();

        let dest = TempDir::new().unwrap();
        let plans = plan_copies_for_card(card.path(), "A6100", dest.path());

        assert_eq!(plans.len(), 3);
        // First occurrence should be plain, second gets (2), third gets (3).
        // Since we sort alphabetically by src path, DCIM/100M... comes first,
        // DCIM/101M... second, root third.
        assert!(plans[0].dst.to_string_lossy().ends_with("C0001.MP4"));
        assert!(plans[1].dst.to_string_lossy().ends_with("C0001 (2).MP4"));
        assert!(plans[2].dst.to_string_lossy().ends_with("C0001 (3).MP4"));
    }

    // ── plan_copies_for_files_with_sizes ─────────────────────────────

    #[test]
    fn test_plan_with_sizes_parity_with_stats() {
        let card = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();

        fs::write(card.path().join("C0001.MP4"), b"data_a").unwrap();
        fs::write(card.path().join("C0002.MP4"), b"data_bb").unwrap();
        fs::create_dir_all(card.path().join("DCIM").join("100MSDCF")).unwrap();
        fs::write(
            card.path().join("DCIM").join("100MSDCF").join("C0001.MP4"),
            b"data_ccc",
        )
        .unwrap();

        // Run the disk-I/O version.
        let paths: Vec<std::path::PathBuf> = vec![
            card.path().join("C0001.MP4"),
            card.path().join("C0002.MP4"),
            card.path().join("DCIM").join("100MSDCF").join("C0001.MP4"),
        ];
        let plans_disk = plan_copies_for_files(&paths, "A6100", dest.path());

        // Run the size-based version with known sizes.
        let sizes: Vec<(std::path::PathBuf, u64)> = vec![
            (card.path().join("C0001.MP4"), 6), // "data_a" = 6 bytes
            (card.path().join("C0002.MP4"), 7), // "data_bb" = 7 bytes
            (
                card.path().join("DCIM").join("100MSDCF").join("C0001.MP4"),
                8,
            ), // "data_ccc" = 8 bytes
        ];
        let plans_size = plan_copies_for_files_with_sizes(&sizes, "A6100", dest.path());

        // Plans must be identical: same count, same src/dst/size per item.
        assert_eq!(plans_disk.len(), plans_size.len());
        for (disk, size) in plans_disk.iter().zip(plans_size.iter()) {
            assert_eq!(disk.src, size.src);
            assert_eq!(disk.dst, size.dst);
            assert_eq!(disk.size, size.size);
        }
    }

    // ── collect_media_files_shallow ───────────────────────────────────

    #[test]
    fn test_collect_media_only() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("clip1.mp4"), b"video").unwrap();
        fs::write(dir.path().join("notes.txt"), b"text").unwrap();
        fs::write(dir.path().join("sound.wav"), b"audio").unwrap();
        fs::write(dir.path().join("image.jpg"), b"img").unwrap();
        fs::create_dir(dir.path().join("DCIM")).unwrap();
        fs::write(dir.path().join("DCIM").join("C0001.MP4"), b"more").unwrap();

        let files = collect_media_files_shallow(dir.path());
        // Only .mp4 and .wav should be collected.
        let names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name())
            .filter_map(|n| n.to_str())
            .collect();
        assert!(names.contains(&"clip1.mp4"));
        assert!(names.contains(&"sound.wav"));
        assert!(names.contains(&"C0001.MP4"));
        assert!(!names.contains(&"notes.txt"));
        assert!(!names.contains(&"image.jpg"));
        assert_eq!(names.len(), 3);
    }

    // ── verify_copy ──────────────────────────────────────────────────

    #[test]
    fn test_verify_copy_size_match() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        fs::write(&src, b"hello world").unwrap();
        fs::write(&dst, b"hello world").unwrap();
        assert!(verify_copy(&src, &dst, &VerifyMode::SizeOnly).is_ok());
    }

    #[test]
    fn test_verify_copy_size_mismatch() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        fs::write(&src, b"hello world!").unwrap();
        fs::write(&dst, b"hello").unwrap();
        assert!(verify_copy(&src, &dst, &VerifyMode::SizeOnly).is_err());
    }

    #[test]
    fn test_copy_file_copies_content_correctly() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");

        // 3 MiB file (spans multiple chunks).
        let content = vec![0xABu8; 3 * 1024 * 1024];
        fs::write(&src, &content).unwrap();

        let cancel = AtomicBool::new(false);
        let mut progress_events: Vec<u64> = Vec::new();
        copy_file(&src, &dst, &cancel, &mut |c| progress_events.push(c)).unwrap();

        // Content matches.
        let dst_content = fs::read(&dst).unwrap();
        assert_eq!(
            dst_content, content,
            "copied file content must match source"
        );

        // Progress callback called with increasing values ending at file size.
        assert!(
            !progress_events.is_empty(),
            "progress callback must be called at least once"
        );
        assert_eq!(
            *progress_events.last().unwrap(),
            content.len() as u64,
            "final progress must equal file size"
        );
        for w in progress_events.windows(2) {
            assert!(
                w[0] <= w[1],
                "progress must be monotonic: {} > {}",
                w[0],
                w[1]
            );
        }
        // Progress granularity follows the copy buffer size, not a UX
        // contract: at least one callback per full buffer. Floor, not exact
        // count (read() may deliver short reads).
        let expected_min = content.len().div_ceil(COPY_BUF_SIZE);
        assert!(
            progress_events.len() >= expected_min,
            "expected >= {expected_min} progress callbacks, got {}",
            progress_events.len()
        );
    }

    #[test]
    fn test_copy_file_cancel_mid_copy() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");

        // 5 MiB file — will span at least 5 chunks.
        let content = vec![0xCDu8; 5 * 1024 * 1024];
        fs::write(&src, &content).unwrap();

        let cancel = AtomicBool::new(true);
        let mut progress_events: Vec<u64> = Vec::new();
        let result = copy_file(&src, &dst, &cancel, &mut |c| progress_events.push(c));

        // Should fail with Cancelled.
        assert!(result.is_err(), "copy should return error when cancelled");
        assert!(
            matches!(result, Err(CopyError::Cancelled)),
            "error should be Cancelled, got {:?}",
            result
        );

        // Destination should NOT exist (tmp was deleted on cancel).
        assert!(
            !dst.exists(),
            "destination should not exist after cancelled copy"
        );

        // Temp file should be gone.
        let tmp = dst.with_extension("offload_tmp");
        assert!(!tmp.exists(), "temp file should be deleted on cancel");

        // Progress may have been called 0 or 1 time (cancel checked before chunk).
        // Either is fine.
    }

    #[test]
    fn test_copy_file_respects_cancel_after_chunk() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");

        // 3 MiB file.
        let content = vec![0xEFu8; 3 * 1024 * 1024];
        fs::write(&src, &content).unwrap();

        let cancel = AtomicBool::new(false);
        let mut count = 0;
        let result = copy_file(&src, &dst, &cancel, &mut |_c| {
            count += 1;
            if count >= 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        });

        // Should have been cancelled mid-copy.
        assert!(result.is_err());
        assert!(matches!(result, Err(CopyError::Cancelled)));
        // Destination should not exist.
        assert!(!dst.exists());
    }

    // ── copy_file attribute preservation ──────────────────────────────

    /// Whole-second `SystemTime` `ago` seconds in the past. Subsecond
    /// precision is truncated so exact-equality assertions survive
    /// filesystem timestamp granularity (e.g. exFAT rounds to 2 s).
    fn whole_seconds_ago(ago: Duration) -> SystemTime {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        UNIX_EPOCH + Duration::from_secs(now_secs - ago.as_secs())
    }

    /// Backdate a file's modified time (needs a writable open).
    fn backdate_mtime(path: &Path, past: SystemTime) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }

    #[test]
    fn copy_file_preserves_source_modified_time() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        fs::write(&src, vec![0x42u8; 64 * 1024]).unwrap();
        let past = whole_seconds_ago(Duration::from_secs(2 * 24 * 3600));
        backdate_mtime(&src, past);

        let cancel = AtomicBool::new(false);
        copy_file(&src, &dst, &cancel, &mut |_| {}).unwrap();

        let dst_mtime = fs::metadata(&dst).unwrap().modified().unwrap();
        assert_eq!(
            dst_mtime, past,
            "copied file must carry the source's modified time, not the copy time"
        );
    }

    // Windows is the only platform CI runs tests on where std supports
    // setting/reading the creation time (macOS support stays best-effort
    // by design and is not pinned by an unvalidatable test).
    #[cfg(target_os = "windows")]
    #[test]
    fn copy_file_preserves_source_created_time() {
        use std::fs::FileTimes;

        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        fs::write(&src, vec![0x42u8; 64 * 1024]).unwrap();
        let past = whole_seconds_ago(Duration::from_secs(3 * 24 * 3600));
        fs::OpenOptions::new()
            .write(true)
            .open(&src)
            .unwrap()
            .set_times(FileTimes::new().set_created(past).set_modified(past))
            .unwrap();

        let cancel = AtomicBool::new(false);
        copy_file(&src, &dst, &cancel, &mut |_| {}).unwrap();

        let dst_created = fs::metadata(&dst).unwrap().created().unwrap();
        assert_eq!(
            dst_created, past,
            "copied file must carry the source's creation time"
        );
    }

    // ── detect_cards_from_mounts ──────────────────────────────────────

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    #[test]
    fn test_detect_cards_from_mounts_empty() {
        let cards = detect_cards_from_mounts("", Path::new("/sys"), far_deadline(), None);
        assert!(cards.is_empty());
    }

    #[test]
    fn test_detect_cards_from_mounts_ignores_system() {
        let mounts = "\
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
proc /proc proc rw 0 0
";
        let cards = detect_cards_from_mounts(mounts, Path::new("/sys"), far_deadline(), None);
        assert!(cards.is_empty());
    }

    // ── classify_mount (direct invocation via prerequisites) ──────────

    #[test]
    fn test_classify_mount_with_no_media_no_card() {
        let dir = TempDir::new().unwrap();
        let result = classify_mount(dir.path(), dir.path(), far_deadline());
        assert!(result.is_none(), "no media files → no card");
    }

    #[test]
    fn test_classify_mount_with_media_returns_sd_card() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("C0001.MP4"), b"data").unwrap();
        let result = classify_mount(dir.path(), dir.path(), far_deadline());
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.media_file_count, 1);
        assert!(info.total_bytes > 0);
    }

    // ── Symlink skip in collect_media_files_shallow ─────────────────────

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn test_collect_media_skips_symlink_dirs() {
        use std::os::unix::fs as unix_fs;

        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("clip.mp4"), b"data").unwrap();
        fs::write(dir.path().join("root_clip.mp4"), b"root").unwrap();

        // Symlink pointing back to the root cycle.
        let cycle = dir.path().join("cycle_back");
        let _ = unix_fs::symlink(dir.path(), &cycle);

        // Symlink pointing to a file (would be skipped).
        let file_link = dir.path().join("linked.mp4");
        let _ = unix_fs::symlink(sub.join("clip.mp4"), &file_link);

        let files = collect_media_files_shallow(dir.path());
        let names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name())
            .filter_map(|n| n.to_str())
            .collect();

        assert!(
            names.contains(&"root_clip.mp4"),
            "real file should be found"
        );
        assert!(
            !names.contains(&"cycle_back"),
            "symlink dir should be skipped"
        );
        assert!(
            !names.contains(&"linked.mp4"),
            "symlink file should be skipped"
        );
    }

    // ── Depth limit in collect_media_files_shallow ───────────────────────

    #[test]
    fn test_collect_media_depth_limit() {
        let dir = TempDir::new().unwrap();
        // Create a deep chain of directories beyond CARD_SCAN_DEPTH.
        let deep = dir.path().join("a/b/c/d/e/f/g/h/i/j");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deep.mp4"), b"data").unwrap();

        // Also a shallow file.
        fs::write(dir.path().join("shallow.mp4"), b"data").unwrap();

        let files = collect_media_files_shallow(dir.path());
        let names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name())
            .filter_map(|n| n.to_str())
            .collect();

        // The shallow file should be found, the deep one (depth > 6) should not.
        assert!(
            names.contains(&"shallow.mp4"),
            "shallow file should be found"
        );
        assert!(
            !names.contains(&"deep.mp4"),
            "deep file beyond depth limit should not be found"
        );
    }

    // ── Windows drive bitmask parsing (pure logic, no API calls) ────────

    #[test]
    fn test_drive_bitmask_parsing_logic() {
        // The production helper win_driver::enumerate iterates; test it
        // against known GetLogicalDrives masks. Bit 0 = A:, bit 2 = C:,
        // bit 25 = Z:.
        let mask: u32 = (1u32 << 0) | (1u32 << 2) | (1u32 << 25);
        assert_eq!(drive_letters_from_mask(mask), vec!['A', 'C', 'Z']);

        assert!(
            drive_letters_from_mask(0).is_empty(),
            "empty mask -> no drives"
        );
        assert_eq!(drive_letters_from_mask(1u32 << 2), vec!['C']);

        // High bits beyond 'Z' (>= 26) must be ignored.
        let mask = (1u32 << 25) | (1u32 << 26) | (1u32 << 31);
        assert_eq!(drive_letters_from_mask(mask), vec!['Z']);
    }

    // ── base_device_name ──────────────────────────────────────────────────

    /// Quick mock sysfs: create a `class/block/<name>/partition` file for
    /// partition devices (names ending with a digit or p + digits).
    fn mock_base_dev_sys(partition_devs: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        for dev in partition_devs {
            let p = dir.path().join("class").join("block").join(dev);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("partition"), "1").unwrap();
        }
        dir
    }

    #[test]
    fn test_base_device_name_sda() {
        let sys = mock_base_dev_sys(&["sda1", "sdb1", "sdc123"]);
        // sda — no partition file → returned unchanged.
        assert_eq!(base_device_name("sda", sys.path()), "sda");
        assert_eq!(base_device_name("sda1", sys.path()), "sda");
        assert_eq!(base_device_name("sdb1", sys.path()), "sdb");
        assert_eq!(base_device_name("sdc123", sys.path()), "sdc");
    }

    #[test]
    fn test_base_device_name_nvme() {
        let sys = mock_base_dev_sys(&["nvme0n1p1", "nvme0n1p3", "nvme1n1p10"]);
        assert_eq!(base_device_name("nvme0n1", sys.path()), "nvme0n1");
        assert_eq!(base_device_name("nvme0n1p1", sys.path()), "nvme0n1");
        assert_eq!(base_device_name("nvme0n1p3", sys.path()), "nvme0n1");
        assert_eq!(base_device_name("nvme1n1p10", sys.path()), "nvme1n1");
    }

    #[test]
    fn test_base_device_name_mmc() {
        let sys = mock_base_dev_sys(&["mmcblk0p1", "mmcblk0p12"]);
        assert_eq!(base_device_name("mmcblk0", sys.path()), "mmcblk0");
        assert_eq!(base_device_name("mmcblk0p1", sys.path()), "mmcblk0");
        assert_eq!(base_device_name("mmcblk0p12", sys.path()), "mmcblk0");
    }

    #[test]
    fn test_base_device_name_no_partition_file() {
        let sys = mock_base_dev_sys(&[]);
        assert_eq!(base_device_name("sda", sys.path()), "sda");
        assert_eq!(base_device_name("nvme0n1", sys.path()), "nvme0n1");
        assert_eq!(base_device_name("mmcblk0", sys.path()), "mmcblk0");
        assert_eq!(base_device_name("loop0", sys.path()), "loop0");
    }

    // ── is_dev_removable / is_card_like_device (with mock sysfs) ──────────

    /// Create a mock sysfs tree for testing removable / bus checks.
    /// - `removable_devs`: devices with `removable` flag set to 1
    /// - `usb_devs`: devices on a USB bus (removable=0, path contains /usb)
    /// - `mmc_devs`: devices on an MMC bus (removable=0, path contains /mmc)
    /// - `partition_devs`: partition names relative to the above groups;
    ///   each gets a `partition` file and no `removable` file.
    #[cfg(unix)]
    fn make_mock_sys(
        removable_devs: &[&str],
        usb_devs: &[&str],
        mmc_devs: &[&str],
        partition_devs: &[&str],
    ) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        for dev in removable_devs {
            let p = root.join("class").join("block").join(dev);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("removable"), "1").unwrap();
        }

        for dev in usb_devs {
            let symlink_target = root
                .join("devices")
                .join("pci0000:00")
                .join("0000:00:14.0")
                .join("usb1")
                .join("1-1")
                .join("1-1:1.0")
                .join("host0")
                .join("target0:0:0")
                .join("0:0:0:0")
                .join("block")
                .join(dev);
            fs::create_dir_all(&symlink_target).unwrap();
            fs::write(symlink_target.join("removable"), "0").unwrap();
            let link_path = root.join("class").join("block").join(dev);
            fs::create_dir_all(link_path.parent().unwrap()).unwrap();
            let _ = std::fs::remove_dir(&link_path);
            let _ = std::os::unix::fs::symlink(&symlink_target, &link_path);
        }

        for dev in mmc_devs {
            let symlink_target = root
                .join("devices")
                .join("pci0000:00")
                .join("0000:00:1a.0")
                .join("mmc_host")
                .join("mmc0")
                .join("mmc0:0001")
                .join("block")
                .join(dev);
            fs::create_dir_all(&symlink_target).unwrap();
            fs::write(symlink_target.join("removable"), "0").unwrap();
            let link_path = root.join("class").join("block").join(dev);
            fs::create_dir_all(link_path.parent().unwrap()).unwrap();
            let _ = std::fs::remove_dir(&link_path);
            let _ = std::os::unix::fs::symlink(&symlink_target, &link_path);
        }

        // Nvme — should NOT be card-like (removable=0, pci bus, not usb/mmc).
        let nvme_tgt = root
            .join("devices")
            .join("pci0000:00")
            .join("0000:00:1c.0")
            .join("nvme")
            .join("nvme0")
            .join("nvme0n1")
            .join("block")
            .join("nvme0n1");
        fs::create_dir_all(&nvme_tgt).unwrap();
        fs::write(nvme_tgt.join("removable"), "0").unwrap();
        let nvme_link = root.join("class").join("block").join("nvme0n1");
        fs::create_dir_all(nvme_link.parent().unwrap()).unwrap();
        let _ = std::fs::remove_dir(&nvme_link);
        let _ = std::os::unix::fs::symlink(&nvme_tgt, &nvme_link);

        // Partition devices: create `partition` and `size` files.
        for dev in partition_devs {
            let p = root.join("class").join("block").join(dev);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("partition"), "1").unwrap();
            fs::write(p.join("size"), "244306944").unwrap(); // ~120 MB
        }

        dir
    }

    #[cfg(unix)]
    #[test]
    fn test_is_dev_removable_found() {
        let sys = make_mock_sys(&["sdb"], &[], &[], &[]);
        assert!(is_dev_removable("sdb", sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_dev_removable_not_found() {
        let sys = make_mock_sys(&[], &[], &[], &[]);
        assert!(!is_dev_removable("nvme0n1", sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_card_like_device_removable_flag() {
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);
        assert!(is_card_like_device("/dev/sdb1", sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_card_like_device_usb_bus() {
        let sys = make_mock_sys(&[], &["sdc"], &[], &[]);
        assert!(is_card_like_device("/dev/sdc", sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_card_like_device_mmc_bus() {
        let sys = make_mock_sys(&[], &[], &["mmcblk0"], &[]);
        assert!(is_card_like_device("/dev/mmcblk0", sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_card_like_device_nvme_excluded() {
        let sys = make_mock_sys(&[], &[], &[], &[]);
        assert!(!is_card_like_device("/dev/nvme0n1", sys.path()));
    }

    // ── detect_cards_from_mounts (Linux mount-parsing) ──────────────────

    /// Create a tempdir with media files under a subpath.
    fn make_mount_with_media(label: &str, media_names: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join(label);
        fs::create_dir_all(&root).unwrap();
        for name in media_names {
            fs::write(root.join(name), b"video_data").unwrap();
        }
        (dir, root)
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_udisks2_path_passes_filtering() {
        let mounts = "\
/dev/sdb1 /run/media/viktoria/NONEXISTENT_UNIQUE_CARD_DIR_42 vfat rw 0 0
";
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);
        let cards = detect_cards_from_mounts(mounts, sys.path(), far_deadline(), None);
        // The mount directory doesn't exist, so classify_mount rejects it
        // (0 files). But the filter should accept it (sdb is removable,
        // sdb1 is its partition).
        assert!(cards.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_skips_gvfs_snap() {
        let mounts = "\
/dev/nvme0n1p2 / ext4 rw 0 0
gvfsd-fuse /run/user/1000/gvfs fuse rw 0 0
systemd-1 /run/snapd/ns/snapd-disk-annotate.mnt autofs rw 0 0
/dev/loop0 /snap/emacs/4391 squashfs ro 0 0
";
        let sys = make_mock_sys(&[], &[], &[], &[]);
        let cards = detect_cards_from_mounts(mounts, sys.path(), far_deadline(), None);
        assert!(cards.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_media_dir_paths_pass_filtering() {
        let mounts = "\
/dev/sdc1 /media/viktoria/EOS_DIGITAL vfat rw 0 0
/dev/sdd1 /mnt/card vfat rw 0 0
";
        let sys = make_mock_sys(&["sdc", "sdd"], &[], &[], &["sdc1", "sdd1"]);
        let cards = detect_cards_from_mounts(mounts, sys.path(), far_deadline(), None);
        assert!(cards.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_nvme_under_run_media_excluded() {
        let mounts = "\
/dev/nvme0n1p3 /run/media/viktoria/1440965240963B06 ntfs3 rw 0 0
";
        let sys = make_mock_sys(&[], &[], &[], &[]);
        let cards = detect_cards_from_mounts(mounts, sys.path(), far_deadline(), None);
        assert!(
            cards.is_empty(),
            "nvme under /run/media should be excluded by bus heuristic"
        );
    }

    #[test]
    fn test_classify_mount_real_dir_with_media_accepted() {
        let (_tmp, mp) = make_mount_with_media("EOS_DIGITAL", &["C0001.MP4"]);
        let info = classify_mount(&mp, &mp, far_deadline());
        assert!(info.is_some());
        assert_eq!(info.unwrap().media_file_count, 1);
    }

    // ── collect_mounted_devices ──────────────────────────────────────────

    #[test]
    fn test_collect_mounted_devices() {
        let mounts = "\
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/sdb1 /run/media/viktoria/disk vfat rw 0 0
proc /proc proc rw 0 0
gvfsd-fuse /run/user/1000/gvfs fuse rw 0 0
";
        let mounted = collect_mounted_devices(mounts);
        assert!(mounted.contains("/dev/nvme0n1p2"));
        assert!(mounted.contains("/dev/sdb1"));
        assert!(!mounted.contains("/proc"));
        assert_eq!(mounted.len(), 2);
    }

    // ── find_unmounted_card_partitions ───────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn test_find_unmounted_card_partitions_none_mounted() {
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);
        let mounts = ""; // nothing mounted
        let unmounted = find_unmounted_card_partitions(mounts, sys.path());
        // sdb1 is card-like (removable parent) and has no mount → should be found
        assert!(
            unmounted.iter().any(|d| d == "sdb1"),
            "sdb1 should be found as unmounted candidate"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_find_unmounted_card_partitions_already_mounted() {
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);
        let mounts = "/dev/sdb1 /run/media/viktoria/disk vfat rw 0 0\n";
        let unmounted = find_unmounted_card_partitions(mounts, sys.path());
        assert!(
            !unmounted.iter().any(|d| d == "sdb1"),
            "sdb1 mounted → should not be in unmounted list"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_find_unmounted_card_partitions_nvme_excluded() {
        let sys = make_mock_sys(&[], &[], &[], &["nvme0n1p3"]);
        let mounts = "";
        let unmounted = find_unmounted_card_partitions(mounts, sys.path());
        assert!(
            !unmounted.iter().any(|d| d == "nvme0n1p3"),
            "nvme partition should be excluded by bus heuristic"
        );
    }

    #[test]
    fn test_collect_mounted_devices_empty() {
        let mounted = collect_mounted_devices("");
        assert!(mounted.is_empty());
    }

    // ── ScanProgress ─────────────────────────────────────────────────────

    #[test]
    fn test_scan_progress_set_read_clear() {
        let p = ScanProgress::new();
        assert!(p.read().is_none());

        p.set("Scanning drive FOO…".to_string());
        assert_eq!(p.read().as_deref(), Some("Scanning drive FOO…"));

        p.clear();
        assert!(p.read().is_none());
    }

    #[test]
    fn test_scan_progress_default_is_none() {
        let p: ScanProgress = Default::default();
        assert!(p.read().is_none());
    }

    #[test]
    fn test_scan_progress_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<ScanProgress>();
        assert_sync::<ScanProgress>();
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_from_mounts_with_progress_fires_for_each_candidate() {
        let dir = tempfile::TempDir::new().unwrap();
        let mp = dir.path();
        // Place a media file so classify_mount accepts it.
        fs::write(mp.join("C0001.MP4"), b"data").unwrap();

        // The mount path must start with /media, /run/media, or /mnt to pass
        // the filter in detect_cards_from_mounts. Use /mnt/../tmp/... which
        // starts with /mnt as a prefix path component but resolves to the TempDir.
        let fake_mount = format!("/mnt/..{}", mp.display());
        let mounts = format!("/dev/sdb1 {} vfat rw 0 0", fake_mount);
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);

        let progress = ScanProgress::new();
        let cards = detect_cards_from_mounts(&mounts, sys.path(), far_deadline(), Some(&progress));

        // The progress cell should have been set with a message about the mount path.
        let last_msg = progress.read();
        assert!(last_msg.is_some(), "progress should have been set");
        let msg = last_msg.unwrap();
        assert!(
            msg.contains(&fake_mount),
            "progress message '{}' should contain mount path '{}'",
            msg,
            fake_mount,
        );

        // Ensure the card was properly discovered.
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].media_file_count, 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_detect_cards_with_progress_none_still_works() {
        let dir = tempfile::TempDir::new().unwrap();
        let mp = dir.path();
        fs::write(mp.join("C0001.MP4"), b"data").unwrap();

        let fake_mount = format!("/mnt/..{}", mp.display());
        let mounts = format!("/dev/sdb1 {} vfat rw 0 0", fake_mount);
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);

        let cards = detect_cards_from_mounts(&mounts, sys.path(), far_deadline(), None);
        assert_eq!(cards.len(), 1);
    }

    // ── MAX_CARD_FILES limit in collect_media_files_shallow ──────────────

    #[test]
    fn test_collect_media_files_cap_at_max() {
        let dir = TempDir::new().unwrap();
        // Create more media files than MAX_CARD_FILES.
        let sub = dir.path().join("DCIM");
        fs::create_dir_all(&sub).unwrap();
        for i in 0..MAX_CARD_FILES + 100 {
            fs::write(sub.join(format!("C{:04}.MP4", i)), b"x").unwrap();
        }

        let files = collect_media_files_shallow(dir.path());
        assert_eq!(files.len(), MAX_CARD_FILES);
    }

    // ── ScanProgress::with_forward ──────────────────────────────────────

    #[test]
    fn test_scan_progress_with_forward_forwards_to_callback() {
        let forwarded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fwd = Arc::clone(&forwarded);
        let p = ScanProgress::with_forward(move |msg| {
            fwd.lock().unwrap().push(msg);
        });

        p.set("Mounting /dev/sdb1…".to_string());
        p.set("Scanning drive F:…".to_string());

        let msgs = forwarded.lock().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0], "Mounting /dev/sdb1…");
        assert_eq!(msgs[1], "Scanning drive F:…");
    }

    #[test]
    fn test_scan_progress_with_forward_does_not_break_normal_read() {
        let p = ScanProgress::with_forward(|_| {});
        p.set("hello".to_string());
        assert_eq!(p.read().as_deref(), Some("hello"));
    }

    // ── SpeedMeter in run_offload_copy_job ──────────────────────────────

    /// Helper: create a minimal JobContext for testing.
    fn test_job_context() -> (JobContext, ProgressTracker) {
        let tracker = ProgressTracker::new(vec![UnitSpec {
            weight: 1.0,
            label: "test".into(),
        }]);
        let tracker_clone = tracker.clone();
        let cancel = CancelToken::new();
        let emit: Box<dyn Fn(crate::job::JobItem) + Send + Sync> = Box::new(|_| {});
        let ctx = JobContext {
            progress: tracker_clone,
            cancel,
            emit,
        };
        (ctx, tracker)
    }

    #[test]
    fn test_copy_job_single_device_completes() {
        let dir = TempDir::new().unwrap();

        // Create a 1 MiB source file.
        let src = dir.path().join("src.bin");
        let content = vec![0xABu8; 1 << 20]; // 1 MiB
        fs::write(&src, &content).unwrap();

        let dst = dir.path().join("dst.bin");

        let (ctx, _tracker) = test_job_context();
        let plans = vec![vec![CopyPlanItem {
            src: src.clone(),
            dst: dst.clone(),
            size: content.len() as u64,
        }]];
        let names = vec!["DEVICE".to_string()];
        let dest_parent = dir.path().to_path_buf();

        let result = run_offload_copy_job(&ctx, plans, names, dest_parent);
        assert!(result.is_ok(), "copy job should succeed");
        assert!(dst.exists(), "destination must exist after the copy");
        assert_eq!(
            fs::metadata(&dst).map(|m| m.len()).unwrap_or(0),
            content.len() as u64,
            "destination must match the source size"
        );
        // Speed is deliberately not asserted here: on tmpfs the copy
        // completes under the EMA's first-update floor, so
        // `snapshot().speed` (Some only when > 0) is not deterministic.
        // The speed property is owned by the SpeedMeter unit tests in
        // job.rs.
    }

    #[test]
    fn test_copy_job_two_files_complete() {
        let dir = TempDir::new().unwrap();

        // Two files of different sizes.
        let src1 = dir.path().join("src1.bin");
        let src2 = dir.path().join("src2.bin");
        fs::write(&src1, vec![0xABu8; 1 << 20]).unwrap(); // 1 MiB
        fs::write(&src2, vec![0xCDu8; 1 << 20]).unwrap(); // 1 MiB

        let dst1 = dir.path().join("dst1.bin");
        let dst2 = dir.path().join("dst2.bin");
        let (dst1_ref, dst2_ref) = (dst1.clone(), dst2.clone());

        let (ctx, tracker) = test_job_context();
        let plans = vec![vec![
            CopyPlanItem {
                src: src1,
                dst: dst1,
                size: 1 << 20,
            },
            CopyPlanItem {
                src: src2,
                dst: dst2,
                size: 1 << 20,
            },
        ]];
        let names = vec!["DEVICE".to_string()];
        let dest_parent = dir.path().to_path_buf();

        let result = run_offload_copy_job(&ctx, plans, names, dest_parent);
        assert!(result.is_ok(), "copy job should succeed");

        for (dst, expected) in [(&dst1_ref, 1u64 << 20), (&dst2_ref, 1u64 << 20)] {
            assert!(dst.exists(), "destination {} must exist", dst.display());
            assert_eq!(
                fs::metadata(dst).map(|m| m.len()).unwrap_or(0),
                expected,
                "destination {} must match the source size",
                dst.display()
            );
        }
        let _ = tracker; // progress tracker exercised by other copy tests
    }

    #[test]
    fn copy_job_preserves_source_modified_times() {
        let dir = TempDir::new().unwrap();

        let src_a = dir.path().join("clip_a.bin");
        let src_b = dir.path().join("clip_b.bin");
        fs::write(&src_a, vec![0x11u8; 64 * 1024]).unwrap();
        fs::write(&src_b, vec![0x22u8; 64 * 1024]).unwrap();
        let past_a = whole_seconds_ago(Duration::from_secs(5 * 24 * 3600));
        let past_b = whole_seconds_ago(Duration::from_secs(24 * 3600));
        backdate_mtime(&src_a, past_a);
        backdate_mtime(&src_b, past_b);

        let dst_a = dir.path().join("out_a.bin");
        let dst_b = dir.path().join("out_b.bin");
        let (ctx, _tracker) = test_job_context();
        let plans = vec![vec![
            CopyPlanItem {
                src: src_a,
                dst: dst_a.clone(),
                size: 64 * 1024,
            },
            CopyPlanItem {
                src: src_b,
                dst: dst_b.clone(),
                size: 64 * 1024,
            },
        ]];

        // Real copy backend: attribute preservation lives inside copy_file.
        let result = run_offload_copy_job(
            &ctx,
            plans,
            vec!["DEVICE".to_string()],
            dir.path().to_path_buf(),
        );
        assert!(result.is_ok(), "copy job should succeed");

        for (dst, expected) in [(&dst_a, past_a), (&dst_b, past_b)] {
            let mtime = fs::metadata(dst).unwrap().modified().unwrap();
            assert_eq!(
                mtime,
                expected,
                "destination {} must carry its source's modified time",
                dst.display()
            );
        }
    }

    // ── Byte-granular progress contract of run_offload_copy_job_with ────
    //
    // The copy backend's per-chunk byte callback must be forwarded to the
    // tracker while the file is still copying (not once per completed file),
    // and the overall fraction must move byte-linearly. The fakes below
    // sample the tracker *inside* the copy backend after every reported
    // chunk — deterministic, no threads or sleeps needed to observe
    // mid-copy state.

    /// What the tracker's overall fraction was after each reported chunk,
    /// in report order.
    type FractionSamples = Arc<Mutex<Vec<f32>>>;

    /// Build a fake copy backend that reports `chunks` cumulative
    /// increments of the actual source-file size (mirroring `copy_file`'s
    /// real-bytes contract), records the tracker fraction after each report
    /// into `samples`, then materialises the destination file so size-only
    /// verification passes.
    fn recording_fake_copy(
        chunks: u64,
        samples: FractionSamples,
        tracker: ProgressTracker,
    ) -> impl FnMut(&Path, &Path, &AtomicBool, &mut dyn FnMut(u64)) -> Result<(), CopyError> {
        move |src: &Path, dst: &Path, _cancel: &AtomicBool, on_progress: &mut dyn FnMut(u64)| {
            let file_bytes = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
            for step in 1..=chunks {
                on_progress(file_bytes * step / chunks);
                samples.lock().unwrap().push(tracker.snapshot().fraction);
            }
            fs::write(dst, vec![0u8; file_bytes as usize])
                .map_err(|e| CopyError::Io(format!("fake copy write: {e}")))?;
            Ok(())
        }
    }

    #[test]
    fn copy_job_reports_byte_granular_progress_during_file_copy() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        fs::write(&src, vec![0u8; 400]).unwrap();
        let dst = dir.path().join("dst.bin");

        let (ctx, tracker) = test_job_context();
        let plans = vec![vec![CopyPlanItem {
            src,
            dst: dst.clone(),
            size: 400,
        }]];
        let samples: FractionSamples = Arc::new(Mutex::new(Vec::new()));
        let mut copy_fn = recording_fake_copy(4, Arc::clone(&samples), tracker.clone());

        let result = run_offload_copy_job_with(
            &ctx,
            plans,
            vec!["DEV".to_string()],
            dir.path().to_path_buf(),
            &mut copy_fn,
        );
        assert!(result.is_ok(), "copy job should succeed");
        assert!(dst.exists());

        let recorded = samples.lock().unwrap().clone();
        assert_eq!(recorded.len(), 4, "one sample per reported chunk");
        assert!(
            recorded[0] > 0.0,
            "fraction must move during the first file's copy, samples={recorded:?}"
        );
        for pair in recorded.windows(2) {
            assert!(
                pair[1] > pair[0],
                "fraction must strictly increase per reported chunk, samples={recorded:?}"
            );
        }
        assert!(
            recorded[3] > 0.9 && recorded[3] < 1.0,
            "last in-file sample must be near-full but below 1.0: bytes reported is not \
             bytes durable — the exact full fraction is published by finish(), \
             samples={recorded:?}"
        );
        let final_snap = tracker.snapshot();
        assert!(
            (final_snap.fraction - 1.0).abs() < 0.001,
            "job must end at full"
        );
        assert_eq!(final_snap.units[0].state, UnitState::Done);
    }

    #[test]
    fn copy_job_progress_is_monotonic_across_files_within_a_device() {
        let dir = TempDir::new().unwrap();
        let plans = vec![{
            let mut ps = Vec::new();
            for i in 0..2 {
                let src = dir.path().join(format!("src{i}.bin"));
                fs::write(&src, vec![0u8; 400]).unwrap();
                ps.push(CopyPlanItem {
                    src,
                    dst: dir.path().join(format!("dst{i}.bin")),
                    size: 400,
                });
            }
            ps
        }];

        let (ctx, tracker) = test_job_context();
        let samples: FractionSamples = Arc::new(Mutex::new(Vec::new()));
        let mut copy_fn = recording_fake_copy(4, Arc::clone(&samples), tracker.clone());

        let result = run_offload_copy_job_with(
            &ctx,
            plans,
            vec!["DEV".to_string()],
            dir.path().to_path_buf(),
            &mut copy_fn,
        );
        assert!(result.is_ok(), "copy job should succeed");

        // 4 chunks per file × 2 files; device total 800 bytes. A fix that
        // forgot the done-bytes carry-over between files would restart the
        // fraction at 0 for the second file — the windows check catches it.
        let recorded = samples.lock().unwrap().clone();
        assert_eq!(recorded.len(), 8);
        for pair in recorded.windows(2) {
            assert!(
                pair[1] > pair[0],
                "fraction must be strictly increasing across both files, samples={recorded:?}"
            );
        }
        assert!(
            recorded[7] > 0.9 && recorded[7] < 1.0,
            "final in-file sample must be near-full but below 1.0 (durable-1.0 belongs to \
             finish()), samples={recorded:?}"
        );
    }

    #[test]
    fn copy_job_overall_fraction_is_byte_proportional_across_devices() {
        // Device A: one 400-byte file (weight 0.8), device B: one 100-byte
        // file (weight 0.2). Four reported chunks per file must move the
        // overall fraction 0.2 → 1.0 strictly monotonically.
        let dir = TempDir::new().unwrap();
        let mut plans_of_plans: Vec<Vec<CopyPlanItem>> = Vec::new();
        for (dev, size) in [(0u8, 400u64), (1, 100)] {
            let src = dir.path().join(format!("src{dev}.bin"));
            fs::write(&src, vec![0u8; size as usize]).unwrap();
            plans_of_plans.push(vec![CopyPlanItem {
                src,
                dst: dir.path().join(format!("dst{dev}.bin")),
                size,
            }]);
        }
        let names = vec!["CAM_A".to_string(), "CAM_B".to_string()];

        let samples: FractionSamples = Arc::new(Mutex::new(Vec::new()));
        let samples_for_job = Arc::clone(&samples);

        let mut supervisor = crate::job::JobSupervisor::new();
        let spec = JobSpec {
            kind: JobKind::OffloadCopy,
            name: "offload-copy-progress-test",
            units: offload_copy_unit_specs(&plans_of_plans, &names),
        };
        spawn_job::<JobFinal, _>(&mut supervisor, spec, move |ctx| {
            let mut copy_fn =
                recording_fake_copy(4, Arc::clone(&samples_for_job), ctx.progress.clone());
            run_offload_copy_job_with(
                ctx,
                plans_of_plans,
                names,
                dir.path().to_path_buf(),
                &mut copy_fn,
            )
        });

        // Predicate wait with deadline: poll until the job is reaped.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            supervisor.poll();
            if !supervisor.is_running(JobKind::OffloadCopy) {
                break;
            }
            assert!(Instant::now() < deadline, "copy job did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        supervisor.drain();

        let recorded = samples.lock().unwrap().clone();
        assert_eq!(recorded.len(), 8, "four chunks per device, two devices");
        assert!(
            recorded[0] > 0.0,
            "overall fraction must move during device A's copy, samples={recorded:?}"
        );
        for pair in recorded.windows(2) {
            assert!(
                pair[1] > pair[0],
                "overall fraction must strictly increase across devices, samples={recorded:?}"
            );
        }
        assert!(
            recorded[7] > 0.9 && recorded[7] < 1.0,
            "final in-flight sample must be near-full but below 1.0 (durable-1.0 belongs to \
             finish()), samples={recorded:?}"
        );
    }

    #[test]
    fn offload_copy_unit_specs_weights_are_byte_proportional() {
        let plans = vec![
            vec![
                CopyPlanItem {
                    src: PathBuf::from("a1"),
                    dst: PathBuf::from("x"),
                    size: 100,
                },
                CopyPlanItem {
                    src: PathBuf::from("a2"),
                    dst: PathBuf::from("x"),
                    size: 100,
                },
            ],
            vec![CopyPlanItem {
                src: PathBuf::from("b1"),
                dst: PathBuf::from("x"),
                size: 600,
            }],
        ];
        let names = vec!["A".to_string(), "B".to_string()];
        let specs = offload_copy_unit_specs(&plans, &names);
        assert_eq!(specs.len(), 2);
        assert!((specs[0].weight - 0.25).abs() < 1e-6, "200/800 bytes");
        assert!((specs[1].weight - 0.75).abs() < 1e-6, "600/800 bytes");
        assert_eq!(specs[0].label, "A");
        assert_eq!(specs[1].label, "B");
    }

    #[test]
    fn offload_copy_unit_specs_all_empty_falls_back_to_equal_weights() {
        let plans: Vec<Vec<CopyPlanItem>> = vec![vec![], vec![]];
        let names = vec!["A".to_string(), "B".to_string()];
        let specs = offload_copy_unit_specs(&plans, &names);
        assert!(
            (specs[0].weight - 0.5).abs() < 1e-6 && (specs[1].weight - 0.5).abs() < 1e-6,
            "degenerate zero-total plans must fall back to equal weights"
        );
    }

    // ── ProgressTracker message forwarding during scan ──────────────────

    #[cfg(unix)]
    #[test]
    fn test_run_offload_scan_job_forwarding_progress_message() {
        // This test verifies that ScanProgress::with_forward correctly
        // forwards messages to the ProgressTracker during a scan.
        // We exercise the forwarding mechanism via detect_cards_from_mounts.

        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("C0001.MP4"), b"data").unwrap();

        let fake_mount = format!("/mnt/..{}", dir.path().display());
        let mounts = format!("/dev/sdb1 {} vfat rw 0 0", fake_mount);
        let sys = make_mock_sys(&["sdb"], &[], &[], &["sdb1"]);

        let tracker = ProgressTracker::new(vec![]);
        let tracker_fwd = tracker.clone();
        let forward_msgs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fwd = Arc::clone(&forward_msgs);

        let scan_progress = ScanProgress::with_forward(move |msg| {
            tracker_fwd.set_message(msg.clone());
            fwd.lock().unwrap().push(msg);
        });

        // Run detect_cards_from_mounts with the forwarding ScanProgress.
        let cards =
            detect_cards_from_mounts(&mounts, sys.path(), far_deadline(), Some(&scan_progress));

        assert_eq!(cards.len(), 1);

        // The progress tracker's message should have been set.
        let tracker_msg = tracker.snapshot().message;
        assert!(
            !tracker_msg.is_empty(),
            "tracker should have a non-empty message after scan"
        );

        // The forwarded messages should include the mount path.
        let msgs = forward_msgs.lock().unwrap();
        assert!(!msgs.is_empty(), "at least one message should be forwarded");
        let combined = msgs.join(" | ");
        assert!(
            combined.contains("Scanning"),
            "forwarded messages should mention scanning, got: {combined}"
        );
    }

    // ── udisks_mount_with runner tests ────────────────────────────────────

    // ── run_offload_scan_job_with seam tests (driven via a real spawn_job) ──

    /// Drive `run_offload_scan_job_with` through a real `spawn_job` on a real
    /// supervisor and return the drained `JobEvent::Finished` event. This is
    /// the only place the OffloadScan job kind is exercised end-to-end.
    fn run_scan_job_to_finished(
        detect: impl Fn(&CancelToken, Option<&ScanProgress>) -> Result<Vec<SdCardInfo>, String>
            + Send
            + 'static,
    ) -> JobEvent {
        let mut supervisor = crate::job::JobSupervisor::new();
        let spec = JobSpec {
            kind: JobKind::OffloadScan,
            name: "offload-scan-test",
            units: vec![UnitSpec {
                weight: 1.0,
                label: "scan".into(),
            }],
        };
        spawn_job::<JobFinal, _>(&mut supervisor, spec, move |ctx| {
            run_offload_scan_job_with(ctx, detect)
        });

        // Predicate wait with deadline: poll until a Finished event drains.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            supervisor.poll(); // moves channel events into the events buffer
            let events = supervisor.drain();
            let finished = events
                .into_iter()
                .find(|e| matches!(e, JobEvent::Finished { .. }));
            if let Some(f) = finished {
                supervisor.shutdown(std::time::Duration::from_secs(1));
                return f;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timeout waiting for OffloadScan job to finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn test_run_offload_scan_job_with_ok_produces_offload_scan_final() {
        let event = run_scan_job_to_finished(|_cancel, _progress| {
            Ok(vec![card("TESTCAM", vec![("/mnt/a.wav", 10)], vec![true])])
        });
        match event {
            JobEvent::Finished {
                outcome: JobOutcome::Succeeded { .. },
                payload,
                ..
            } => match payload {
                JobFinal::OffloadScan { cards } => {
                    assert_eq!(cards.len(), 1);
                    assert_eq!(cards[0].device_name, "TESTCAM");
                }
                other => panic!("expected OffloadScan payload, got {other:?}"),
            },
            other => panic!("expected Succeeded Finished event, got {other:?}"),
        }
    }

    #[test]
    fn test_run_offload_scan_job_with_err_fails_job() {
        let event = run_scan_job_to_finished(|_cancel, _progress| Err("detector boom".to_string()));
        match event {
            JobEvent::Finished {
                outcome: JobOutcome::Failed { error, .. },
                ..
            } => {
                // The injected detector error must reach the outcome payload
                // verbatim (it is this test's own fixture string).
                assert_eq!(error, "detector boom");
            }
            other => panic!("expected Failed Finished event, got {other:?}"),
        }
    }

    #[test]
    fn test_run_offload_scan_job_with_cancelled_token_yields_cancelled() {
        // Pre-cancelled token: the job's first `ctx.cancel.check()` fails
        // before the detector is even called, mapping to JobError::Cancelled.
        let pre_cancelled = CancelToken::new();
        pre_cancelled.cancel();
        let tracker = ProgressTracker::new(vec![UnitSpec {
            weight: 1.0,
            label: "scan".into(),
        }]);
        let (emit_tx, _emit_rx) = std::sync::mpsc::channel();
        let ctx = JobContext {
            progress: tracker,
            cancel: pre_cancelled,
            emit: Box::new(move |item| {
                let _ = emit_tx.send(item);
            }),
        };
        let result = run_offload_scan_job_with(&ctx, |_cancel, _progress| Ok(Vec::new()));
        assert!(matches!(result, Err(JobError::Cancelled)));
    }

    #[test]
    fn test_run_offload_scan_job_with_detector_can_poll_cancel() {
        // A blocking detector polls the cancel token and returns an error
        // when cancelled — mirrors the PR-2 integration cancel seam.
        let cancel_flag = CancelToken::new();
        let cancel_for_detector = cancel_flag.clone();
        let tracker = ProgressTracker::new(vec![UnitSpec {
            weight: 1.0,
            label: "scan".into(),
        }]);
        let (emit_tx, _emit_rx) = std::sync::mpsc::channel();
        let ctx = JobContext {
            progress: tracker,
            cancel: cancel_flag,
            emit: Box::new(move |item| {
                let _ = emit_tx.send(item);
            }),
        };
        let handle = std::thread::spawn(move || {
            run_offload_scan_job_with(&ctx, move |cancel, _progress| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !cancel.is_cancelled() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "detector never cancelled"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err("cancelled by test".to_string())
            })
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        cancel_for_detector.cancel();
        let result = handle.join().expect("detector thread panicked");
        // The detector aborted because the token fired — cancellation takes
        // precedence, so the job maps to Cancelled, not Failed.
        assert!(matches!(result, Err(JobError::Cancelled)));
    }

    #[cfg(unix)]
    fn fake_output(status: i32, stdout: &str, stderr: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(status),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(windows)]
    fn fake_output(status: i32, stdout: &str, stderr: &str) -> std::process::Output {
        use std::os::windows::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(status as u32),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn mount_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("udisks-test-{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_udisks_mount_with_success() {
        let mp = mount_dir("success");
        let mp_str = mp.to_string_lossy().to_string();
        let mut runner = |_: &[String]| {
            Ok(fake_output(
                0,
                &format!("Mounted /dev/sdb1 at {}\n", mp_str),
                "",
            ))
        };
        let result = udisks_mount_with("/dev/sdb1", &mut runner).unwrap();
        assert_eq!(result, Some(mp));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_udisks_mount_with_failure_surfaces_stderr() {
        let mut runner = |_: &[String]| {
            Ok(fake_output(
                1,
                "",
                "Error mounting(/dev/sdb1): not authorized\n",
            ))
        };
        let err = udisks_mount_with("/dev/sdb1", &mut runner).unwrap_err();
        assert!(
            err.to_string().contains("not authorized"),
            "stderr must surface in the error, got: {}",
            err
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_udisks_mount_with_timeout() {
        let mut runner = |_: &[String]| Err(crate::subprocess::SubprocessFailure::TimedOut);
        let result = udisks_mount_with("/dev/sdb1", &mut runner);
        assert!(
            result.is_err(),
            "a timed-out mount must not be reported as success"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_udisks_mount_with_mountpoint_not_a_dir() {
        // udisksctl reported success but the printed path is not a directory —
        // treat as "already mounted / nothing to return" rather than an error.
        let mut runner = |_: &[String]| {
            Ok(fake_output(
                0,
                "Mounted /dev/sdb1 at /nonexistent/nope\n",
                "",
            ))
        };
        let result = udisks_mount_with("/dev/sdb1", &mut runner).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn completed_device_has_no_unit_message() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.wav");
        let dst = dir.path().join("out/a.wav");
        fs::write(&src, b"hello").unwrap();

        let (ctx, _rx) = test_job_context();
        let plans = vec![vec![CopyPlanItem { src, dst, size: 5 }]];
        let res = run_offload_copy_job_with(
            &ctx,
            plans,
            vec!["CAM".to_string()],
            dir.path().join("out"),
            &mut copy_file,
        );
        assert!(res.is_ok());
        let units = ctx.progress.snapshot().units;
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].state, UnitState::Done);
        assert!(
            units[0].message.is_empty(),
            "plainly completed device should have an empty message, got: {:?}",
            units[0].message
        );
    }

    #[test]
    fn unselected_device_is_skipped_not_completed() {
        let dir = TempDir::new().unwrap();
        let src_a = dir.path().join("a.wav");
        let dst_a = dir.path().join("out/A/a.wav");
        fs::write(&src_a, b"hello").unwrap();

        let (ctx, _rx) = test_job_context();
        let plans = vec![
            vec![CopyPlanItem {
                src: src_a,
                dst: dst_a,
                size: 5,
            }],
            Vec::new(),
        ];
        let res = run_offload_copy_job_with(
            &ctx,
            plans,
            vec!["A".to_string(), "B".to_string()],
            dir.path().join("out"),
            &mut copy_file,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                ..
            }) if completed_devices == vec!["A".to_string()]
        ));
        let units = ctx.progress.snapshot().units;
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].state, UnitState::Done);
        assert_eq!(units[1].state, UnitState::Skipped);
    }

    #[test]
    fn copy_file_removes_tmp_on_read_error() {
        let dir = TempDir::new().unwrap();
        // S3 shape: a directory named like a media file as the source.
        // On Unix, File::open succeeds on a directory and read() fails with EISDIR.
        let src_dir = dir.path().join("C0001.MP4");
        fs::create_dir(&src_dir).unwrap();
        let out_dir = dir.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        let dst = out_dir.join("C0001.MP4");
        let tmp = dst.with_extension("offload_tmp");

        let cancel = AtomicBool::new(false);
        let res = copy_file(&src_dir, &dst, &cancel, &mut |_| {});
        assert!(res.is_err(), "copying a directory must fail");
        assert!(
            !tmp.exists(),
            "temp file '{}' must be removed on failure",
            tmp.display()
        );
        assert!(!dst.exists(), "destination must not exist on failure");
    }

    #[test]
    fn decode_mount_field_table() {
        assert_eq!(decode_mount_field(r"HP\040Port\040Rep"), b"HP Port Rep");
        assert_eq!(decode_mount_field(r"a\011b\012c\134d"), b"a\tb\nc\\d");
        // Unknown / incomplete escapes stay literal.
        assert_eq!(decode_mount_field(r"foo\040"), b"foo ");
        assert_eq!(decode_mount_field(r"foo\04"), b"foo\\04");
        assert_eq!(decode_mount_field(r"foo\999bar"), b"foo\\999bar");
        assert_eq!(decode_mount_field(r"trailing\"), b"trailing\\");
        assert_eq!(decode_mount_field("plain"), b"plain");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn mount_candidates_unescapes_octal_sequences() {
        let sys = make_mock_sys(&[], &["sdc"], &[], &["sdc1"]);
        let mounts = "/dev/sdc1 /run/media/viktoria/HP\\040Port\\040Rep vfat ro,nosuid,nodev 0 0\n";
        let (cands, _skipped) = mount_candidates(mounts, sys.path(), Some("viktoria"));
        assert_eq!(
            cands,
            vec![PathBuf::from("/run/media/viktoria/HP Port Rep")]
        );
        assert_eq!(volume_label_for(&cands[0]), "HP Port Rep");
    }

    #[cfg(unix)]
    #[test]
    fn plan_copies_preserves_non_utf8_names_and_extensions() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let f1 = PathBuf::from(OsStr::from_bytes(b"/mnt/card/take_\x80.wav"));
        let f2 = PathBuf::from(OsStr::from_bytes(b"/mnt/card/take_\x81.wav"));
        let files = vec![(f1, 10), (f2, 20)];
        let plans = plan_copies_for_files_with_sizes(&files, "CAM", Path::new("/out"));
        assert_eq!(plans.len(), 2);
        let n1 = plans[0].dst.file_name().unwrap().to_string_lossy();
        let n2 = plans[1].dst.file_name().unwrap().to_string_lossy();
        assert_ne!(n1, n2, "distinct non-UTF-8 names must stay distinct");
        assert!(n1.ends_with(".wav"), "extension must be preserved: {n1}");
        assert!(n2.ends_with(".wav"), "extension must be preserved: {n2}");
        assert_ne!(n1, "unknown");
        assert_ne!(n2, "unknown");
    }

    #[test]
    fn classify_copy_io_table() {
        use std::io::ErrorKind;

        type ClassifyRow = (CopyOp, Option<i32>, ErrorKind, Platform, bool, &'static str);
        let rows: &[ClassifyRow] = &[
            // Source NotFound with mount present vs gone
            (
                CopyOp::SourceOpen,
                Some(2),
                ErrorKind::NotFound,
                Platform::Unix,
                true,
                "SourceMissing",
            ),
            (
                CopyOp::SourceOpen,
                Some(2),
                ErrorKind::NotFound,
                Platform::Unix,
                false,
                "CardGone",
            ),
            // Unix corruption / I/O codes
            (
                CopyOp::SourceRead,
                Some(5),
                ErrorKind::Other,
                Platform::Unix,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(117),
                ErrorKind::Other,
                Platform::Unix,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(123),
                ErrorKind::Other,
                Platform::Unix,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(116),
                ErrorKind::Other,
                Platform::Unix,
                true,
                "SourceUnreadableCorrupt",
            ),
            // Windows corruption / I/O codes
            (
                CopyOp::SourceRead,
                Some(1392),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(1393),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(23),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "SourceUnreadableCorrupt",
            ),
            (
                CopyOp::SourceRead,
                Some(1117),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "SourceUnreadableCorrupt",
            ),
            // Windows transient codes (21, 32, and 5 on SourceOpen)
            (
                CopyOp::SourceOpen,
                Some(21),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "Transient",
            ),
            (
                CopyOp::SourceRead,
                Some(32),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "Transient",
            ),
            (
                CopyOp::SourceOpen,
                Some(5),
                ErrorKind::PermissionDenied,
                Platform::Windows,
                true,
                "Transient",
            ),
            // Destination transient on Windows (5/21/32 on create/rename)
            (
                CopyOp::DestCreate,
                Some(32),
                ErrorKind::Other,
                Platform::Windows,
                true,
                "Transient",
            ),
            (
                CopyOp::DestRename,
                Some(5),
                ErrorKind::PermissionDenied,
                Platform::Windows,
                true,
                "Transient",
            ),
            // Destination unavailable
            (
                CopyOp::DestWrite,
                Some(28),
                ErrorKind::StorageFull,
                Platform::Unix,
                true,
                "DestinationUnavailable",
            ),
            (
                CopyOp::DestCreate,
                Some(13),
                ErrorKind::PermissionDenied,
                Platform::Unix,
                true,
                "DestinationUnavailable",
            ),
            (
                CopyOp::DestCreate,
                Some(123),
                ErrorKind::InvalidInput,
                Platform::Windows,
                true,
                "DestinationUnavailable",
            ),
        ];

        for &(op, raw, kind, platform, source_avail, expected) in rows {
            let err = classify_copy_io(op, raw, kind, platform, source_avail, "io".to_string());
            let matched = match expected {
                "SourceMissing" => matches!(err, CopyError::SourceMissing(_)),
                "CardGone" => matches!(err, CopyError::CardGone(_)),
                "SourceUnreadableCorrupt" => matches!(
                    err,
                    CopyError::SourceUnreadable {
                        corruption_hint: true,
                        ..
                    }
                ),
                "Transient" => matches!(err, CopyError::Transient(_)) && err.retryable(),
                "DestinationUnavailable" => matches!(err, CopyError::DestinationUnavailable(_)),
                other => panic!("unexpected tag {other}"),
            };
            assert!(
                matched,
                "row ({op:?}, {raw:?}, {kind:?}, {platform:?}, {source_avail}) expected {expected}, got {err:?}"
            );
        }
    }

    #[test]
    fn per_file_failure_continues_and_records_missing_sources() {
        let dir = TempDir::new().unwrap();
        let missing1 = dir.path().join("missing1.wav");
        let missing2 = dir.path().join("missing2.wav");
        let good = dir.path().join("good.wav");
        fs::write(&good, b"good bytes").unwrap();

        let out = dir.path().join("out");
        let plans = vec![vec![
            CopyPlanItem {
                src: missing1,
                dst: out.join("missing1.wav"),
                size: 10,
            },
            CopyPlanItem {
                src: missing2,
                dst: out.join("missing2.wav"),
                size: 10,
            },
            CopyPlanItem {
                src: good.clone(),
                dst: out.join("good.wav"),
                size: 10,
            },
        ]];

        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with(
            &ctx,
            plans,
            vec!["CAM".to_string()],
            out.clone(),
            &mut copy_file,
        );
        let completed = match res.expect("job should return Ok even with per-file failures") {
            JobFinal::OffloadCopy {
                completed_devices,
                failures,
                ..
            } => {
                assert!(completed_devices.is_empty());
                assert_eq!(failures.len(), 2);
                assert!(matches!(failures[0].error, CopyError::SourceMissing(_)));
                assert!(matches!(failures[1].error, CopyError::SourceMissing(_)));
                completed_devices
            }
            other => panic!("unexpected payload: {other:?}"),
        };
        assert!(completed.is_empty());
        assert_eq!(fs::read(out.join("good.wav")).unwrap(), b"good bytes");
        let units = ctx.progress.snapshot().units;
        assert_eq!(units[0].state, UnitState::Failed);
    }

    #[test]
    fn copy_retries_transient_failure_then_completes() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.wav");
        let dst = dir.path().join("out/a.wav");
        fs::write(&src, b"hello").unwrap();

        let mut calls = 0u8;
        let mut copy_fn = |s: &Path, d: &Path, c: &AtomicBool, p: &mut dyn FnMut(u64)| {
            calls += 1;
            p(3);
            if calls == 1 {
                return Err(CopyError::Transient("busy".to_string()));
            }
            copy_file(s, d, c, p)
        };
        let mut sleeps = Vec::new();
        let mut sleep_fn = |d: Duration| sleeps.push(d);
        let opts = CopyJobOptions::default();
        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with_options(
            &ctx,
            vec![vec![CopyPlanItem {
                src,
                dst: dst.clone(),
                size: 5,
            }]],
            vec!["CAM".to_string()],
            dir.path().join("out"),
            &mut copy_fn,
            &opts,
            &mut sleep_fn,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                ..
            }) if completed_devices == vec!["CAM".to_string()] && failures.is_empty()
        ));
        assert_eq!(calls, 2);
        assert_eq!(sleeps.len(), 1);
        assert_eq!(ctx.progress.snapshot().units[0].state, UnitState::Done);
    }

    #[test]
    fn copy_does_not_retry_missing_source() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.wav");
        fs::write(&src, b"hello").unwrap();
        let dst = dir.path().join("out/missing.wav");
        let mut calls = 0u8;
        let mut copy_fn = |_: &Path, _: &Path, _: &AtomicBool, _: &mut dyn FnMut(u64)| {
            calls += 1;
            Err(CopyError::SourceMissing("gone".to_string()))
        };
        let mut sleeps = Vec::new();
        let mut sleep_fn = |d: Duration| sleeps.push(d);
        let opts = CopyJobOptions::default();
        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with_options(
            &ctx,
            vec![vec![CopyPlanItem { src, dst, size: 5 }]],
            vec!["CAM".to_string()],
            dir.path().join("out"),
            &mut copy_fn,
            &opts,
            &mut sleep_fn,
        );
        assert!(res.is_ok());
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn copy_gives_up_after_max_attempts() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.wav");
        fs::write(&src, b"hello").unwrap();
        let dst = dir.path().join("out/a.wav");
        let mut calls = 0u8;
        let mut copy_fn = |_: &Path, _: &Path, _: &AtomicBool, _: &mut dyn FnMut(u64)| {
            calls += 1;
            Err(CopyError::Transient("still busy".to_string()))
        };
        let mut sleeps = Vec::new();
        let mut sleep_fn = |d: Duration| sleeps.push(d);
        let opts = CopyJobOptions {
            retry: RetryPolicy {
                max_attempts: 3,
                delays: vec![Duration::from_millis(10), Duration::from_millis(20)],
            },
            verify: VerifyMode::SizeOnly,
        };
        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with_options(
            &ctx,
            vec![vec![CopyPlanItem { src, dst, size: 5 }]],
            vec!["CAM".to_string()],
            dir.path().join("out"),
            &mut copy_fn,
            &opts,
            &mut sleep_fn,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy { failures, .. }) if failures.len() == 1
        ));
        assert_eq!(calls, 3);
        assert_eq!(sleeps.len(), 2);
        assert_eq!(ctx.progress.snapshot().units[0].state, UnitState::Failed);
    }

    #[test]
    fn card_gone_stops_device_but_continues_others() {
        let dir = TempDir::new().unwrap();
        let src_a1 = dir.path().join("a1.wav");
        let src_a2 = dir.path().join("a2.wav");
        let src_b1 = dir.path().join("b1.wav");
        fs::write(&src_a1, b"1234").unwrap();
        fs::write(&src_a2, b"5678").unwrap();
        fs::write(&src_b1, b"abcd").unwrap();

        let out = dir.path().join("out");
        let mut a_calls = 0u8;
        let mut copy_fn = |s: &Path, d: &Path, c: &AtomicBool, p: &mut dyn FnMut(u64)| {
            if s.file_name().and_then(|n| n.to_str()) == Some("a1.wav") {
                a_calls += 1;
                return Err(CopyError::CardGone("unmounted".to_string()));
            }
            copy_file(s, d, c, p)
        };
        let mut sleep_fn = |_: Duration| {};
        let opts = CopyJobOptions::default();
        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with_options(
            &ctx,
            vec![
                vec![
                    CopyPlanItem {
                        src: src_a1,
                        dst: out.join("A/a1.wav"),
                        size: 4,
                    },
                    CopyPlanItem {
                        src: src_a2,
                        dst: out.join("A/a2.wav"),
                        size: 4,
                    },
                ],
                vec![CopyPlanItem {
                    src: src_b1,
                    dst: out.join("B/b1.wav"),
                    size: 4,
                }],
            ],
            vec!["A".to_string(), "B".to_string()],
            out.clone(),
            &mut copy_fn,
            &opts,
            &mut sleep_fn,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                ..
            }) if completed_devices == vec!["B".to_string()] && failures.len() == 1
        ));
        assert_eq!(a_calls, 1, "a2.wav must not be attempted after CardGone");
        assert_eq!(ctx.progress.snapshot().units[0].state, UnitState::Failed);
        assert_eq!(ctx.progress.snapshot().units[1].state, UnitState::Done);
    }

    #[test]
    fn changed_source_size_is_skipped_and_flagged() {
        // S5 shape: file grew since scan; runner must skip it, remove any copy,
        // and record ChangedSinceScan.
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("clip.wav");
        fs::write(&src, b"1234567890").unwrap(); // actual 10 bytes
        let out = dir.path().join("out");
        let dst = out.join("clip.wav");

        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with(
            &ctx,
            vec![vec![CopyPlanItem {
                src,
                dst: dst.clone(),
                size: 5, // planned 5 bytes
            }]],
            vec!["CAM".to_string()],
            out,
            &mut copy_file,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy { failures, .. })
                if failures.len() == 1
                    && matches!(
                        failures[0].error,
                        CopyError::ChangedSinceScan {
                            expected: 5,
                            actual: 10
                        }
                    )
        ));
        assert!(!dst.exists(), "changed file must not remain at destination");
        assert_eq!(ctx.progress.snapshot().units[0].state, UnitState::Failed);
    }

    #[test]
    fn all_sources_missing_fails_device_with_card_gone() {
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("out");
        let plans = vec![vec![
            CopyPlanItem {
                src: dir.path().join("gone1.wav"),
                dst: out.join("gone1.wav"),
                size: 5,
            },
            CopyPlanItem {
                src: dir.path().join("gone2.wav"),
                dst: out.join("gone2.wav"),
                size: 5,
            },
        ]];

        let (ctx, _rx) = test_job_context();
        let res =
            run_offload_copy_job_with(&ctx, plans, vec!["CAM".to_string()], out, &mut copy_file);
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy { failures, .. })
                if failures.iter().any(|f| matches!(f.error, CopyError::CardGone(_)))
        ));
        let units = ctx.progress.snapshot().units;
        assert_eq!(units[0].state, UnitState::Failed);
    }

    #[test]
    fn scan_reports_unreadable_root_directory() {
        let root = PathBuf::from("/mnt/broken");
        let outcome = scan_media_files_with(&root, &|dir| {
            assert_eq!(dir, root);
            Err(std::io::Error::other("corrupt volume"))
        });
        assert!(outcome.files.is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, ScanIssueKind::DirectoryUnreadable);
        assert_eq!(outcome.issues[0].path, root);
    }

    #[test]
    fn scan_reports_entry_error_and_continues_with_siblings() {
        let root = PathBuf::from("/mnt/card");
        let good_dir = root.join("DCIM");
        let good_file = good_dir.join("C0001.MP4");
        let bad_dir = root.join("PRIVATE");

        let outcome = scan_media_files_with(&root, &|dir| {
            if dir == root {
                Ok(vec![
                    Ok(DirEntryInfo {
                        path: bad_dir.clone(),
                        file_name: "PRIVATE".into(),
                        file_type: Ok(dir_meta(&bad_dir)),
                    }),
                    Ok(DirEntryInfo {
                        path: good_dir.clone(),
                        file_name: "DCIM".into(),
                        file_type: Ok(dir_meta(&good_dir)),
                    }),
                ])
            } else if dir == bad_dir {
                Ok(vec![Err(std::io::Error::other("bad cluster"))])
            } else if dir == good_dir {
                Ok(vec![Ok(DirEntryInfo {
                    path: good_file.clone(),
                    file_name: "C0001.MP4".into(),
                    file_type: Err(std::io::Error::other("no filetype")),
                })])
            } else {
                panic!("unexpected dir {dir:?}");
            }
        });
        // Bad entry in PRIVATE recorded as EntryUnreadable; DCIM still visited.
        assert_eq!(outcome.issues.len(), 2);
        assert_eq!(outcome.issues[0].kind, ScanIssueKind::EntryUnreadable);
        assert_eq!(outcome.issues[1].kind, ScanIssueKind::EntryUnreadable);
    }

    #[test]
    fn scan_ignores_permission_denied_subdirectory() {
        let root = PathBuf::from("/mnt/card");
        let sys_dir = root.join("System Volume Information");
        let outcome = scan_media_files_with(&root, &|dir| {
            if dir == root {
                Ok(vec![Ok(DirEntryInfo {
                    path: sys_dir.clone(),
                    file_name: "System Volume Information".into(),
                    file_type: Err(std::io::Error::other("unused")),
                })])
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access denied",
                ))
            }
        });
        // Root's entry filetype error is recorded, but sub-dir PermissionDenied is ignored.
        // Test a clean PermissionDenied on a subdirectory directly:
        let outcome2 = scan_media_files_with(&root, &|dir| {
            if dir == root {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access denied",
                ))
            } else {
                Ok(Vec::new())
            }
        });
        assert!(
            outcome2.issues.is_empty(),
            "PermissionDenied must not produce a scan issue"
        );
        let _ = outcome;
    }

    #[cfg(unix)]
    #[test]
    fn scan_real_fs_continues_past_permission_denied_dir() {
        use std::os::unix::fs::PermissionsExt;

        // Skip if running as root (root bypasses mode 000).
        if std::env::var("USER").as_deref() == Ok("root") {
            return;
        }
        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        let open = dir.path().join("open");
        fs::create_dir(&locked).unwrap();
        fs::create_dir(&open).unwrap();
        fs::write(open.join("clip.wav"), b"audio").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let outcome = scan_media_files(dir.path());

        // Restore permissions so TempDir cleanup succeeds.
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].name, "clip.wav");
        assert!(
            outcome.issues.is_empty(),
            "mode-000 dir (PermissionDenied) should be ignored, got: {:?}",
            outcome.issues
        );
    }

    fn dir_meta(p: &Path) -> fs::FileType {
        fs::metadata(p)
            .or_else(|_| fs::metadata(Path::new(".")))
            .unwrap()
            .file_type()
    }

    #[test]
    fn build_copy_plan_avoids_cross_card_collision() {
        // S1 shape: two cards with the same device_name both have C0001.WAV.
        let dir = TempDir::new().unwrap();
        let card_a_dir = dir.path().join("card_a");
        let card_b_dir = dir.path().join("card_b");
        fs::create_dir_all(&card_a_dir).unwrap();
        fs::create_dir_all(&card_b_dir).unwrap();
        let fa = card_a_dir.join("C0001.WAV");
        let fb = card_b_dir.join("C0001.WAV");
        fs::write(&fa, b"AAAA1111").unwrap();
        fs::write(&fb, b"BBBB2222").unwrap();

        let mut card_a = card("CAM", vec![(fa.to_str().unwrap(), 8)], vec![true]);
        card_a.mount = card_a_dir;
        let mut card_b = card("CAM", vec![(fb.to_str().unwrap(), 8)], vec![true]);
        card_b.mount = card_b_dir;

        let plan = build_copy_plan(&[card_a, card_b], dir.path(), "2026-12-27").unwrap();
        assert_eq!(plan.device_plans.len(), 2);
        let dst_a = plan.device_plans[0][0].dst.clone();
        let dst_b = plan.device_plans[1][0].dst.clone();
        assert_ne!(
            dst_a, dst_b,
            "cross-card collision must produce distinct destinations"
        );

        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with(
            &ctx,
            plan.device_plans,
            plan.device_names,
            plan.dest_parent,
            &mut copy_file,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                ..
            }) if completed_devices.len() == 2 && failures.is_empty()
        ));
        assert_eq!(fs::read(dst_a).unwrap(), b"AAAA1111");
        assert_eq!(fs::read(dst_b).unwrap(), b"BBBB2222");
    }

    #[test]
    fn existing_destination_with_different_content_is_suffixed_not_overwritten() {
        // S6 shape: dst already exists with different bytes → old bytes intact,
        // new bytes land under " (2)", warning recorded.
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("C0001.WAV");
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(&src, b"NEW_DATA").unwrap();
        let dst = out.join("C0001.WAV");
        {
            let mut f = fs::File::create(&dst).unwrap();
            f.write_all(b"OLD_DATA").unwrap();
            let older = std::time::SystemTime::now() - Duration::from_secs(10);
            f.set_times(fs::FileTimes::new().set_modified(older))
                .unwrap();
        }

        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_with(
            &ctx,
            vec![vec![CopyPlanItem {
                src,
                dst: dst.clone(),
                size: 8,
            }]],
            vec!["CAM".to_string()],
            out.clone(),
            &mut copy_file,
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                warnings,
            }) if completed_devices == vec!["CAM".to_string()]
                && failures.is_empty()
                && warnings.len() == 1
        ));
        assert_eq!(fs::read(&dst).unwrap(), b"OLD_DATA");
        assert_eq!(fs::read(out.join("C0001 (2).WAV")).unwrap(), b"NEW_DATA");
    }

    #[test]
    fn rerunning_completed_plan_skips_existing_identical_files() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("C0001.WAV");
        let out = dir.path().join("out");
        fs::write(&src, b"SAME_BYTES").unwrap();

        let plan = vec![vec![CopyPlanItem {
            src: src.clone(),
            dst: out.join("C0001.WAV"),
            size: 10,
        }]];

        let (ctx1, _rx1) = test_job_context();
        let res1 = run_offload_copy_job_with(
            &ctx1,
            plan.clone(),
            vec!["CAM".to_string()],
            out.clone(),
            &mut copy_file,
        );
        assert!(res1.is_ok());

        // Second run: must not copy again (no temp file, no "(2)" suffix).
        let mut copy_calls = 0u32;
        let mut spy = |s: &Path, d: &Path, c: &AtomicBool, p: &mut dyn FnMut(u64)| {
            copy_calls += 1;
            copy_file(s, d, c, p)
        };
        let (ctx2, _rx2) = test_job_context();
        let res2 =
            run_offload_copy_job_with(&ctx2, plan, vec!["CAM".to_string()], out.clone(), &mut spy);
        assert!(matches!(
            res2,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                warnings,
            }) if completed_devices == vec!["CAM".to_string()]
                && failures.is_empty()
                && warnings.is_empty()
        ));
        assert_eq!(copy_calls, 0, "identical existing copy must be skipped");
        assert!(!out.join("C0001 (2).WAV").exists());
    }

    #[test]
    fn card_identity_detects_swapped_card_and_missing_mount() {
        let dir = TempDir::new().unwrap();
        let mount_a = dir.path().join("card_a");
        let mount_b = dir.path().join("card_b");
        let out = dir.path().join("out");
        fs::create_dir_all(&mount_a).unwrap();
        fs::create_dir_all(&mount_b).unwrap();
        let fa = mount_a.join("a.wav");
        let fb = mount_b.join("b.wav");
        fs::write(&fa, b"aaaa").unwrap();
        fs::write(&fb, b"bbbb").unwrap();

        let id_b = probe_card_identity(&mount_b).expect("probe_card_identity should succeed");

        let devices = vec![
            DeviceCopySpec {
                name: "A".to_string(),
                plans: vec![CopyPlanItem {
                    src: fa,
                    dst: out.join("A/a.wav"),
                    size: 4,
                }],
                mount_root: Some(dir.path().join("card_a_removed")),
                expected_identity: None,
            },
            DeviceCopySpec {
                name: "B".to_string(),
                plans: vec![CopyPlanItem {
                    src: fb,
                    dst: out.join("B/b.wav"),
                    size: 4,
                }],
                mount_root: Some(mount_b),
                expected_identity: Some(CardIdentity {
                    volume_id: id_b.volume_id.wrapping_add(1),
                    source_device: None,
                }),
            },
        ];

        let opts = CopyJobOptions::default();
        let (ctx, _rx) = test_job_context();
        let res = run_offload_copy_job_for_devices(
            &ctx,
            devices,
            out,
            &mut copy_file,
            &opts,
            &mut |_| {},
        );
        assert!(matches!(
            res,
            Ok(JobFinal::OffloadCopy {
                completed_devices,
                failures,
                ..
            }) if completed_devices.is_empty()
                && failures.len() == 2
                && matches!(failures[0].error, CopyError::CardGone(_))
                && matches!(failures[1].error, CopyError::CardSwapped(_))
        ));
    }

    #[test]
    fn checksum_readback_catches_corrupt_tmp_and_normal_copy_passes() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("clip.wav");
        fs::write(&src, b"original audio bytes 1234567890").unwrap();

        // Normal checksum copy passes.
        let dst_ok = dir.path().join("out_ok/clip.wav");
        fs::create_dir_all(dst_ok.parent().unwrap()).unwrap();
        let cancel = AtomicBool::new(false);
        copy_file_with_verify(
            &src,
            &dst_ok,
            &cancel,
            &mut |_| {},
            VerifyMode::Checksum,
            &mut |_| {},
        )
        .expect("normal checksum copy should pass");
        assert_eq!(
            fs::read(&dst_ok).unwrap(),
            b"original audio bytes 1234567890"
        );

        // Corrupting the temp file after sync_all before readback fails with
        // VerifyFailed::Checksum and leaves neither tmp nor final dst.
        let dst_bad = dir.path().join("out_bad/clip.wav");
        fs::create_dir_all(dst_bad.parent().unwrap()).unwrap();
        let err = copy_file_with_verify(
            &src,
            &dst_bad,
            &cancel,
            &mut |_| {},
            VerifyMode::Checksum,
            &mut |tmp| {
                let mut bytes = fs::read(tmp).unwrap();
                bytes[0] ^= 0xFF;
                fs::write(tmp, &bytes).unwrap();
            },
        )
        .unwrap_err();
        assert_eq!(err, CopyError::VerifyFailed(VerifyFailure::Checksum));
        assert!(!dst_bad.exists());
        assert!(!dst_bad.with_extension("offload_tmp").exists());
    }

    #[test]
    fn udisks_mount_with_retry_succeeds_after_transient_failures() {
        let dir = TempDir::new().unwrap();
        let mp = dir.path().join("CARD");
        fs::create_dir(&mp).unwrap();
        let mp_str = mp.to_string_lossy().to_string();

        let mut calls = 0u8;
        let mut runner = |_: &[String]| {
            calls += 1;
            if calls < 3 {
                Ok(fake_output(1, "", "busy"))
            } else {
                Ok(fake_output(
                    0,
                    &format!("Mounted /dev/sdb1 at {}\n", mp_str),
                    "",
                ))
            }
        };
        let mut sleeps = Vec::new();
        let mut read_mounts = || String::new();
        let mut sleep_fn = |d: Duration| sleeps.push(d);

        let res =
            udisks_mount_with_retry("/dev/sdb1", &mut runner, &mut read_mounts, &mut sleep_fn);
        assert_eq!(res.unwrap(), Some(mp));
        assert_eq!(calls, 3);
        assert_eq!(sleeps.len(), 2);
    }

    #[test]
    fn new_mount_paths_returns_only_new_mounts() {
        let before = vec![PathBuf::from("/mnt/a"), PathBuf::from("/mnt/b")];
        let after = vec![
            PathBuf::from("/mnt/a"),
            PathBuf::from("/mnt/b"),
            PathBuf::from("/mnt/c"),
        ];
        assert_eq!(
            new_mount_paths(&before, &after),
            vec![PathBuf::from("/mnt/c")]
        );
    }

    #[test]
    fn user_media_prefix_handles_some_and_none() {
        assert_eq!(user_media_prefix(Some("alice")), "/run/media/alice/");
        assert_eq!(user_media_prefix(Some("")), "/run/media/");
        assert_eq!(user_media_prefix(None), "/run/media/");
    }

    #[test]
    fn dirty_warning_only_fires_when_some_true() {
        assert!(dirty_warning(None).is_none());
        assert!(dirty_warning(Some(false)).is_none());
        assert!(dirty_warning(Some(true)).is_some());
    }
}
