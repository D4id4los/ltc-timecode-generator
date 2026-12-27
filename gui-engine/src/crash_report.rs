//! Crash reports (`plans/2026-12-27-fault-reporting-bug-report-plan.md`, step 6).
//!
//! A panic anywhere in the process writes a text report under the config
//! directory (`<config>/crash-reports/crash-<stamp>-<pid>.txt`). The next
//! engine start lists the newest ones as `FaultKind::PreviousCrash` alerts.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use log::error;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What the panic hook extracted from a panic, before the record is built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanicDetails {
    pub message: String,
    pub location: Option<String>,
    pub thread: Option<String>,
}

pub fn panic_details(info: &std::panic::PanicHookInfo<'_>) -> PanicDetails {
    PanicDetails {
        message: info.payload_as_str().unwrap_or("unknown panic").to_string(),
        location: info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())),
        thread: std::thread::current().name().map(str::to_string),
    }
}

pub fn crash_info_from_panic(details: PanicDetails, now: SystemTime) -> CrashInfo {
    CrashInfo {
        message: details.message,
        location: details.location,
        thread: details.thread,
        time: now,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        build_profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
        .to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        backtrace: std::backtrace::Backtrace::force_capture().to_string(),
    }
}

/// `crash-reports` under the config directory; `None` without one.
pub fn crash_reports_dir() -> Option<PathBuf> {
    crate::config::config_base_dir().map(|d| d.join("crash-reports"))
}

/// The whole logic of the panic hook: build the record from `info`, write
/// it under `reports_dir` and log where it went. Returns the report path.
///
/// Runs inside a panic, so nothing on this path may panic (no `unwrap`,
/// `expect` or indexing) — a panic inside a hook aborts the process.
pub fn handle_panic(
    info: &std::panic::PanicHookInfo<'_>,
    reports_dir: Option<&Path>,
) -> Option<PathBuf> {
    let Some(dir) = reports_dir else {
        error!("The app panicked, but no config directory is available for a crash report");
        return None;
    };
    let record = crash_info_from_panic(panic_details(info), SystemTime::now());
    match write_crash_report(dir, &record) {
        Ok(path) => {
            error!(
                "The app panicked; crash report written to {}",
                path.display()
            );
            Some(path)
        }
        Err(e) => {
            error!("The app panicked, and the crash report could not be written: {e}");
            None
        }
    }
}

/// Install the process-wide panic hook: writes a crash report into
/// `<config>/crash-reports`, then chains to the previous hook (the
/// standard stderr message still appears). The report goes first so a
/// previous hook that itself panics cannot cost the report. Idempotent;
/// returns whether this call installed it. Never call it from a test —
/// see the module tests.
pub fn install_panic_hook() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return false;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The report directory is resolved at panic time, not at install
        // time, so it follows the config override in force.
        let reports_dir = crash_reports_dir();
        // Belt and braces: should writing the report ever panic, the
        // process must still unwind the original panic instead of aborting.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = handle_panic(info, reports_dir.as_deref());
        }));
        previous(info);
    }));
    true
}

/// Run `body`; a panic inside it is caught and logged, returning `false`.
/// Used for threads whose death must end cleanly (the engine thread).
pub fn run_guarded(name: &str, body: impl FnOnce()) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(()) => true,
        Err(_) => {
            error!("thread '{name}' terminated by a panic");
            false
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashInfo {
    pub message: String,
    pub location: Option<String>,
    pub thread: Option<String>,
    pub time: SystemTime,
    pub app_version: String,
    pub build_profile: String,
    pub os: String,
    pub arch: String,
    pub backtrace: String,
}

/// Typed failure of the crash-report file layer. `Display` renders the
/// legacy prose (R4); `std::error::Error` because the errors propagate
/// with `?` into the Slint entry point (R5).
#[derive(Debug)]
pub enum CrashReportError {
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Malformed {
        path: PathBuf,
        line: usize,
    },
    Rename {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for CrashReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CrashReportError::Write { path, source } => {
                write!(
                    f,
                    "could not write crash report {}: {source}",
                    path.display()
                )
            }
            CrashReportError::Read { path, source } => {
                write!(
                    f,
                    "could not read crash report {}: {source}",
                    path.display()
                )
            }
            CrashReportError::Malformed { path, line } => {
                write!(
                    f,
                    "crash report {} is malformed at line {line}",
                    path.display()
                )
            }
            CrashReportError::Rename { path, source } => {
                write!(
                    f,
                    "could not dismiss crash report {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for CrashReportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CrashReportError::Write { source, .. }
            | CrashReportError::Read { source, .. }
            | CrashReportError::Rename { source, .. } => Some(source),
            CrashReportError::Malformed { .. } => None,
        }
    }
}

const HEADER_FIRST_LINE: &str = "LTC Timecode Generator crash report";
const BACKTRACE_KEY: &str = "backtrace:";
const UNKNOWN: &str = "unknown";

/// `LTC Timecode Generator crash report` on the first line.
pub fn render_crash_report(info: &CrashInfo) -> String {
    let time: chrono::DateTime<chrono::Local> = info.time.into();
    let mut text = String::new();
    let _ = writeln!(
        text,
        "{HEADER_FIRST_LINE}\nversion: {}\nbuild: {}\nos: {} {}\ntime: {}\nthread: {}\nlocation: {}\nmessage: {}\n{BACKTRACE_KEY}\n{}",
        info.app_version,
        info.build_profile,
        info.os,
        info.arch,
        time.to_rfc3339(),
        info.thread.as_deref().unwrap_or(UNKNOWN),
        info.location.as_deref().unwrap_or(UNKNOWN),
        escape_message(&info.message),
        info.backtrace,
    );
    text
}

/// One report line: `\n` for newlines, `\r` for carriage returns and
/// `\\` for backslashes, so a multi-line panic message cannot forge
/// header lines and no character is lost to line trimming.
fn escape_message(message: &str) -> String {
    let mut escaped = String::with_capacity(message.len());
    for ch in message.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn unescape_message(escaped: &str) -> String {
    let mut message = String::with_capacity(escaped.len());
    let mut chars = escaped.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n') => message.push('\n'),
                Some('r') => message.push('\r'),
                Some('\\') => message.push('\\'),
                // Not an escape: keep the backslash and what follows it.
                Some(next) => {
                    message.push('\\');
                    message.push(next);
                }
                None => message.push('\\'),
            },
            _ => message.push(ch),
        }
    }
    message
}

/// Write `info` as a new report file in `dir` (created when missing).
/// Name: `crash-<YYYYMMDD-HHMMSSmmm>-<pid>.txt`, `-<n>` appended on collision.
pub fn write_crash_report(dir: &Path, info: &CrashInfo) -> Result<PathBuf, CrashReportError> {
    std::fs::create_dir_all(dir).map_err(|source| CrashReportError::Write {
        path: dir.to_path_buf(),
        source,
    })?;
    let text = render_crash_report(info);
    let time: chrono::DateTime<chrono::Local> = info.time.into();
    let stem = format!(
        "crash-{}-{}",
        time.format("%Y%m%d-%H%M%S%3f"),
        std::process::id()
    );
    let mut n: u64 = 0;
    loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = dir.join(format!("{stem}{suffix}.txt"));
        // `create_new` decides the collision — no check-then-write race.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(source) = file.write_all(text.as_bytes()) {
                    // A half-written report is worse than none: drop it.
                    let _ = std::fs::remove_file(&path);
                    return Err(CrashReportError::Write { path, source });
                }
                return Ok(path);
            }
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
                continue;
            }
            Err(source) => return Err(CrashReportError::Write { path, source }),
        }
    }
}

fn is_pending_report(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "txt")
}

/// Newest first: by modification time, then by name; same-stem collisions
/// (`-<n>`) are later than their unsuffixed original.
fn recency_key(path: &Path) -> (SystemTime, std::ffi::OsString, u32) {
    let modified = path
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let stem = path
        .file_stem()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    let collision = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit_once('-'))
        .and_then(|(_, n)| n.parse::<u32>().ok())
        .unwrap_or(0);
    (modified, stem, collision)
}

/// `*.txt` reports in `dir` that were not dismissed, newest first.
pub fn pending_crash_reports(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pending: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_pending_report(p))
        .collect();
    pending.sort_by_key(|p| std::cmp::Reverse(recency_key(p)));
    pending
}

fn header_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key).map(|v| v.trim_end_matches('\r'))
}

/// Parse the header written by [`render_crash_report`]; everything after
/// `backtrace:` is the verbatim backtrace.
pub fn load_crash_report(path: &Path) -> Result<CrashInfo, CrashReportError> {
    let text = std::fs::read_to_string(path).map_err(|source| CrashReportError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    match parse_crash_report(&text) {
        Ok(info) => Ok(info),
        Err(line) => Err(CrashReportError::Malformed {
            path: path.to_path_buf(),
            line,
        }),
    }
}

/// `Ok` on a well-formed report, `Err(line)` at the first line that does
/// not carry the expected header key (1-based).
fn parse_crash_report(text: &str) -> Result<CrashInfo, usize> {
    let mut lines = text.lines().enumerate();
    // 1-based number of the next line, for the `Malformed` report.
    let mut next_line = || {
        lines
            .next()
            .map(|(n, l)| (n + 1, l))
            .ok_or_else(|| text.lines().count() + 1)
    };
    let (n, line) = next_line()?;
    if line != HEADER_FIRST_LINE {
        return Err(n);
    }
    macro_rules! field {
        ($key:literal) => {{
            let (n, line) = next_line()?;
            header_value(line, $key).ok_or(n)?
        }};
    }
    let app_version = field!("version: ").to_string();
    let build_profile = field!("build: ").to_string();
    let os_line = next_line()?;
    let os_arch = header_value(os_line.1, "os: ").ok_or(os_line.0)?;
    let (os, arch) = os_arch.split_once(' ').ok_or(os_line.0)?;
    let time_line = next_line()?;
    let time = chrono::DateTime::parse_from_rfc3339(
        header_value(time_line.1, "time: ").ok_or(time_line.0)?,
    )
    .map_err(|_| time_line.0)?
    .into();
    let thread = field!("thread: ");
    let thread = (thread != UNKNOWN).then(|| thread.to_string());
    let location = field!("location: ");
    let location = (location != UNKNOWN).then(|| location.to_string());
    let message = unescape_message(field!("message: "));
    let (n, line) = next_line()?;
    if line != BACKTRACE_KEY {
        return Err(n);
    }
    let backtrace = lines.map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    Ok(CrashInfo {
        message,
        location,
        thread,
        time,
        app_version,
        build_profile,
        os: os.to_string(),
        arch: arch.to_string(),
        backtrace,
    })
}

/// Raw text of the newest pending report in `dir`.
pub fn latest_crash_report_text(dir: &Path) -> Option<(PathBuf, String)> {
    let path = pending_crash_reports(dir).into_iter().next()?;
    let text = std::fs::read_to_string(&path).ok()?;
    Some((path, text))
}

/// The first `lines` lines of the report at `path` (its header plus the
/// start of the backtrace), joined with newlines. Empty when it cannot be
/// read — the caller has already validated the file.
pub fn report_head(path: &Path, lines: usize) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.lines().take(lines).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

/// Rename to `<name>.dismissed` so the report is no longer pending.
pub fn mark_dismissed(path: &Path) -> Result<(), CrashReportError> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".dismissed");
    let dismissed = path.with_file_name(name);
    std::fs::rename(path, &dismissed).map_err(|source| CrashReportError::Rename {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CrashInfo {
        CrashInfo {
            message: "index out of bounds: the len is 3 but the index is 7".into(),
            location: Some("src/engine.rs:120:44".into()),
            thread: Some("gui-engine".into()),
            time: SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 0),
            app_version: "9.8.7".into(),
            build_profile: "test".into(),
            os: "plan9".into(),
            arch: "risc-v".into(),
            backtrace: "frame 0\nframe 1\nframe 2".into(),
        }
    }

    fn with_message(message: &str) -> CrashInfo {
        let mut info = sample();
        info.message = message.into();
        info
    }

    fn write_sample(dir: &Path, message: &str) -> PathBuf {
        write_crash_report(dir, &with_message(message)).expect("write")
    }

    #[test]
    fn crash_report_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_crash_report(dir.path(), &sample()).expect("write");
        assert_eq!(load_crash_report(&path).expect("load"), sample());
    }

    #[test]
    fn crash_report_names_are_unique_within_one_millisecond() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = write_sample(dir.path(), "a");
        let b = write_sample(dir.path(), "b");
        assert_ne!(a, b);
        assert!(a.exists() && b.exists());
    }

    #[test]
    fn crash_report_escapes_newlines_in_the_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_sample(dir.path(), "line one\nline two \\ tail");
        assert_eq!(
            load_crash_report(&path).expect("load"),
            with_message("line one\nline two \\ tail")
        );
        let text = std::fs::read_to_string(&path).expect("read");
        let message_line = text
            .lines()
            .find(|l| l.starts_with("message: "))
            .expect("message key");
        assert_eq!(message_line, "message: line one\\nline two \\\\ tail");
    }

    #[test]
    fn crash_report_escapes_carriage_returns_in_the_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_sample(dir.path(), "line one\r\nline two\r");
        assert_eq!(
            load_crash_report(&path).expect("load"),
            with_message("line one\r\nline two\r")
        );
        let text = std::fs::read_to_string(&path).expect("read");
        let message_line = text
            .lines()
            .find(|l| l.starts_with("message: "))
            .expect("message key");
        assert_eq!(message_line, "message: line one\\r\\nline two\\r");
    }

    #[test]
    fn crash_report_preserves_an_unknown_escape_sequence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-foreign.txt");
        std::fs::write(
            &path,
            "LTC Timecode Generator crash report\nversion: 9.8.7\nbuild: test\nos: plan9 risc-v\n\
             time: 2023-11-14T22:13:20+00:00\nthread: t\nlocation: a.rs:1:2\n\
             message: a\\qb \\ tail\nbacktrace:\nframe 0\n",
        )
        .expect("write");
        let info = load_crash_report(&path).expect("load");
        assert_eq!(info.message, "a\\qb \\ tail");
        assert_eq!(info.backtrace, "frame 0");
    }

    #[test]
    fn crash_report_rejects_a_second_time_line_after_the_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-forged.txt");
        std::fs::write(
            &path,
            "LTC Timecode Generator crash report\nversion: 9.8.7\nbuild: test\nos: plan9 risc-v\n\
             time: 2023-11-14T22:13:20+00:00\nthread: t\nlocation: a.rs:1:2\n\
             message: m\ntime: 2023-11-14T22:13:20+00:00\nbacktrace:\nframe 0\n",
        )
        .expect("write");
        let err = load_crash_report(&path).expect_err("the header is not closed by backtrace:");
        assert!(matches!(&err, CrashReportError::Malformed { line, .. } if *line == 9));
    }

    #[test]
    fn pending_lists_newest_first_and_excludes_dismissed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let oldest = write_sample(dir.path(), "oldest");
        let newest = write_sample(dir.path(), "newest");
        // Same stamp, same pid → the collision suffix decides the order.
        assert_ne!(oldest.file_name(), newest.file_name());
        std::fs::write(dir.path().join("notes.md"), "not a report").expect("write");
        std::fs::write(dir.path().join("crash-x.txt.dismissed"), "gone").expect("write");
        assert_eq!(
            pending_crash_reports(dir.path()),
            vec![newest.clone(), oldest.clone()]
        );

        mark_dismissed(&newest).expect("rename");
        assert_eq!(pending_crash_reports(dir.path()), vec![oldest]);
        assert!(!newest.exists());
    }

    #[test]
    fn pending_tolerates_a_missing_directory() {
        assert!(pending_crash_reports(Path::new("/nonexistent/ltc-crash-reports")).is_empty());
    }

    #[test]
    fn latest_crash_report_text_returns_the_newest_pending_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(latest_crash_report_text(dir.path()), None);
        write_sample(dir.path(), "older");
        let newest = write_sample(dir.path(), "newer");
        let (path, text) = latest_crash_report_text(dir.path()).expect("latest");
        assert_eq!(path, newest);
        assert!(text.starts_with("LTC Timecode Generator crash report\n"));
        assert!(text.contains("\nmessage: newer\n"));
    }

    #[test]
    fn malformed_report_is_a_typed_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-bad.txt");
        std::fs::write(
            &path,
            "LTC Timecode Generator crash report\nversion: 1.2.3\n",
        )
        .expect("write");
        let err = load_crash_report(&path).expect_err("malformed");
        assert!(
            matches!(&err, CrashReportError::Malformed { path: p, line } if p == &path && *line == 3)
        );
    }

    #[test]
    fn unreadable_report_is_a_typed_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-missing.txt");
        let err = load_crash_report(&path).expect_err("missing");
        assert!(matches!(&err, CrashReportError::Read { path: p, .. } if p == &path));
    }

    #[test]
    fn write_into_an_unwritable_directory_is_a_typed_error() {
        let file = tempfile::NamedTempFile::new().expect("tempfile");
        let dir = file.path().join("crash-reports");
        let err = write_crash_report(&dir, &sample()).expect_err("unwritable");
        assert!(
            matches!(&err, CrashReportError::Write { source, .. } if source.kind() == std::io::ErrorKind::NotADirectory)
        );
    }

    #[test]
    fn mark_dismissed_hides_the_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_sample(dir.path(), "x");
        mark_dismissed(&path).expect("rename");
        assert!(pending_crash_reports(dir.path()).is_empty());
        assert!(path.with_extension("txt.dismissed").exists());
    }

    #[test]
    fn mark_dismissing_a_deleted_report_is_a_typed_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crash-gone.txt");
        let err = mark_dismissed(&path).expect_err("missing");
        assert!(matches!(&err, CrashReportError::Rename { path: p, .. } if p == &path));
    }
}

#[cfg(test)]
mod hook_tests {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};

    /// Report directory the temporary probe hook hands to `handle_panic`.
    /// A static, not an environment variable: tests in one process share
    /// the environment, and a var would race between parallel tests.
    /// The panic hook is process-global: under plain `cargo test` the hook
    /// tests share one process, so only one temporary hook may be in place
    /// at a time (nextest isolates per test, `cargo test` does not).
    static HOOK_LOCK: Mutex<()> = Mutex::new(());

    fn probe_dir() -> &'static Mutex<Option<PathBuf>> {
        static PROBE_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
        PROBE_DIR.get_or_init(|| Mutex::new(None))
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Panic with `payload` on a thread named `crash-probe` while a
    /// temporary hook routes exactly that payload to `handle_panic`. The
    /// previous hook is always restored; the real hook is never installed.
    fn panic_into(dir: Option<PathBuf>, payload: &'static str) -> Option<Option<PathBuf>> {
        let _serial = lock(&HOOK_LOCK);
        *lock(probe_dir()) = dir;
        let previous = std::panic::take_hook();
        let written = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&written);
        std::panic::set_hook(Box::new(move |info| {
            if info.payload_as_str() == Some(payload) {
                let dir = lock(probe_dir()).clone();
                let path = handle_panic(info, dir.as_deref());
                *lock(&sink) = Some(path);
            }
        }));
        let panicked = std::thread::Builder::new()
            .name("crash-probe".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(move || panic!("{payload}"));
                assert!(result.is_err(), "the probe must have panicked");
            })
            .expect("spawn probe thread")
            .join();
        std::panic::set_hook(previous);
        *lock(probe_dir()) = None;
        panicked.expect("probe thread must not abort");
        let guard = lock(&written);
        guard.as_ref().map(|path| path.clone())
    }

    #[test]
    fn crash_info_from_panic_carries_build_facts() {
        let details = PanicDetails {
            message: "m".into(),
            location: Some("a.rs:1:2".into()),
            thread: Some("t".into()),
        };
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::new(5, 0);
        let info = crash_info_from_panic(details.clone(), now);
        assert_eq!(info.message, details.message);
        assert_eq!(info.location, details.location);
        assert_eq!(info.thread, details.thread);
        assert_eq!(info.time, now);
        assert_eq!(info.app_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            info.build_profile,
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
        assert_eq!(info.os, std::env::consts::OS);
        assert_eq!(info.arch, std::env::consts::ARCH);
        assert!(!info.backtrace.is_empty());
    }

    #[test]
    fn handle_panic_writes_the_panic_details() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = panic_into(Some(dir.path().to_path_buf()), "probe 7")
            .expect("the hook ran")
            .expect("handle_panic returned a path");
        assert_eq!(path.parent(), Some(dir.path()));
        let info = load_crash_report(&path).expect("the report loads");
        assert_eq!(info.message, "probe 7");
        let location = info.location.expect("location is recorded");
        let (file_line, column) = location.rsplit_once(':').expect("file:line:column");
        let (file, line) = file_line.rsplit_once(':').expect("file:line");
        assert!(line.chars().all(|c| c.is_ascii_digit()));
        assert!(column.chars().all(|c| c.is_ascii_digit()));
        let this_file = Path::new(file!())
            .file_name()
            .expect("this file has a name")
            .to_string_lossy();
        assert!(file.ends_with(this_file.as_ref()), "location {location}");
        assert_eq!(info.thread.as_deref(), Some("crash-probe"));
        assert!(!info.backtrace.is_empty());
    }

    #[test]
    fn handle_panic_without_a_report_dir_returns_none() {
        assert_eq!(panic_into(None, "probe 8"), Some(None));
    }

    #[test]
    fn handle_panic_with_an_unwritable_report_dir_returns_none() {
        // A regular file as the parent: the directory cannot be created.
        let file = tempfile::NamedTempFile::new().expect("tempfile");
        assert_eq!(
            panic_into(Some(file.path().to_path_buf()), "probe 9"),
            Some(None)
        );
    }

    #[test]
    fn run_guarded_reports_a_panicking_body() {
        assert!(run_guarded("probe-normal", || {}));
        assert!(!run_guarded("probe-panic", || panic!("guarded body")));
    }

    #[test]
    fn crash_reports_dir_sits_under_the_config_base_dir() {
        let dir = crash_reports_dir().expect("tests run with a config dir");
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("crash-reports")
        );
        assert_eq!(dir.parent(), crate::config::config_base_dir().as_deref());
    }
}
