//! Alert bar and bug-report dialog glue (fault-reporting plan, phase 3).
//!
//! Thin ltc-gui layer over `gui_engine::fault`: the pure helpers here
//! (`bar_visible`, `preview_key`, `report_text`) carry no egui code and
//! are unit-tested; the `render_*` functions are untested drawing glue.

use std::sync::{Arc, Mutex};

use egui::Ui;
use gui_engine::command::{AlertCommand, GuiCommand};
use gui_engine::state::AppStateSnapshot;
use gui_engine::{
    build_report, collect_app_facts, collect_job_lines, default_redactions, FaultAlert, Frontend,
    ReportInput, ReportSubject,
};

use crate::app::{AppState, NotificationType};
use crate::text::{text, TextStyle};
use crate::theme::ThemeColors;
use crate::widgets::style::{self, ActionStyle};
use gui_engine::log_buffer::LogBuffer;

/// Exact label of the bar's one-click copy action.
pub const COPY_BUG_REPORT_LABEL: &str = "Copy bug report to clipboard";
const TOAST_COPIED: &str = "Copied to clipboard";

/// The open report dialog. The report always lists every alert, so the
/// dialog does not need to remember which row opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportDialog {
    pub subject: ReportSubject,
    pub note: String,
    /// Rendered report; rebuilt only when `preview_key` changes.
    pub preview: String,
    pub preview_key: Option<(usize, usize, usize)>,
}

impl ReportDialog {
    pub fn new(subject: ReportSubject) -> Self {
        Self {
            subject,
            note: String::new(),
            preview: String::new(),
            preview_key: None,
        }
    }
}

pub fn bar_visible(
    engine_alerts: &[FaultAlert],
    engine_stopped: bool,
    engine_stopped_dismissed: bool,
) -> bool {
    !engine_alerts.is_empty() || (engine_stopped && !engine_stopped_dismissed)
}

/// The one place that assembles `ReportInput` for ltc-gui.
pub fn report_text(
    snapshot: &AppStateSnapshot,
    log_entries: &[String],
    redactions: &[(String, String)],
    engine_stopped: bool,
    latest_crash: Option<&str>,
    dialog: &ReportDialog,
) -> String {
    build_report(&ReportInput {
        subject: dialog.subject,
        frontend: Frontend::Egui,
        facts: &collect_app_facts(snapshot, gui_engine::fault::now_local()),
        alerts: &snapshot.alerts,
        jobs: &collect_job_lines(snapshot),
        engine_stopped,
        latest_crash,
        user_note: &dialog.note,
        log_tail: log_entries,
        redactions,
    })
}

/// Snapshot of what the bar's copy actions need, taken before any egui
/// call — the `log_buffer` mutex is never held across egui.
pub struct ReportSource {
    pub log_entries: Vec<String>,
    pub redactions: Vec<(String, String)>,
    pub engine_stopped: bool,
    pub latest_crash: Option<String>,
}

/// Row-button height (the offload tab's); the width follows the label.
const ROW_BUTTON: egui::Vec2 = egui::Vec2::new(0.0, 30.0);

/// One alert-bar row. `id == None` is the engine-stopped row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowAction {
    None,
    Copy,
    Details,
    Dismiss,
}

/// Rows the bar shows: one per engine alert, then the engine-stopped row.
fn bar_rows(snapshot: &AppStateSnapshot, engine_stopped: bool, dismissed: bool) -> Vec<Row> {
    let mut rows: Vec<Row> = snapshot
        .alerts
        .iter()
        .map(|a| Row {
            id: Some(a.id),
            summary: a.summary.clone(),
            occurrences: a.occurrences,
        })
        .collect();
    if engine_stopped && !dismissed {
        rows.push(Row {
            id: None,
            summary: "The app's engine stopped unexpectedly. Please copy a bug report.".into(),
            occurrences: 1,
        });
    }
    rows
}

#[derive(Clone)]
struct Row {
    id: Option<u64>,
    summary: String,
    occurrences: u64,
}

/// Draw the alert bar (one row per engine alert, plus the engine-stopped
/// row). Draw inside the root `Ui` before the root `ScrollArea`.
pub fn render_alert_bar(ui: &mut Ui, state: &mut AppState) {
    if !bar_visible(
        &state.latest.alerts,
        state.engine_stopped,
        state.engine_stopped_dismissed,
    ) {
        return;
    }
    let rows = bar_rows(
        &state.latest,
        state.engine_stopped,
        state.engine_stopped_dismissed,
    );
    let colors = state.theme.colors();
    egui::Panel::top(crate::ids::alert_bar())
        .frame(bar_frame(&colors))
        .show(ui, |ui| {
            for row in &rows {
                match alert_row(ui, &colors, row) {
                    RowAction::None => {}
                    RowAction::Copy => {
                        copy_report(ui, state, ReportSubject::BugReport, String::new())
                    }
                    RowAction::Details => {
                        state.report_dialog = Some(ReportDialog::new(ReportSubject::BugReport));
                    }
                    RowAction::Dismiss => dismiss_row(state, row.id),
                }
            }
            if rows.len() > 1 {
                ui.horizontal(|ui| {
                    if style::action_button(
                        ui,
                        &colors,
                        ActionStyle::Muted,
                        "Dismiss all",
                        TextStyle::Control.font_spec(),
                        ROW_BUTTON,
                        true,
                    )
                    .clicked()
                    {
                        state.send(GuiCommand::Alert(AlertCommand::DismissAll));
                        state.engine_stopped_dismissed = true;
                    }
                });
            }
        });
}

fn bar_frame(colors: &ThemeColors) -> egui::Frame {
    egui::Frame::new()
        .fill(colors.card_bg)
        .stroke(egui::Stroke::new(1.0, style::DANGER_RED))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(8, 6))
}

fn alert_row(ui: &mut Ui, colors: &ThemeColors, row: &Row) -> RowAction {
    let mut action = RowAction::None;
    ui.horizontal(|ui| {
        ui.label(
            text(ui, "\u{26A0}")
                .style(TextStyle::Control, colors)
                .color(style::DANGER_RED),
        );
        let mut summary = row.summary.clone();
        if row.occurrences > 1 {
            summary.push_str(&format!(" \u{00D7}{}", row.occurrences));
        }
        ui.add(egui::Label::new(text(ui, summary).style(TextStyle::Control, colors)).wrap());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if style::action_button(
                ui,
                colors,
                ActionStyle::Muted,
                "Dismiss",
                TextStyle::Control.font_spec(),
                ROW_BUTTON,
                true,
            )
            .clicked()
            {
                action = RowAction::Dismiss;
            }
            if style::action_button(
                ui,
                colors,
                ActionStyle::Muted,
                "Add details\u{2026}",
                TextStyle::Control.font_spec(),
                ROW_BUTTON,
                true,
            )
            .clicked()
            {
                action = RowAction::Details;
            }
            if style::action_button(
                ui,
                colors,
                ActionStyle::Primary,
                COPY_BUG_REPORT_LABEL,
                TextStyle::Control.font_spec(),
                ROW_BUTTON,
                true,
            )
            .clicked()
            {
                action = RowAction::Copy;
            }
        });
    });
    action
}

fn dismiss_row(state: &mut AppState, id: Option<u64>) {
    match id {
        Some(id) => {
            state.send(GuiCommand::Alert(AlertCommand::Dismiss(id)));
        }
        // No engine is left to own this row.
        None => state.engine_stopped_dismissed = true,
    }
}

/// Build the report and copy it to the clipboard, then toast.
pub fn copy_report(ui: &Ui, state: &mut AppState, subject: ReportSubject, note: String) {
    let src = report_source(state, &state.log_buffer);
    let dialog = ReportDialog {
        subject,
        note,
        preview: String::new(),
        preview_key: None,
    };
    let report = report_text(
        &state.latest,
        &src.log_entries,
        &src.redactions,
        src.engine_stopped,
        src.latest_crash.as_deref(),
        &dialog,
    );
    ui.ctx().copy_text(report);
    state.add_notification(NotificationType::Success, TOAST_COPIED.into());
}

/// Clone the report ingredients out of the `log_buffer` lock — the
/// mutex is released before this returns, so it is never held across egui.
pub fn report_source(state: &AppState, log: &Arc<Mutex<LogBuffer>>) -> ReportSource {
    ReportSource {
        log_entries: log
            .lock()
            .map(|buf| buf.entries.iter().cloned().collect())
            .unwrap_or_default(),
        redactions: default_redactions(),
        engine_stopped: state.engine_stopped,
        latest_crash: latest_crash_text(),
    }
}

/// Newest pending crash file under the config directory, when any.
fn latest_crash_text() -> Option<String> {
    let dir = gui_engine::crash_report::crash_reports_dir()?;
    gui_engine::crash_report::latest_crash_report_text(&dir).map(|(_, text)| text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gui_engine::job::JobKind;
    use gui_engine::state::AppStateSnapshot;
    use gui_engine::{FaultAlert, FaultKind, ReportSubject};
    use std::time::{Duration, SystemTime};

    fn alert(id: u64) -> FaultAlert {
        FaultAlert {
            id,
            kind: FaultKind::JobPanic {
                job: JobKind::Conversion,
            },
            summary: format!("summary {id}"),
            detail: "detail".into(),
            first_seen: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            occurrences: 1,
        }
    }

    fn dialog(subject: ReportSubject, note: &str) -> ReportDialog {
        ReportDialog {
            subject,
            note: note.into(),
            preview: String::new(),
            preview_key: None,
        }
    }

    #[test]
    fn bar_visible_for_engine_alerts() {
        assert!(!bar_visible(&[], false, false));
        assert!(bar_visible(&[alert(1)], false, false));
    }

    #[test]
    fn bar_visible_when_engine_stopped_until_dismissed() {
        assert!(bar_visible(&[], true, false));
        assert!(!bar_visible(&[], true, true));
        // A dismissed banner does not hide engine alerts.
        assert!(bar_visible(&[alert(1)], true, true));
    }

    #[test]
    fn bar_hidden_without_alerts() {
        assert!(!bar_visible(&[], false, false));
    }

    #[test]
    fn report_text_embeds_note_and_log_tail() {
        let mut snapshot = AppStateSnapshot::initial();
        snapshot.alerts = vec![alert(1)];
        let log: Vec<String> = (0..gui_engine::LOG_TAIL_LINES + 10)
            .map(|i| format!("entry {i}"))
            .collect();
        let text = report_text(
            &snapshot,
            &log,
            &[],
            false,
            None,
            &dialog(ReportSubject::BugReport, "pressed Start Offload"),
        );
        assert_eq!(text.matches("== Problem ==").count(), 1);
        assert_eq!(text.matches("== Jobs ==").count(), 1);
        assert_eq!(text.matches("== Log ==").count(), 1);
        assert!(text.contains("pressed Start Offload"));
        assert!(text.contains("summary 1"));
        let log_lines = text.lines().filter(|l| l.starts_with("entry ")).count();
        assert_eq!(log_lines, gui_engine::LOG_TAIL_LINES);
        assert!(!text.contains("entry 9\n"));
    }

    #[test]
    fn report_text_for_diagnostics_omits_the_problem_section() {
        let mut snapshot = AppStateSnapshot::initial();
        snapshot.alerts = vec![alert(1)];
        let text = report_text(
            &snapshot,
            &[],
            &[],
            false,
            None,
            &dialog(ReportSubject::Diagnostics, ""),
        );
        assert!(!text.contains("== Problem =="));
        assert!(!text.contains("summary 1"));
        assert!(text.contains("== Jobs =="));
    }

    #[test]
    fn report_text_applies_redactions_and_the_crash_text() {
        let snapshot = AppStateSnapshot::initial();
        let text = report_text(
            &snapshot,
            &["open /home/dev/a.wav".to_string()],
            &[("/home/dev".into(), "<HOME>".into())],
            true,
            Some("location: /home/dev/x.rs:1:1"),
            &dialog(ReportSubject::BugReport, ""),
        );
        assert!(!text.contains("/home/dev"));
        assert!(text.contains("<HOME>/a.wav"));
        assert!(text.contains("<HOME>/x.rs:1:1"));
    }
}
