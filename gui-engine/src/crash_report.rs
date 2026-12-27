//! Crash reports (`plans/2026-12-27-fault-reporting-bug-report-plan.md`, step 6).
//!
//! A panic anywhere in the process writes a text report under the config
//! directory (`<config>/crash-reports/crash-<stamp>-<pid>.txt`). The next
//! engine start lists the newest ones as `FaultKind::PreviousCrash` alerts.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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

/// One report line: `\n` for newlines and `\\` for backslashes, so a
/// multi-line panic message cannot forge header lines.
fn escape_message(message: &str) -> String {
    let mut escaped = String::with_capacity(message.len());
    for ch in message.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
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
                Some('\\') => message.push('\\'),
                _ => {
                    message.push('\\');
                    message.push(ch);
                }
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
        assert_eq!(err.to_string().chars().count() > 0, true);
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
