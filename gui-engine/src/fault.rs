//! Engine-owned fault alerts (`plans/2026-12-27-fault-reporting-bug-report-plan.md`).
//!
//! "The app's fault" is decided on typed facts only — a `FaultKind` built from
//! job kinds, payload stages and paths, never from error text.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local};

use crate::job::{JobKind, JobPhase};
use crate::state::AppStateSnapshot;

/// Longest `detail` an alert carries; longer details are truncated by the
/// caller that raises the alert (the list stores what it is given).
pub const MAX_DETAIL_CHARS: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultClass {
    /// The app violated one of its own invariants, or crashed outright —
    /// the app should never crash, so a crash counts as its fault too.
    Internal,
    /// Something outside the app failed (media, environment, user input).
    External,
}

impl FaultClass {
    pub fn raises_alert(self) -> bool {
        match self {
            FaultClass::Internal => true,
            FaultClass::External => false,
        }
    }
}

/// Stage of the job-event handshake a mismatched payload was seen at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PayloadStage {
    Finished,
    Succeeded,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FaultKind {
    JobPanic { job: JobKind },
    JobInvariant { job: JobKind },
    PayloadMismatch { job: JobKind, stage: PayloadStage },
    UnhandledItem { job: JobKind },
    UnhandledCommand { module: &'static str },
    PreviousCrash { path: PathBuf },
}

impl FaultKind {
    pub fn job(&self) -> Option<JobKind> {
        match self {
            FaultKind::JobPanic { job }
            | FaultKind::JobInvariant { job }
            | FaultKind::PayloadMismatch { job, .. }
            | FaultKind::UnhandledItem { job } => Some(*job),
            FaultKind::UnhandledCommand { .. } | FaultKind::PreviousCrash { .. } => None,
        }
    }

    /// One-line, user-facing description of the fault.
    pub fn summary(&self) -> String {
        match self {
            FaultKind::JobPanic { job } => format!(
                "A background job ({job:?}) crashed. This is a bug in the app, not something you did."
            ),
            FaultKind::JobInvariant { job } => format!(
                "A background job ({job:?}) hit an internal error. This is a bug in the app, not something you did."
            ),
            FaultKind::PayloadMismatch { job, .. } => format!(
                "A background job ({job:?}) returned an unexpected result. This is a bug in the app, not something you did."
            ),
            FaultKind::UnhandledItem { job } => format!(
                "A background job ({job:?}) sent an update the app does not handle. This is a bug in the app, not something you did."
            ),
            FaultKind::UnhandledCommand { module } => format!(
                "The {module} received a command it does not handle. This is a bug in the app, not something you did."
            ),
            FaultKind::PreviousCrash { .. } => {
                "The app crashed during its last run. The crash report is available to copy.".to_string()
            }
        }
    }

    pub fn class(&self) -> FaultClass {
        match self {
            FaultKind::JobPanic { .. }
            | FaultKind::JobInvariant { .. }
            | FaultKind::PayloadMismatch { .. }
            | FaultKind::UnhandledItem { .. }
            | FaultKind::UnhandledCommand { .. }
            | FaultKind::PreviousCrash { .. } => FaultClass::Internal,
        }
    }
}

impl std::fmt::Display for FaultKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaultKind::JobPanic { job } => write!(f, "job panic ({job:?})"),
            FaultKind::JobInvariant { job } => write!(f, "job invariant violation ({job:?})"),
            FaultKind::PayloadMismatch { job, stage } => {
                write!(f, "unexpected job payload ({job:?}, {stage:?})")
            }
            FaultKind::UnhandledItem { job } => write!(f, "unhandled job item ({job:?})"),
            FaultKind::UnhandledCommand { module } => write!(f, "unhandled command ({module})"),
            FaultKind::PreviousCrash { .. } => write!(f, "previous crash"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultAlert {
    pub id: u64,
    pub kind: FaultKind,
    pub summary: String,
    pub detail: String,
    pub first_seen: SystemTime,
    pub occurrences: u64,
}

/// Session-scoped list of raised faults. `now` is always a parameter — the
/// list reads no clock, so tests stay deterministic.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlertList {
    alerts: Vec<FaultAlert>,
    next_id: u64,
}

impl AlertList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Raise `kind`. Returns the id of the new alert, or of the already
    /// present alert with the same kind, whose `occurrences` is incremented
    /// and whose `summary`/`detail` are replaced (`first_seen` is kept).
    pub fn raise(
        &mut self,
        kind: FaultKind,
        summary: String,
        detail: String,
        now: SystemTime,
    ) -> u64 {
        if let Some(existing) = self.alerts.iter_mut().find(|a| a.kind == kind) {
            existing.occurrences += 1;
            existing.summary = summary;
            existing.detail = detail;
            return existing.id;
        }
        let id = self.next_id + 1;
        self.next_id = id;
        self.alerts.push(FaultAlert {
            id,
            kind,
            summary,
            detail,
            first_seen: now,
            occurrences: 1,
        });
        id
    }

    /// Remove the alert with `id`; returns its kind, `None` for an unknown id.
    pub fn dismiss(&mut self, id: u64) -> Option<FaultKind> {
        let idx = self.alerts.iter().position(|a| a.id == id)?;
        Some(self.alerts.remove(idx).kind)
    }

    /// Remove every alert; returns the removed kinds in raise order.
    pub fn dismiss_all(&mut self) -> Vec<FaultKind> {
        std::mem::take(&mut self.alerts)
            .into_iter()
            .map(|a| a.kind)
            .collect()
    }

    pub fn alerts(&self) -> &[FaultAlert] {
        &self.alerts
    }

    pub fn is_empty(&self) -> bool {
        self.alerts.is_empty()
    }
}

// ── Bug-report / diagnostics builder ───────────────────────────────────

/// Log entries a report carries at most (the tail of the GUI log buffer).
pub const LOG_TAIL_LINES: usize = 200;
/// Lines of a job's rolling log a report carries per job.
pub const JOB_LOG_TAIL_LINES: usize = 20;
/// Printed as the last line of every report — the clipboard is the only
/// transport, so the user needs to know where to paste it.
pub const ISSUE_TRACKER_URL: &str = "https://github.com/D4id4los/ltc-timecode-generator/issues";

const PROBLEM_MARKER: &str = "== Problem ==";
const JOBS_MARKER: &str = "== Jobs ==";
const NOTE_MARKER: &str = "== What I was doing ==";
const LOG_MARKER: &str = "== Log ==";
const END_MARKER: &str = "-- end of report --";
const NO_NOTE: &str = "(no description provided)";
const NO_CRASH: &str = "(no crash report was found)";
const HOME_PLACEHOLDER: &str = "<HOME>";
const USER_PLACEHOLDER: &str = "<USER>";

/// What the report is about. A `BugReport` carries the alert list; a
/// `Diagnostics` report is the same context without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReportSubject {
    BugReport,
    Diagnostics,
}

/// Frontend the report was copied from (rendered in the title).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frontend {
    Egui,
    Slint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildProfile {
    Debug,
    Release,
}

impl BuildProfile {
    pub fn current() -> Self {
        if cfg!(debug_assertions) {
            BuildProfile::Debug
        } else {
            BuildProfile::Release
        }
    }
}

/// One published job kind, as the report lists it.
#[derive(Clone, Debug)]
pub struct JobLine {
    pub kind: JobKind,
    pub phase: JobPhase,
    pub error: Option<String>,
    pub log_tail: Vec<String>,
}

/// Everything the report says about the app itself. No machine
/// identifier, no environment — only what a bug report needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppFacts {
    pub version: String,
    pub build: BuildProfile,
    pub os: String,
    pub arch: String,
    pub kernel: Option<String>,
    pub ffmpeg_version: Option<String>,
    pub generated_at: DateTime<Local>,
}

/// Everything `build_report` reads. `generated_at` is taken once by the
/// caller and passed in through `facts` — the builder reads no clock.
#[derive(Clone, Debug)]
pub struct ReportInput<'a> {
    pub subject: ReportSubject,
    pub frontend: Frontend,
    pub facts: &'a AppFacts,
    pub alerts: &'a [FaultAlert],
    pub jobs: &'a [JobLine],
    pub engine_stopped: bool,
    pub latest_crash: Option<&'a str>,
    pub user_note: &'a str,
    pub log_tail: &'a [String],
    pub redactions: &'a [(String, String)],
}

/// `kernel_version()` reads this file (Linux only).
#[cfg(target_os = "linux")]
const KERNEL_RELEASE_FILE: &str = "/proc/sys/kernel/osrelease";

pub fn kernel_version() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let release = std::fs::read_to_string(KERNEL_RELEASE_FILE).ok()?;
    let release = release.trim();
    (!release.is_empty()).then(|| release.to_string())
}

/// The caller's clock read for `collect_app_facts` — the only place
/// the report path reads the time, so the builders themselves stay
/// clock-free (and ltc-gui needs no chrono dependency).
pub fn now_local() -> DateTime<Local> {
    Local::now()
}

pub fn collect_app_facts(snapshot: &AppStateSnapshot, generated_at: DateTime<Local>) -> AppFacts {
    AppFacts {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build: BuildProfile::current(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        kernel: kernel_version(),
        ffmpeg_version: snapshot
            .ffmpeg_caps
            .as_ref()
            .and_then(|caps| caps.ffmpeg_version.clone()),
        generated_at,
    }
}

/// The published job kinds, sorted by `JobKind`'s `Debug` name so the
/// output does not depend on hash-map iteration order.
pub fn collect_job_lines(snapshot: &AppStateSnapshot) -> Vec<JobLine> {
    let mut lines: Vec<JobLine> = snapshot
        .jobs
        .iter()
        .map(|(kind, status)| JobLine {
            kind: *kind,
            phase: status.phase(),
            error: status.error.clone(),
            log_tail: tail_str_items(status.log(), JOB_LOG_TAIL_LINES),
        })
        .collect();
    lines.sort_by_key(|line| format!("{:?}", line.kind));
    lines
}

/// A character that continues a path component — an occurrence followed
/// by one of these is a longer name, not the redacted path.
fn continues_component(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '~')
}

/// Replace every `from` with `to`, in order. Path-aware: an occurrence
/// only counts when the path component ends with it, so a rule for
/// `/home/dev` leaves `/home/devops/…` alone.
pub fn redact(text: &str, redactions: &[(String, String)]) -> String {
    redactions
        .iter()
        .fold(text.to_string(), |text, (from, to)| {
            if from.is_empty() {
                return text;
            }
            let mut out = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(start) = rest.find(from.as_str()) {
                let (before, after) = rest.split_at(start);
                let candidate = &after[from.len()..];
                out.push_str(before);
                if candidate.chars().next().is_some_and(continues_component) {
                    // Not this occurrence — keep it and search on past it.
                    out.push_str(from);
                } else {
                    out.push_str(to);
                }
                rest = candidate;
            }
            out.push_str(rest);
            out
        })
}

/// One path, plus every spelling another system's tool output can
/// produce for it. A backslash path (Windows) lives on a case-insensitive
/// filesystem and is also written with forward slashes by some tools, so
/// it gains the swapped spelling and the all-lowercase forms; a POSIX
/// path is case-sensitive and has no second spelling, so it stays
/// verbatim. Every rule stays verbatim and path-aware in `redact`.
fn push_path_spellings(rules: &mut Vec<(String, String)>, path: &str, to: &str) {
    let push = |rules: &mut Vec<(String, String)>, candidate: String| {
        if rules.iter().all(|(from, _)| from != &candidate) {
            rules.push((candidate, to.to_string()));
        }
    };
    push(rules, path.to_string());
    if path.contains('\\') {
        let swapped = path.replace('\\', "/");
        push(rules, swapped.clone());
        push(rules, path.to_lowercase());
        push(rules, swapped.to_lowercase());
    }
}

/// Redaction rules for a home directory and a user name: the home
/// directory → `<HOME>` (in every spelling another system's tool output
/// produces — see `push_path_spellings`), and the user's media mounts
/// `/media/<user>` and `/run/media/<user>` (Linux) plus `/Volumes/<user>`
/// (macOS) → `<USER>`. Path-shaped only — a bare user name is never
/// replaced, because short names such as `dev` occur inside ordinary
/// words.
pub fn default_redactions_with(home: Option<&Path>, user: Option<&str>) -> Vec<(String, String)> {
    let mut rules = Vec::new();
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        push_path_spellings(&mut rules, &home.display().to_string(), HOME_PLACEHOLDER);
    }
    if let Some(user) = user.filter(|u| !u.is_empty()) {
        for prefix in ["/media/", "/run/media/", "/Volumes/"] {
            rules.push((
                format!("{prefix}{user}"),
                format!("{prefix}{USER_PLACEHOLDER}"),
            ));
        }
    }
    rules
}

/// `default_redactions_with` for the current user's home directory.
pub fn default_redactions() -> Vec<(String, String)> {
    let home = dirs::home_dir();
    default_redactions_with(
        home.as_deref(),
        home.as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str()),
    )
}

fn tail<T: Clone>(items: &[T], n: usize) -> Vec<T> {
    items
        .len()
        .checked_sub(n)
        .map_or_else(|| items.to_vec(), |start| items[start..].to_vec())
}

fn tail_str_items(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    tail(&lines, n).into_iter().map(str::to_string).collect()
}

fn rfc3339(time: SystemTime) -> String {
    DateTime::<Local>::from(time).to_rfc3339()
}

fn push_indented(out: &mut String, text: &str) {
    for line in text.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
}

/// Render the report. Redaction runs over the finished text, so it covers
/// every section — alerts (including the raw `PreviousCrash` detail), job
/// errors and logs, the user note and the log tail alike.
pub fn build_report(input: &ReportInput<'_>) -> String {
    let facts = input.facts;
    let mut out = String::new();
    let noun = match input.subject {
        ReportSubject::BugReport => "bug report",
        ReportSubject::Diagnostics => "diagnostics report",
    };
    let frontend = match input.frontend {
        Frontend::Egui => "egui",
        Frontend::Slint => "Slint",
    };
    out.push_str(&format!("LTC Timecode Generator {noun}\n"));
    out.push_str(&format!("Frontend: {frontend}\n"));
    let build = match facts.build {
        BuildProfile::Debug => "debug",
        BuildProfile::Release => "release",
    };
    out.push_str(&format!("Version: {} ({build})\n", facts.version));
    let mut os = format!("OS: {} {}", facts.os, facts.arch);
    if let Some(kernel) = &facts.kernel {
        os.push_str(&format!(", kernel {kernel}"));
    }
    out.push_str(&os);
    out.push('\n');
    let ffmpeg = facts
        .ffmpeg_version
        .as_deref()
        .map(str::to_string)
        .unwrap_or_else(|| "(not detected)".to_string());
    out.push_str(&format!("ffmpeg: {ffmpeg}\n"));
    out.push_str(&format!("Generated: {}\n", facts.generated_at.to_rfc3339()));

    if input.subject == ReportSubject::BugReport {
        out.push_str(&format!("\n{PROBLEM_MARKER}\n"));
        for (idx, alert) in input.alerts.iter().enumerate() {
            let n = idx + 1;
            out.push_str(&format!(
                "[{n}] {} (seen {}x, first seen {})\n",
                alert.kind,
                alert.occurrences,
                rfc3339(alert.first_seen)
            ));
            out.push_str(&format!("Problem: {}\n", alert.summary));
            out.push_str("Details:\n");
            push_indented(&mut out, &alert.detail);
        }
        if input.engine_stopped {
            out.push_str(
                "\nThe app's engine thread stopped unexpectedly (engine_stopped = true).\n",
            );
            out.push_str("Latest crash report:\n");
            push_indented(&mut out, input.latest_crash.unwrap_or(NO_CRASH));
        }
    }

    out.push_str(&format!("\n{JOBS_MARKER}\n"));
    for job in input.jobs {
        let mut line = format!("{:?}: {:?}", job.kind, job.phase);
        if let Some(error) = &job.error {
            line.push_str(&format!(" — error: {error}"));
        }
        out.push_str(&line);
        out.push('\n');
        push_indented(&mut out, &job.log_tail.join("\n"));
    }

    out.push_str(&format!("\n{NOTE_MARKER}\n"));
    let note = input.user_note.trim();
    if note.is_empty() {
        out.push_str(NO_NOTE);
        out.push('\n');
    } else {
        out.push_str(note);
        out.push('\n');
    }

    out.push_str(&format!("\n{LOG_MARKER}\n"));
    for entry in tail(input.log_tail, LOG_TAIL_LINES) {
        out.push_str(&entry);
        out.push('\n');
    }

    out.push_str(&format!("\n{END_MARKER}\n"));
    out.push_str(&format!("Report bugs here: {ISSUE_TRACKER_URL}\n"));
    redact(&out, input.redactions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobStatus;
    use chrono::NaiveDate;

    fn now(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    fn only(list: &AlertList) -> &FaultAlert {
        assert_eq!(list.alerts().len(), 1, "expected exactly one alert");
        &list.alerts()[0]
    }

    #[test]
    fn raise_assigns_increasing_ids() {
        let mut list = AlertList::new();
        let a = list.raise(
            FaultKind::UnhandledItem {
                job: JobKind::OffloadScan,
            },
            "s".into(),
            "d".into(),
            now(1),
        );
        let b = list.raise(
            FaultKind::UnhandledItem {
                job: JobKind::OffloadCopy,
            },
            "s".into(),
            "d".into(),
            now(2),
        );
        let c = list.raise(
            FaultKind::UnhandledCommand {
                module: "converter",
            },
            "s".into(),
            "d".into(),
            now(3),
        );
        assert_eq!((a, b, c), (1, 2, 3));
        // Ids never repeat within a session, not even after a dismissal.
        assert_eq!(
            list.dismiss(a),
            Some(FaultKind::UnhandledItem {
                job: JobKind::OffloadScan
            })
        );
        let d = list.raise(
            FaultKind::UnhandledItem {
                job: JobKind::OffloadScan,
            },
            "s".into(),
            "d".into(),
            now(4),
        );
        assert_eq!(d, 4);
    }

    #[test]
    fn raise_same_kind_aggregates() {
        let mut list = AlertList::new();
        let kind = FaultKind::JobPanic {
            job: JobKind::Conversion,
        };
        let first = list.raise(
            kind.clone(),
            "first summary".into(),
            "first detail".into(),
            now(10),
        );
        let second = list.raise(
            kind.clone(),
            "latest summary".into(),
            "latest detail".into(),
            now(20),
        );
        assert_eq!(first, second);
        let alert = only(&list);
        assert_eq!(alert.kind, kind);
        assert_eq!(alert.occurrences, 2);
        assert_eq!(alert.detail, "latest detail");
        assert_eq!(alert.summary, "latest summary");
        assert_eq!(alert.first_seen, now(10));
    }

    #[test]
    fn raise_different_kinds_coexist() {
        let mut list = AlertList::new();
        list.raise(
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
            now(1),
        );
        list.raise(
            FaultKind::JobInvariant {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
            now(2),
        );
        list.raise(
            FaultKind::UnhandledCommand {
                module: "converter",
            },
            "s".into(),
            "d".into(),
            now(3),
        );
        assert_eq!(list.alerts().len(), 3);
        assert!(!list.is_empty());
    }

    #[test]
    fn job_kind_distinguishes_aggregation_keys() {
        let mut list = AlertList::new();
        list.raise(
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
            now(1),
        );
        list.raise(
            FaultKind::JobPanic {
                job: JobKind::OffloadCopy,
            },
            "s".into(),
            "d".into(),
            now(2),
        );
        assert_eq!(list.alerts().len(), 2);
        assert_eq!(list.alerts()[0].kind.job(), Some(JobKind::Conversion));
        assert_eq!(list.alerts()[1].kind.job(), Some(JobKind::OffloadCopy));
        assert_eq!(list.alerts()[0].occurrences, 1);
        assert_eq!(list.alerts()[1].occurrences, 1);
    }

    #[test]
    fn dismiss_removes_only_that_alert() {
        let mut list = AlertList::new();
        let keep = list.raise(
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
            now(1),
        );
        let drop = list.raise(
            FaultKind::JobPanic {
                job: JobKind::OffloadCopy,
            },
            "s".into(),
            "d".into(),
            now(2),
        );
        assert_eq!(
            list.dismiss(drop),
            Some(FaultKind::JobPanic {
                job: JobKind::OffloadCopy
            })
        );
        assert_eq!(list.alerts().len(), 1);
        assert_eq!(list.alerts()[0].id, keep);
        // A dismissed alert aggregates afresh: a new id and one occurrence.
        let again = list.raise(
            FaultKind::JobPanic {
                job: JobKind::OffloadCopy,
            },
            "s".into(),
            "d".into(),
            now(3),
        );
        assert_ne!(again, drop);
        assert_eq!(list.alerts()[1].occurrences, 1);
    }

    #[test]
    fn dismiss_unknown_id_is_noop() {
        let mut list = AlertList::new();
        list.raise(
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            "s".into(),
            "d".into(),
            now(1),
        );
        assert_eq!(list.dismiss(99), None);
        assert_eq!(list.alerts().len(), 1);
        assert_eq!(AlertList::new().dismiss(1), None);
    }

    #[test]
    fn dismiss_all_returns_kinds_in_order() {
        let mut list = AlertList::new();
        let kinds = [
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            FaultKind::PayloadMismatch {
                job: JobKind::OffloadScan,
                stage: PayloadStage::Finished,
            },
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode,
            },
        ];
        for (i, kind) in kinds.iter().enumerate() {
            list.raise(kind.clone(), "s".into(), "d".into(), now(i as u64));
        }
        assert_eq!(list.dismiss_all(), kinds.to_vec());
        assert!(list.is_empty());
        assert!(list.dismiss_all().is_empty());
    }

    #[test]
    fn fault_class_raises_alert_only_for_internal() {
        assert!(FaultClass::Internal.raises_alert());
        assert!(!FaultClass::External.raises_alert());
    }

    /// Every kind the list can carry — one entry per `FaultKind` variant,
    /// so a new variant without a row here fails to compile.
    fn every_fault_kind() -> Vec<FaultKind> {
        vec![
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            FaultKind::JobInvariant {
                job: JobKind::Conversion,
            },
            FaultKind::PayloadMismatch {
                job: JobKind::OffloadScan,
                stage: PayloadStage::Finished,
            },
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode,
            },
            FaultKind::UnhandledCommand {
                module: "converter",
            },
            FaultKind::PreviousCrash {
                path: PathBuf::from("/tmp/crash-1.txt"),
            },
        ]
    }

    #[test]
    fn every_fault_kind_is_internal_and_raises_an_alert() {
        for kind in every_fault_kind() {
            assert_eq!(kind.class(), FaultClass::Internal, "{kind:?}");
            assert!(kind.class().raises_alert(), "{kind:?}");
        }
    }

    #[test]
    fn fault_kind_job_accessor_and_class() {
        let crash = FaultKind::PreviousCrash {
            path: PathBuf::from("/tmp/crash-1.txt"),
        };
        assert_eq!(crash.job(), None);
        assert_eq!(
            FaultKind::UnhandledCommand {
                module: "converter"
            }
            .job(),
            None
        );
        assert_eq!(
            FaultKind::PayloadMismatch {
                job: JobKind::OffloadScan,
                stage: PayloadStage::Succeeded
            }
            .job(),
            Some(JobKind::OffloadScan)
        );
        for kind in [
            FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            FaultKind::JobInvariant {
                job: JobKind::Conversion,
            },
            FaultKind::PayloadMismatch {
                job: JobKind::OffloadScan,
                stage: PayloadStage::Finished,
            },
            FaultKind::UnhandledItem {
                job: JobKind::LtcDecode,
            },
            FaultKind::UnhandledCommand {
                module: "converter",
            },
        ] {
            assert_eq!(kind.class(), FaultClass::Internal);
        }
    }

    // ── Report builder ──────────────────────────────────────────────────

    const HEADER: &str = "== Problem ==";

    fn generated_at() -> DateTime<Local> {
        use chrono::TimeZone;
        Local
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2026, 12, 27)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .unwrap()
    }

    fn facts() -> &'static AppFacts {
        static FACTS: std::sync::OnceLock<AppFacts> = std::sync::OnceLock::new();
        FACTS.get_or_init(|| AppFacts {
            version: "9.8.7".into(),
            build: BuildProfile::Release,
            os: "linux".into(),
            arch: "x86_64".into(),
            kernel: Some("6.1.0-test".into()),
            ffmpeg_version: Some("ffmpeg version 7.1-test".into()),
            generated_at: generated_at(),
        })
    }

    fn alert(id: u64, kind: FaultKind) -> FaultAlert {
        FaultAlert {
            id,
            kind,
            summary: format!("summary {id}"),
            detail: format!("detail {id}"),
            first_seen: now(1_700_000_000),
            occurrences: 2,
        }
    }

    fn three_alerts() -> Vec<FaultAlert> {
        vec![
            alert(
                1,
                FaultKind::JobPanic {
                    job: JobKind::Conversion,
                },
            ),
            alert(
                2,
                FaultKind::JobInvariant {
                    job: JobKind::OffloadCopy,
                },
            ),
            alert(
                3,
                FaultKind::PreviousCrash {
                    path: PathBuf::from("/tmp/crash-1.txt"),
                },
            ),
        ]
    }

    fn n_lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("line {i}")).collect()
    }

    fn job(kind: JobKind, phase: JobPhase, log: &str) -> JobLine {
        JobLine {
            kind,
            phase,
            error: None,
            log_tail: tail_str_items(log, JOB_LOG_TAIL_LINES),
        }
    }

    fn input<'a>(subject: ReportSubject, alerts: &'a [FaultAlert]) -> ReportInput<'a> {
        ReportInput {
            subject,
            frontend: Frontend::Egui,
            facts: facts(),
            alerts,
            jobs: &[],
            engine_stopped: false,
            latest_crash: None,
            user_note: "",
            log_tail: &[],
            redactions: &[],
        }
    }

    fn section<'t>(report: &'t str, from: &str, to: &str) -> Vec<&'t str> {
        let start = report
            .lines()
            .position(|l| l == from)
            .expect("section start marker");
        let end = report
            .lines()
            .skip(start + 1)
            .position(|l| l == to)
            .expect("section end marker")
            + start
            + 1;
        report
            .lines()
            .skip(start + 1)
            .take(end - start - 1)
            // Sections are separated by one blank line.
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn problem_blocks(report: &str) -> Vec<&str> {
        report
            .lines()
            .filter(|l| l.starts_with('[') && l[1..].starts_with(|c: char| c.is_ascii_digit()))
            .collect()
    }

    #[test]
    fn report_header_carries_version_and_build() {
        let facts = facts();
        let report = build_report(&ReportInput {
            facts,
            ..input(ReportSubject::BugReport, &[])
        });
        let lines: Vec<&str> = report.lines().collect();
        assert!(lines[0].ends_with("bug report"), "{lines:?}");
        assert!(
            lines[1..]
                .iter()
                .any(|l| l.starts_with("Version:") && l.contains("9.8.7")),
            "{lines:?}"
        );
        assert!(
            lines[1..].iter().any(|l| l.contains("release")),
            "{lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| *lines.last().unwrap() == **l)
                .count(),
            1
        );
        assert_eq!(
            lines.last().unwrap().rsplit(' ').next(),
            Some(ISSUE_TRACKER_URL)
        );
    }

    #[test]
    fn bug_report_lists_every_alert_once() {
        let alerts = three_alerts();
        let report = build_report(&ReportInput {
            alerts: &alerts,
            ..input(ReportSubject::BugReport, &alerts)
        });
        assert_eq!(problem_blocks(&report).len(), 3);
        for text in ["summary 1", "summary 2", "summary 3", "detail 3"] {
            assert_eq!(report.matches(text).count(), 1, "{text}");
        }
    }

    #[test]
    fn diagnostics_report_has_no_problem_section() {
        let alerts = three_alerts();
        let report = build_report(&ReportInput {
            alerts: &alerts,
            ..input(ReportSubject::Diagnostics, &alerts)
        });
        assert!(!report.contains(HEADER));
        assert!(problem_blocks(&report).is_empty());
        assert!(report
            .lines()
            .next()
            .unwrap()
            .contains("diagnostics report"));

        assert!(report.contains("== Jobs =="));
        assert!(report.contains("== Log =="));
    }

    #[test]
    fn jobs_are_listed_in_debug_name_order() {
        let mut snapshot = crate::state::AppStateSnapshot::initial();
        for (kind, phase) in [
            (JobKind::OffloadCopy, JobPhase::Succeeded),
            (JobKind::Conversion, JobPhase::Idle),
            (JobKind::FfmpegCapProbe, JobPhase::Cancelled),
        ] {
            snapshot.jobs.insert(kind, JobStatus::running(""));
            snapshot.jobs.get_mut(&kind).unwrap().progress.phase = phase;
        }
        let jobs = collect_job_lines(&snapshot);
        let report = build_report(&ReportInput {
            jobs: &jobs,
            ..input(ReportSubject::Diagnostics, &[])
        });
        let lines = section(&report, "== Jobs ==", "== What I was doing ==");
        assert_eq!(lines.len(), 3);
        let mut expected: Vec<String> = [
            JobKind::OffloadCopy,
            JobKind::Conversion,
            JobKind::FfmpegCapProbe,
        ]
        .iter()
        .map(|k| format!("{k:?}"))
        .collect();
        expected.sort();
        let got: Vec<String> = lines
            .iter()
            .map(|l| l.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn failed_job_adds_its_error_and_log_tail() {
        let text: String = n_lines(JOB_LOG_TAIL_LINES * 2).join("\n");
        let mut failed = job(JobKind::Conversion, JobPhase::Failed, &text);
        failed.error = Some("encoder refused".into());
        let jobs = vec![
            failed,
            job(JobKind::OffloadScan, JobPhase::Succeeded, "kept log"),
        ];
        let report = build_report(&ReportInput {
            jobs: &jobs,
            ..input(ReportSubject::Diagnostics, &[])
        });
        let lines = section(&report, "== Jobs ==", "== What I was doing ==");
        let indented: Vec<String> = lines
            .iter()
            .filter(|l| l.starts_with("    "))
            .map(|l| l.trim().to_string())
            .collect();
        assert!(lines
            .iter()
            .any(|l| l.contains("encoder refused") && l.starts_with("Conversion")));
        assert!(indented.contains(&format!("line {}", JOB_LOG_TAIL_LINES * 2 - 1)));
        assert!(!indented.contains(&"line 0".to_string()));
        assert_eq!(indented.len(), JOB_LOG_TAIL_LINES + 1);
    }

    #[test]
    fn report_keeps_only_the_last_n_log_lines() {
        let log = n_lines(LOG_TAIL_LINES + 50);
        let report = build_report(&ReportInput {
            log_tail: &log,
            ..input(ReportSubject::Diagnostics, &[])
        });
        let lines = section(&report, "== Log ==", "-- end of report --");
        assert_eq!(lines.len(), LOG_TAIL_LINES);
        assert_eq!(lines[0], "line 50");
        assert_eq!(
            *lines.last().unwrap(),
            format!("line {}", LOG_TAIL_LINES + 49)
        );
    }

    #[test]
    fn user_note_is_embedded_between_its_markers() {
        let report = build_report(&ReportInput {
            user_note: "I pressed Start Offload\nwith two cards",
            ..input(ReportSubject::Diagnostics, &[])
        });
        let lines = section(&report, "== What I was doing ==", "== Log ==");
        assert_eq!(lines, vec!["I pressed Start Offload", "with two cards"]);
    }

    #[test]
    fn empty_user_note_uses_the_placeholder() {
        let report = build_report(&input(ReportSubject::Diagnostics, &[]));
        let lines = section(&report, "== What I was doing ==", "== Log ==");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with('(') && lines[0].ends_with(')'));
    }

    #[test]
    fn engine_stopped_report_includes_the_crash_text() {
        let running = build_report(&ReportInput {
            latest_crash: Some("crash file body"),
            ..input(ReportSubject::BugReport, &[])
        });
        assert!(!running.contains("crash file body"));
        let stopped = build_report(&ReportInput {
            engine_stopped: true,
            latest_crash: Some("crash file body"),
            ..input(ReportSubject::BugReport, &[])
        });
        let lines = section(&stopped, HEADER, "== Jobs ==");
        assert_eq!(lines.last().unwrap().trim(), "crash file body");
        let without_file = build_report(&ReportInput {
            engine_stopped: true,
            ..input(ReportSubject::BugReport, &[])
        });
        let lines = section(&without_file, HEADER, "== Jobs ==");
        assert!(lines.last().unwrap().trim().starts_with('('));
    }

    #[test]
    fn redact_replaces_every_occurrence() {
        let text = redact(
            "a /home/dev/x and /home/dev/y, /media/dev/a /media/dev/b",
            &[
                ("/home/dev".to_string(), "<HOME>".to_string()),
                ("/media/dev".to_string(), "/media/<USER>".to_string()),
            ],
        );
        assert_eq!(
            text,
            "a <HOME>/x and <HOME>/y, /media/<USER>/a /media/<USER>/b"
        );
    }

    #[test]
    fn redact_leaves_unrelated_text_alone() {
        let text = "dev devops /etc/dev dev.wav /etc/developer";
        assert_eq!(
            redact(text, &[("dev".into(), "X".into())]),
            "X devops /etc/X dev.wav /etc/developer"
        );
        assert_eq!(redact(text, &[]), text);
        assert_eq!(redact(text, &[("".into(), "X".into())]), text);
    }

    #[test]
    fn redactions_cover_home_and_media_mounts_not_bare_user_names() {
        let rules = default_redactions_with(Some(Path::new("/home/dev")), Some("dev"));
        let text = redact(
            "dev devops /home/dev/a /media/dev/b /run/media/dev/c /home/devops/d",
            &rules,
        );
        assert_eq!(
            text,
            "dev devops <HOME>/a /media/<USER>/b /run/media/<USER>/c /home/devops/d"
        );
        let bare = default_redactions_with(None, Some("dev"));
        assert_eq!(
            redact("/home/dev/a /media/dev/b", &bare),
            "/home/dev/a /media/<USER>/b"
        );
        assert!(default_redactions_with(None, None).is_empty());
        assert!(default_redactions_with(Some(Path::new("")), Some("")).is_empty());
    }

    /// A Windows-style home must be redacted in every spelling other
    /// systems' tool output produces: the forward-slash form and the
    /// all-lowercase forms (the filesystem is case-insensitive). Owner
    /// decision 2026-12-27: redact reliably across systems.
    #[test]
    fn windows_home_spellings_are_redacted() {
        let rules = default_redactions_with(Some(Path::new("C:\\Users\\dev")), Some("dev"));
        let text = redact(
            "C:\\Users\\dev\\a.wav C:/Users/dev/b.wav c:\\users\\dev\\c.wav c:/users/dev/d.wav",
            &rules,
        );
        assert_eq!(text.matches(HOME_PLACEHOLDER).count(), 4);
        assert!(!text.to_lowercase().contains("users"));
    }

    /// macOS mounts user-named volumes under `/Volumes`; the owner
    /// decision covers them like the Linux media mounts.
    #[test]
    fn volumes_mount_is_redacted_like_the_media_mounts() {
        let rules = default_redactions_with(None, Some("dev"));
        let text = redact("/Volumes/dev/card/a.wav", &rules);
        assert_eq!(text, "/Volumes/<USER>/card/a.wav");
    }

    #[test]
    fn default_redactions_use_the_home_directory() {
        let home = dirs::home_dir();
        let rules = default_redactions();
        assert_eq!(rules.is_empty(), home.is_none());
        if let Some(home) = home {
            let needle = home.display().to_string();
            assert_eq!(
                redact(&format!("{needle}/clip.wav"), &rules),
                "<HOME>/clip.wav"
            );
        }
    }

    #[test]
    fn finished_report_is_redacted_in_every_section() {
        let alerts = vec![FaultAlert {
            id: 1,
            kind: FaultKind::PreviousCrash {
                path: PathBuf::from("/cfg/crash-1.txt"),
            },
            summary: "crashed".into(),
            detail: "location: /home/dev/src/gui-engine/src/engine.rs:1:2".into(),
            first_seen: now(1),
            occurrences: 1,
        }];
        let failed = JobLine {
            kind: JobKind::Conversion,
            phase: JobPhase::Failed,
            error: Some("cannot open /home/dev/in.wav".into()),
            log_tail: vec!["/home/dev/err.log".into()],
        };
        let report = build_report(&ReportInput {
            alerts: &alerts,
            jobs: &[failed],
            engine_stopped: true,
            latest_crash: Some("backtrace:\n   1: at /home/dev/target/debug/ltc-gui"),
            user_note: "dropped /home/dev/card",
            log_tail: &["scanning /home/dev/mnt".to_string()],
            redactions: &[("/home/dev".to_string(), "<HOME>".to_string())],
            ..input(ReportSubject::BugReport, &alerts)
        });
        assert!(!report.contains("/home/dev"));
        assert_eq!(report.matches("<HOME>").count(), 6);
        assert_eq!(problem_blocks(&report).len(), 1);
    }

    #[test]
    fn collect_app_facts_reads_the_snapshot() {
        let mut snapshot = crate::state::AppStateSnapshot::initial();
        assert_eq!(
            collect_app_facts(&snapshot, generated_at()).ffmpeg_version,
            None
        );
        snapshot.ffmpeg_caps = Some(crate::converter::FfmpegCapabilities {
            has_ffmpeg: true,
            available_encoders: Default::default(),
            available_formats: Default::default(),
            error_message: None,
            hw: Default::default(),
            ffmpeg_version: Some("ffmpeg version 7.1".into()),
        });
        let facts = collect_app_facts(&snapshot, generated_at());
        assert_eq!(facts.ffmpeg_version.as_deref(), Some("ffmpeg version 7.1"));
        assert_eq!(facts.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(facts.build, BuildProfile::current());
        assert_eq!(facts.generated_at, generated_at());
        assert_eq!(facts.os, std::env::consts::OS);
        assert_eq!(facts.arch, std::env::consts::ARCH);
    }

    #[test]
    fn collect_job_lines_sorts_and_tails() {
        let mut snapshot = crate::state::AppStateSnapshot::initial();
        let long = n_lines(JOB_LOG_TAIL_LINES + 5).join("\n");
        let mut failed = JobStatus::idle();
        failed.progress.phase = JobPhase::Failed;
        failed.error = Some("boom".into());
        failed.progress.log = long;
        snapshot.jobs.insert(JobKind::Conversion, failed);
        snapshot
            .jobs
            .insert(JobKind::OffloadCopy, JobStatus::idle());
        let lines = collect_job_lines(&snapshot);
        let mut names: Vec<String> = lines.iter().map(|l| format!("{:?}", l.kind)).collect();
        names.sort();
        assert_eq!(lines[0].kind, JobKind::Conversion);
        assert_eq!(names.len(), 2);
        let conv = &lines[0];
        assert_eq!(conv.phase, JobPhase::Failed);
        assert_eq!(conv.error.as_deref(), Some("boom"));
        assert_eq!(conv.log_tail.len(), JOB_LOG_TAIL_LINES);
        assert_eq!(lines[1].log_tail.len(), 0);
    }

    #[test]
    fn kernel_version_reads_the_osrelease_file_on_linux() {
        let kernel = kernel_version();
        if cfg!(target_os = "linux") {
            let kernel = kernel.expect("linux has /proc/sys/kernel/osrelease");
            assert!(!kernel.is_empty());
            assert_eq!(kernel.as_str(), kernel.as_str().trim());
        } else {
            assert!(kernel.is_none());
        }
    }
}
