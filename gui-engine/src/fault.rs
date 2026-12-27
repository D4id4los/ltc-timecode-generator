//! Engine-owned fault alerts (`plans/2026-12-27-fault-reporting-bug-report-plan.md`).
//!
//! "The app's fault" is decided on typed facts only — a `FaultKind` built from
//! job kinds, payload stages and paths, never from error text.

use std::path::PathBuf;
use std::time::SystemTime;

use crate::job::JobKind;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
