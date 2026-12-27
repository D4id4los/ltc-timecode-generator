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
    pub preview_key: Option<u64>,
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

/// Identity of everything the preview renders; the report is rebuilt
/// only when this key changes (not every frame). Every input is hashed
/// by *content*, not measured by length or count: a same-length note
/// edit, a fault repeating into an existing alert (occurrences grow,
/// summary/detail are replaced, no alert is added), a job line that
/// advances, a changed crash text and a same-length log rotation must
/// all refresh the preview.
pub fn preview_key(dialog: &ReportDialog, snapshot: &AppStateSnapshot, src: &ReportSource) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dialog.subject.hash(&mut hasher);
    dialog.note.hash(&mut hasher);
    log_key(&src.log_entries).hash(&mut hasher);
    src.engine_stopped.hash(&mut hasher);
    src.latest_crash.hash(&mut hasher);
    for alert in &snapshot.alerts {
        alert.id.hash(&mut hasher);
        alert.occurrences.hash(&mut hasher);
        alert.summary.hash(&mut hasher);
        alert.detail.hash(&mut hasher);
    }
    // == Jobs == renders kind, phase, error and the log tail per job;
    // hash them in the report's Debug-name order (hash-map iteration
    // order varies). The whole job log is hashed — a superset of the
    // rendered tail, so no content change can be missed.
    let mut kinds: Vec<_> = snapshot.jobs.keys().collect();
    kinds.sort_by_key(|kind| format!("{kind:?}"));
    for kind in kinds {
        let status = &snapshot.jobs[kind];
        kind.hash(&mut hasher);
        format!("{:?}", status.phase()).hash(&mut hasher);
        status.error.hash(&mut hasher);
        status.log().hash(&mut hasher);
    }
    hasher.finish()
}

/// The log's share of the preview key — hashed by *content*, not length
/// or count: the buffer is capped at 1000 entries (a count stops moving
/// once full) and rotation can replace entries with same-length ones.
fn log_key(entries: &[String]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for entry in entries {
        entry.hash(&mut hasher);
    }
    hasher.finish()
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

/// Dialog transitions (pure, so they are testable without egui).
pub fn open_diagnostics(dialog: &mut Option<ReportDialog>) {
    *dialog = Some(ReportDialog::new(ReportSubject::Diagnostics));
}

pub fn open_bug_report_details(dialog: &mut Option<ReportDialog>) {
    *dialog = Some(ReportDialog::new(ReportSubject::BugReport));
}

pub fn close_dialog(dialog: &mut Option<ReportDialog>) {
    *dialog = None;
}

/// Rebuild `dialog.preview` only when its inputs changed.
fn refresh_preview(dialog: &mut ReportDialog, snapshot: &AppStateSnapshot, src: &ReportSource) {
    let key = preview_key(dialog, snapshot, src);
    if dialog.preview_key != Some(key) {
        dialog.preview = report_text(
            snapshot,
            &src.log_entries,
            &src.redactions,
            src.engine_stopped,
            src.latest_crash.as_deref(),
            dialog,
        );
        dialog.preview_key = Some(key);
    }
}

const DIALOG_HINT: &str =
    "The text below is exactly what will be copied. File and session names are visible in it; home folders are redacted.";
const NOTE_PROMPT: &str = "What were you doing when this happened?";

fn dialog_title(subject: ReportSubject) -> &'static str {
    match subject {
        ReportSubject::BugReport => "Bug report",
        ReportSubject::Diagnostics => "Copy diagnostics\u{2026}",
    }
}

/// The report dialog. No `.open(..)`, so there is no close button — it
/// closes through [Copy to clipboard] and [Close] only. The report
/// ingredients are cloned out of the `log_buffer` lock before the first
/// egui call; the mutex is never held across egui.
pub fn render_report_dialog(ui: &mut Ui, state: &mut AppState) {
    if state.report_dialog.is_none() {
        return;
    }
    let src = report_source(state, &state.log_buffer);
    let snapshot = Arc::clone(&state.latest);
    let colors = state.theme.colors();
    let mut copy = false;
    let mut close = false;
    let Some(dialog) = state.report_dialog.as_mut() else {
        return;
    };
    refresh_preview(dialog, &snapshot, &src);
    let subject = dialog.subject;
    egui::Window::new(dialog_title(subject))
        .id(egui::Id::new(crate::ids::report_window()))
        .default_size([560.0, 440.0])
        .resizable(true)
        .collapsible(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ui.ctx(), |ui| {
            ui.label(text(ui, DIALOG_HINT).style(TextStyle::Description, &colors));
            // At least the default 560x440 window (minus title bar and
            // margins), so the note field and buttons stay on screen and
            // the preview gets its share; grows with a user-enlarged
            // window up to the cap.
            ui.set_min_size(egui::vec2(520.0, 410.0));
            let preview_h = (ui.max_rect().height().max(410.0) - 150.0).clamp(120.0, 480.0);
            egui::ScrollArea::vertical()
                .id_salt(crate::ids::report_preview_scroll())
                .max_height(preview_h)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&dialog.preview).monospace())
                            .selectable(true),
                    );
                });
            ui.label(text(ui, NOTE_PROMPT).style(TextStyle::Label, &colors));
            ui.add(egui::TextEdit::multiline(&mut dialog.note).desired_rows(3));
            ui.horizontal(|ui| {
                if style::action_button(
                    ui,
                    &colors,
                    ActionStyle::Primary,
                    "Copy to clipboard",
                    TextStyle::Control.font_spec(),
                    ROW_BUTTON,
                    true,
                )
                .clicked()
                {
                    copy = true;
                }
                if style::action_button(
                    ui,
                    &colors,
                    ActionStyle::Muted,
                    "Close",
                    TextStyle::Control.font_spec(),
                    ROW_BUTTON,
                    true,
                )
                .clicked()
                {
                    close = true;
                }
            });
        });
    if copy {
        // The preview was just refreshed, so it is exactly what is copied.
        if let Some(report) = state.report_dialog.take().map(|d| d.preview) {
            ui.ctx().copy_text(report);
        }
        state.add_notification(NotificationType::Success, TOAST_COPIED.into());
    }
    if close {
        close_dialog(&mut state.report_dialog);
    }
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
                        open_bug_report_details(&mut state.report_dialog);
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

/// Laid-out width of an action button (label + padding).
fn button_width(ui: &Ui, label: &str) -> f32 {
    let galley = egui::WidgetText::from(
        TextStyle::Control
            .font_spec()
            .bold()
            .with(label)
            .color(egui::Color32::PLACEHOLDER),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    galley.size().x + 2.0 * ui.style().spacing.button_padding.x
}

/// The row's three action buttons; returns the one that was clicked.
fn row_buttons(ui: &mut Ui, colors: &ThemeColors) -> RowAction {
    let mut action = RowAction::None;
    // Right-to-left, so the order across the row is Copy · Details · Dismiss.
    let row = egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true);
    ui.with_layout(row, |ui| {
        ui.add_space(4.0);
        let specs = [
            (ActionStyle::Muted, "Dismiss", RowAction::Dismiss),
            (
                ActionStyle::Muted,
                "Add details\u{2026}",
                RowAction::Details,
            ),
            (ActionStyle::Primary, COPY_BUG_REPORT_LABEL, RowAction::Copy),
        ];
        for (style, label, hit) in specs {
            if style::action_button(
                ui,
                colors,
                style,
                label,
                TextStyle::Control.font_spec(),
                ROW_BUTTON,
                true,
            )
            .clicked()
            {
                action = hit;
            }
        }
    });
    action
}

fn summary_label(ui: &mut Ui, colors: &ThemeColors, row: &Row, width: f32) {
    let mut summary = row.summary.clone();
    if row.occurrences > 1 {
        summary.push_str(&format!(" \u{00D7}{}", row.occurrences));
    }
    ui.allocate_ui_with_layout(
        egui::vec2(width, 0.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.add(egui::Label::new(text(ui, summary).style(TextStyle::Control, colors)).wrap());
        },
    );
}

fn alert_row(ui: &mut Ui, colors: &ThemeColors, row: &Row) -> RowAction {
    let labels = ["Dismiss", "Add details\u{2026}", COPY_BUG_REPORT_LABEL];
    let spacing = ui.spacing().item_spacing.x;
    let buttons_w: f32 = labels.iter().map(|l| button_width(ui, l)).sum::<f32>() + 2.0 * spacing;
    let icon_w = button_width(ui, "\u{26A0}");
    let available = ui.available_width();
    let summary_w = available - icon_w - buttons_w - 2.0 * spacing;
    if summary_w >= 120.0 {
        // One line: icon, wrapping summary, then the buttons.
        let mut action = RowAction::None;
        ui.horizontal(|ui| {
            ui.label(
                text(ui, "\u{26A0}")
                    .style(TextStyle::Control, colors)
                    .color(style::DANGER_RED),
            );
            summary_label(ui, colors, row, summary_w);
            action = row_buttons(ui, colors);
        });
        action
    } else {
        // Too narrow for one line: the summary, then the buttons below it.
        ui.horizontal(|ui| {
            ui.label(
                text(ui, "\u{26A0}")
                    .style(TextStyle::Control, colors)
                    .color(style::DANGER_RED),
            );
            summary_label(ui, colors, row, ui.available_width());
        });
        row_buttons(ui, colors)
    }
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
    use gui_engine::job::{JobKind, JobStatus};
    use gui_engine::state::AppStateSnapshot;
    use gui_engine::{FaultAlert, FaultKind, JobPhase, ReportSubject};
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

    fn with_alerts(alerts: Vec<FaultAlert>) -> AppStateSnapshot {
        let mut snapshot = AppStateSnapshot::initial();
        snapshot.alerts = alerts;
        snapshot
    }

    fn with_conversion_job(log: &str, phase: JobPhase) -> AppStateSnapshot {
        let mut snapshot = AppStateSnapshot::initial();
        let mut status = JobStatus::running("");
        status.progress.log = log.into();
        status.progress.phase = phase;
        snapshot.jobs.insert(JobKind::Conversion, status);
        snapshot
    }

    #[test]
    fn preview_key_tracks_every_input_the_preview_renders() {
        let snapshot = AppStateSnapshot::initial();
        let src = source(&["a"]);
        let base = preview_key(&dialog(ReportSubject::BugReport, ""), &snapshot, &src);
        // Same inputs hash to the same key.
        assert_eq!(
            preview_key(&dialog(ReportSubject::BugReport, ""), &snapshot, &src),
            base
        );
        // Note content, not only length: same-length edits move the key.
        assert_ne!(
            preview_key(&dialog(ReportSubject::BugReport, "aaaa"), &snapshot, &src),
            base
        );
        assert_ne!(
            preview_key(&dialog(ReportSubject::BugReport, "aaaa"), &snapshot, &src),
            preview_key(&dialog(ReportSubject::BugReport, "bbbb"), &snapshot, &src)
        );
        // Log content: a longer buffer moves the key (the saturated-buffer
        // test below covers the same-length rotation case).
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &snapshot,
                &source(&["a", "b"])
            ),
            base
        );
        // Alert content: a first alert, then its aggregation (occurrences,
        // then detail) — no alert is added.
        let mut repeated = alert(1);
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_alerts(vec![alert(1)]),
                &src
            ),
            base
        );
        repeated.occurrences = 2;
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_alerts(vec![repeated.clone()]),
                &src
            ),
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_alerts(vec![alert(1)]),
                &src
            )
        );
        repeated.detail = "changed".into();
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_alerts(vec![repeated]),
                &src
            ),
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_alerts(vec![alert(1)]),
                &src
            )
        );
        // The engine state and the subject move the key.
        let mut stopped = source(&["a"]);
        stopped.engine_stopped = true;
        assert_ne!(
            preview_key(&dialog(ReportSubject::BugReport, ""), &snapshot, &stopped),
            base
        );
        assert_ne!(
            preview_key(&dialog(ReportSubject::Diagnostics, ""), &snapshot, &src),
            base
        );
        // The crash text and the job lines move the key.
        let mut crashed = source(&["a"]);
        crashed.engine_stopped = true;
        crashed.latest_crash = Some("crash marker".into());
        assert_ne!(
            preview_key(&dialog(ReportSubject::BugReport, ""), &snapshot, &crashed),
            base
        );
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_conversion_job("trim pass", JobPhase::Running),
                &src
            ),
            base
        );
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_conversion_job("trim pass", JobPhase::Succeeded),
                &src
            ),
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_conversion_job("trim pass", JobPhase::Running),
                &src
            )
        );
        assert_ne!(
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_conversion_job("trim pass A", JobPhase::Running),
                &src
            ),
            preview_key(
                &dialog(ReportSubject::BugReport, ""),
                &with_conversion_job("trim pass B", JobPhase::Running),
                &src
            )
        );
    }

    fn source(log: &[&str]) -> ReportSource {
        ReportSource {
            log_entries: log.iter().map(|s| s.to_string()).collect(),
            redactions: Vec::new(),
            engine_stopped: false,
            latest_crash: None,
        }
    }

    /// The preview must track the note's *content*: the user edits the
    /// note in the dialog, and a same-length edit (fixing a typo) must
    /// still reach the copied report.
    #[test]
    fn refresh_preview_rebuilds_when_a_same_length_note_edit_changes_the_note() {
        let snapshot = AppStateSnapshot::initial();
        let src = source(&["a"]);
        let mut dialog = dialog(ReportSubject::BugReport, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("(no description provided)"));

        dialog.note = "aaaa".into();
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("aaaa"));

        // Same length, different content: the preview must follow.
        dialog.note = "bbbb".into();
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("bbbb"));
        assert!(!dialog.preview.contains("aaaa"));
    }

    /// The preview must track alert *content*: a repeated fault
    /// aggregates into the existing alert — `occurrences` grows and the
    /// summary/detail are replaced — without adding an alert.
    #[test]
    fn refresh_preview_rebuilds_when_an_alert_repeats_without_a_new_alert() {
        let mut snapshot = AppStateSnapshot::initial();
        snapshot.alerts = vec![alert(1)];
        let src = source(&["a"]);
        let mut dialog = dialog(ReportSubject::BugReport, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("detail"));

        snapshot.alerts[0].occurrences = 2;
        snapshot.alerts[0].detail = "detail, second occurrence".into();
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("detail, second occurrence"));
    }

    /// The preview must track the engine state: an engine that stops
    /// while the dialog is open adds the crash text to a bug report.
    #[test]
    fn refresh_preview_rebuilds_when_the_engine_stops() {
        let snapshot = AppStateSnapshot::initial();
        let mut src = source(&["a"]);
        let mut dialog = dialog(ReportSubject::BugReport, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(!dialog.preview.contains("crash body marker"));

        // Same log, same alerts — only the engine state changes.
        src.engine_stopped = true;
        src.latest_crash = Some("crash body marker".into());
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("crash body marker"));
    }

    #[test]
    fn refresh_preview_rebuilds_only_when_the_key_changes() {
        let snapshot = AppStateSnapshot::initial();
        let src = source(&["a"]);
        let mut dialog = dialog(ReportSubject::BugReport, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        // The rebuild takes a fresh `Generated:` time; compare the rest.
        let without_stamp = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|l| !l.starts_with("Generated:"))
                .map(str::to_string)
                .collect()
        };
        let first = without_stamp(&dialog.preview);
        assert!(dialog.preview_key.is_some());
        assert!(dialog.preview.contains("== Log =="));

        // Same inputs: the preview is kept, not rebuilt.
        dialog.preview.push('x');
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.ends_with('x'));

        // A new note or a new log entry rebuilds it.
        dialog.note = "typed".into();
        refresh_preview(&mut dialog, &snapshot, &src);
        assert_eq!(
            without_stamp(&dialog.preview),
            first
                .iter()
                .map(|l| if l == "(no description provided)" {
                    "typed".to_string()
                } else {
                    l.clone()
                })
                .collect::<Vec<_>>()
        );
        let src = source(&["a", "b"]);
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("b\n"));
    }

    #[test]
    fn preview_key_changes_while_the_log_buffer_is_saturated() {
        // The log buffer holds 1000 entries; once full the entry count
        // no longer moves, so the key must follow the content instead.
        let full = vec!["entry".to_string(); 1000];
        let rotated: Vec<String> = full[1..]
            .iter()
            .cloned()
            .chain(std::iter::once("a longer entry".to_string()))
            .collect();
        assert_eq!(log_key(&full), log_key(&full.clone()));
        assert_ne!(log_key(&full), log_key(&rotated));
        // Rotation with a same-length replacement must move the key too:
        // the == Log == section shows content, not byte counts.
        let rotated_same_length: Vec<String> = full[1..]
            .iter()
            .cloned()
            .chain(std::iter::once("entr6".to_string()))
            .collect();
        assert_ne!(log_key(&full), log_key(&rotated_same_length));
    }

    /// The == Jobs == section renders kind, phase, error and log tail per
    /// published job; a job that advances while the dialog is open (the
    /// "Copy diagnostics… while converting" scenario) must refresh it.
    #[test]
    fn refresh_preview_rebuilds_when_a_job_line_changes() {
        let mut snapshot = AppStateSnapshot::initial();
        let mut running = JobStatus::running("");
        running.progress.log = "trim pass 1".into();
        snapshot.jobs.insert(JobKind::Conversion, running);
        let src = source(&["a"]);
        let mut dialog = dialog(ReportSubject::Diagnostics, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("trim pass 1"));

        if let Some(status) = snapshot.jobs.get_mut(&JobKind::Conversion) {
            status.progress.log.push_str("\ntrim pass 2");
            status.progress.phase = JobPhase::Succeeded;
        }
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("trim pass 2"));
        assert!(dialog.preview.contains("Succeeded"));
    }

    /// The engine-stopped bug report embeds the newest crash file's text;
    /// a changed crash text must reach the preview even though note, log
    /// and alerts all stay the same.
    #[test]
    fn refresh_preview_rebuilds_when_the_crash_text_changes() {
        let snapshot = AppStateSnapshot::initial();
        let mut src = source(&["a"]);
        src.engine_stopped = true;
        src.latest_crash = Some("crash marker A".into());
        let mut dialog = dialog(ReportSubject::BugReport, "");
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("crash marker A"));

        src.latest_crash = Some("crash marker B".into());
        refresh_preview(&mut dialog, &snapshot, &src);
        assert!(dialog.preview.contains("crash marker B"));
        assert!(!dialog.preview.contains("crash marker A"));
    }

    #[test]
    fn dialog_closes_after_copy() {
        let mut dialog = Some(dialog(ReportSubject::BugReport, "note"));
        close_dialog(&mut dialog);
        assert!(dialog.is_none());
    }

    #[test]
    fn diagnostics_dialog_opens_without_alerts() {
        let snapshot = AppStateSnapshot::initial();
        assert!(snapshot.alerts.is_empty());
        let mut open = None;
        open_diagnostics(&mut open);
        let current = open.as_ref().expect("dialog opens");
        assert_eq!(current.subject, ReportSubject::Diagnostics);
        assert!(current.note.is_empty());
        let text = report_text(&snapshot, &[], &[], false, None, current);
        assert!(!text.contains("== Problem =="));
        assert!(text.contains("== Jobs =="));
        assert!(text.contains("== Log =="));
        // Opening bug-report details replaces it and starts from an empty note.
        let mut open = Some(dialog(ReportSubject::Diagnostics, "old"));
        open_bug_report_details(&mut open);
        let current = open.as_ref().unwrap();
        assert_eq!(current.subject, ReportSubject::BugReport);
        assert!(current.note.is_empty());
    }
}
