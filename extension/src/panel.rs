//! The Codacy panel: every issue the Codacy language server reported in the
//! open projects, grouped by file, filterable, and live as files are analyzed.

use lathe_extension_api::{
    self as lathe, Diagnostic, Disclosure, DockSide, FileDiagnostics, ListItemNode, Severity,
    SurfaceEvent, TextStyle, Tone, ViewBuilder, ViewEvent,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

pub const PANEL_ID: &str = "codacy";
const LIST_ID: &str = "issues";
/// The language server name from `extension.toml`.
const SERVER_NAME: &str = "codacy";
const FILE_ROW_PREFIX: &str = "file:";
const ISSUE_ROW_PREFIX: &str = "issue:";
/// The server's `workspace/executeCommand` for analyzing changed files.
const ANALYZE_MODIFIED_COMMAND: &str = "codacy.analyzeModifiedFiles";

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum MinimumSeverity {
    #[default]
    All,
    Warnings,
    Errors,
}

impl MinimumSeverity {
    const OPTIONS: [(&'static str, &'static str); 3] = [
        ("all", "All Issues"),
        ("warnings", "Warnings and Errors"),
        ("errors", "Errors Only"),
    ];

    fn value(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Warnings => "warnings",
            Self::Errors => "errors",
        }
    }

    fn from_value(value: &str) -> Self {
        match value {
            "warnings" => Self::Warnings,
            "errors" => Self::Errors,
            _ => Self::All,
        }
    }

    fn admits(self, severity: Severity) -> bool {
        match self {
            Self::All => true,
            Self::Warnings => matches!(severity, Severity::Error | Severity::Warning),
            Self::Errors => matches!(severity, Severity::Error),
        }
    }
}

/// A visible row: a file header, or one of its issues.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    File(usize),
    Issue(usize, usize),
}

#[derive(Default)]
pub struct Panel {
    files: Vec<FileDiagnostics>,
    /// Absolute paths of files whose issues are hidden.
    collapsed: HashSet<String>,
    filter: String,
    minimum: MinimumSeverity,
    rows: Vec<Row>,
    /// Bumped whenever `rows` changes, so Lathe asks for them again.
    revision: u32,
    shown: bool,
    /// Diagnostics changed while the panel was hidden.
    stale: bool,
    load_error: Option<String>,
    /// What the last "Analyze Modified" click did, until results arrive.
    notice: Option<(String, Tone)>,
}

impl Panel {
    pub fn set_files(&mut self, files: Vec<FileDiagnostics>) {
        self.files = files;
        self.load_error = None;
        let present = self
            .files
            .iter()
            .map(|file| file.abs_path.as_str())
            .collect::<HashSet<_>>();
        self.collapsed
            .retain(|path| present.contains(path.as_str()));
        self.rebuild_rows();
    }

    fn matches(&self, file: &FileDiagnostics, diagnostic: &Diagnostic) -> bool {
        if !self.minimum.admits(diagnostic.severity) {
            return false;
        }
        let filter = self.filter.trim().to_lowercase();
        if filter.is_empty() {
            return true;
        }
        [
            Some(diagnostic.message.as_str()),
            Some(file.path.as_str()),
            diagnostic.code.as_deref(),
            diagnostic.source.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|text| text.to_lowercase().contains(&filter))
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        for (file_index, file) in self.files.iter().enumerate() {
            let issues = file
                .diagnostics
                .iter()
                .enumerate()
                .filter(|(_, diagnostic)| self.matches(file, diagnostic))
                .map(|(issue_index, _)| Row::Issue(file_index, issue_index))
                .collect::<Vec<_>>();
            if issues.is_empty() {
                continue;
            }
            rows.push(Row::File(file_index));
            if !self.collapsed.contains(&file.abs_path) {
                rows.extend(issues);
            }
        }
        self.rows = rows;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Counts of (errors, warnings, other) that pass the filters.
    fn counts(&self) -> (usize, usize, usize) {
        let mut counts = (0, 0, 0);
        for file in &self.files {
            for diagnostic in &file.diagnostics {
                if !self.matches(file, diagnostic) {
                    continue;
                }
                match diagnostic.severity {
                    Severity::Error => counts.0 += 1,
                    Severity::Warning => counts.1 += 1,
                    Severity::Information | Severity::Hint => counts.2 += 1,
                }
            }
        }
        counts
    }

    fn visible_issue_count(&self, file_index: usize) -> usize {
        self.files.get(file_index).map_or(0, |file| {
            file.diagnostics
                .iter()
                .filter(|diagnostic| self.matches(file, diagnostic))
                .count()
        })
    }

    pub fn view(&self) -> lathe::View {
        let (errors, warnings, other) = self.counts();
        let mut view = ViewBuilder::column();
        view.nested(true, |row| {
            row.badge(&plural(errors, "error"), Tone::Error)
                .badge(&plural(warnings, "warning"), Tone::Warning)
                .badge(&format!("{other} info"), Tone::Neutral)
                .spacer()
                .button("analyze-modified", "Analyze Modified", Some("play_filled"))
                .button("refresh", "Refresh", Some("rotate_cw"));
        });
        view.nested(true, |row| {
            row.text_input(
                "filter",
                &self.filter,
                Some("Filter by message, file or rule"),
            )
            .select(
                "severity",
                &MinimumSeverity::OPTIONS,
                Some(self.minimum.value()),
            );
        });
        if let Some(error) = &self.load_error {
            view.toned_text(error, TextStyle::Body, Tone::Error);
        }
        if let Some((notice, tone)) = &self.notice {
            view.toned_text(notice, TextStyle::Body, *tone);
        }
        if self.rows.is_empty() {
            let message = if self.files.is_empty() {
                "No Codacy issues. Files are analyzed when you open or save them, in projects \
                 that have a .codacy folder."
            } else {
                "No issues match the filters."
            };
            view.text(message, TextStyle::Muted);
        } else {
            view.virtual_list(LIST_ID, self.rows.len() as u32, self.revision);
        }
        view.build()
    }

    pub fn rows(&self, start: u32, count: u32) -> Vec<ListItemNode> {
        let start = start as usize;
        let end = start.saturating_add(count as usize).min(self.rows.len());
        self.rows
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| self.row_node(*row))
            .collect()
    }

    fn row_node(&self, row: Row) -> Option<ListItemNode> {
        match row {
            Row::File(file_index) => {
                let file = self.files.get(file_index)?;
                let collapsed = self.collapsed.contains(&file.abs_path);
                Some(ListItemNode {
                    id: format!("{FILE_ROW_PREFIX}{}", file.abs_path),
                    label: file.path.clone(),
                    detail: Some(format!(
                        "{} · {}",
                        file.project,
                        self.visible_issue_count(file_index)
                    )),
                    icon: None,
                    tooltip: Some(file.abs_path.clone()),
                    selected: false,
                    disabled: false,
                    indent: 0,
                    disclosure: if collapsed {
                        Disclosure::Collapsed
                    } else {
                        Disclosure::Expanded
                    },
                    menu: Vec::new(),
                })
            }
            Row::Issue(file_index, issue_index) => {
                let file = self.files.get(file_index)?;
                let diagnostic = file.diagnostics.get(issue_index)?;
                let rule = [diagnostic.source.as_deref(), diagnostic.code.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                let position = format!("{}:{}", diagnostic.line, diagnostic.column);
                Some(ListItemNode {
                    id: format!("{ISSUE_ROW_PREFIX}{issue_index}:{}", file.abs_path),
                    label: diagnostic
                        .message
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    detail: Some(if rule.is_empty() {
                        position
                    } else {
                        format!("{rule} · {position}")
                    }),
                    icon: Some(severity_icon(diagnostic.severity).to_string()),
                    tooltip: Some(match &diagnostic.code_url {
                        Some(url) => format!("{}\n\n{url}", diagnostic.message),
                        None => diagnostic.message.clone(),
                    }),
                    selected: false,
                    disabled: false,
                    indent: 1,
                    disclosure: Disclosure::None,
                    menu: Vec::new(),
                })
            }
        }
    }

    fn toggle(&mut self, abs_path: &str) {
        if !self.collapsed.remove(abs_path) {
            self.collapsed.insert(abs_path.to_string());
        }
        self.rebuild_rows();
    }

    /// The (absolute path, line, column) an issue row points at.
    fn issue_location(&self, row_id: &str) -> Option<(String, u32, u32)> {
        let rest = row_id.strip_prefix(ISSUE_ROW_PREFIX)?;
        let (issue_index, abs_path) = rest.split_once(':')?;
        let issue_index = issue_index.parse::<usize>().ok()?;
        let file = self.files.iter().find(|file| file.abs_path == abs_path)?;
        let diagnostic = file.diagnostics.get(issue_index)?;
        Some((file.abs_path.clone(), diagnostic.line, diagnostic.column))
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn severity_icon(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "x_circle",
        Severity::Warning => "warning",
        Severity::Information | Severity::Hint => "info",
    }
}

/// Asks the Codacy language server to analyze every file git reports as
/// changed. Results arrive as diagnostics, batch by batch.
pub fn analyze_modified() -> lathe::Result<u32> {
    lathe::execute_language_server_command(SERVER_NAME, ANALYZE_MODIFIED_COMMAND, "")
}

fn reload(panel: &mut Panel) {
    panel.notice = None;
    match lathe::list_diagnostics(&[SERVER_NAME]) {
        Ok(files) => panel.set_files(files),
        Err(error) => panel.load_error = Some(format!("Couldn't read diagnostics: {error}")),
    }
    panel.stale = false;
}

fn redraw(panel: &Panel) -> lathe::Result<()> {
    lathe::update_view(PANEL_ID, &panel.view())
}

/// Registers the panel and its handlers. Call from `zed::Extension::new`.
pub fn register() -> lathe::Result<()> {
    lathe::register_panel(PANEL_ID, "Codacy", Some("warning"), DockSide::Right)?;
    let panel = Rc::new(RefCell::new(Panel::default()));

    lathe::on_diagnostics_changed({
        let panel = panel.clone();
        move |servers| {
            if !servers.iter().any(|server| server == SERVER_NAME) {
                return Ok(());
            }
            let mut panel = panel.borrow_mut();
            if !panel.shown {
                panel.stale = true;
                return Ok(());
            }
            reload(&mut panel);
            redraw(&panel)
        }
    })?;

    lathe::on_surface_event({
        let panel = panel.clone();
        move |event| {
            let mut panel = panel.borrow_mut();
            match event {
                SurfaceEvent::ViewShown(view_id) if view_id == PANEL_ID => {
                    panel.shown = true;
                    if panel.stale || panel.files.is_empty() {
                        reload(&mut panel);
                    }
                    redraw(&panel)
                }
                SurfaceEvent::ViewHidden(view_id) if view_id == PANEL_ID => {
                    panel.shown = false;
                    Ok(())
                }
                _ => Ok(()),
            }
        }
    });

    lathe::on_provide_rows({
        let panel = panel.clone();
        move |view_id, list_id, start, count| {
            if (view_id, list_id) != (PANEL_ID, LIST_ID) {
                return Err(format!("unknown list {view_id}/{list_id}"));
            }
            Ok(panel.borrow().rows(start, count))
        }
    });

    lathe::on_view_event(move |view_id, element_id, event| {
        if view_id != PANEL_ID {
            return Ok(());
        }
        let mut panel = panel.borrow_mut();
        match (element_id, event) {
            ("refresh", ViewEvent::Clicked) => reload(&mut panel),
            ("analyze-modified", ViewEvent::Clicked) => {
                panel.notice = Some(match analyze_modified() {
                    Ok(_) => (
                        "Analyzing modified files. Issues show up here as each batch finishes; \
                         progress is in the status bar."
                            .to_string(),
                        Tone::Neutral,
                    ),
                    Err(error) => (format!("Couldn't start the analysis: {error}"), Tone::Error),
                });
            }
            ("filter", ViewEvent::InputChanged(text) | ViewEvent::Submitted(text)) => {
                panel.filter = text.clone();
                panel.rebuild_rows();
            }
            ("severity", ViewEvent::Selected(value)) => {
                panel.minimum = MinimumSeverity::from_value(value);
                panel.rebuild_rows();
            }
            (id, ViewEvent::Clicked | ViewEvent::Toggled(_)) if id.starts_with(FILE_ROW_PREFIX) => {
                let abs_path = id.trim_start_matches(FILE_ROW_PREFIX).to_string();
                panel.toggle(&abs_path);
            }
            (id, ViewEvent::Clicked) if id.starts_with(ISSUE_ROW_PREFIX) => {
                let Some((abs_path, line, column)) = panel.issue_location(id) else {
                    return Ok(());
                };
                return lathe::open_location(&abs_path, Some(line), Some(column));
            }
            _ => return Ok(()),
        }
        redraw(&panel)
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(line: u32, severity: Severity, message: &str, code: &str) -> Diagnostic {
        Diagnostic {
            line,
            column: 3,
            end_line: line,
            end_column: 8,
            severity,
            message: message.to_string(),
            source: Some("ESLint (Codacy)".to_string()),
            code: Some(code.to_string()),
            code_url: None,
        }
    }

    fn file(path: &str, diagnostics: Vec<Diagnostic>) -> FileDiagnostics {
        FileDiagnostics {
            path: path.to_string(),
            abs_path: format!("/work/app/{path}"),
            project: "app".to_string(),
            server: SERVER_NAME.to_string(),
            diagnostics,
        }
    }

    fn panel() -> Panel {
        let mut panel = Panel::default();
        panel.set_files(vec![
            file(
                "src/a.js",
                vec![
                    diagnostic(1, Severity::Error, "'x' is not defined", "no-undef"),
                    diagnostic(4, Severity::Warning, "Unexpected console", "no-console"),
                ],
            ),
            file(
                "src/b.py",
                vec![diagnostic(
                    2,
                    Severity::Information,
                    "Unused import os",
                    "unused-import",
                )],
            ),
        ]);
        panel
    }

    fn labels(panel: &Panel) -> Vec<String> {
        panel
            .rows(0, 100)
            .into_iter()
            .map(|row| row.label)
            .collect()
    }

    #[test]
    fn groups_issues_under_their_files() {
        let panel = panel();
        assert_eq!(
            labels(&panel),
            vec![
                "src/a.js",
                "'x' is not defined",
                "Unexpected console",
                "src/b.py",
                "Unused import os"
            ]
        );
        assert_eq!(panel.counts(), (1, 1, 1));
    }

    #[test]
    fn filters_by_severity_and_text_and_hides_empty_files() {
        let mut panel = panel();
        panel.minimum = MinimumSeverity::Warnings;
        panel.rebuild_rows();
        assert_eq!(
            labels(&panel),
            vec!["src/a.js", "'x' is not defined", "Unexpected console"]
        );

        panel.minimum = MinimumSeverity::All;
        panel.filter = "UNUSED".to_string();
        panel.rebuild_rows();
        assert_eq!(labels(&panel), vec!["src/b.py", "Unused import os"]);
        assert_eq!(panel.counts(), (0, 0, 1));

        panel.filter = "no-console".to_string();
        panel.rebuild_rows();
        assert_eq!(labels(&panel), vec!["src/a.js", "Unexpected console"]);
    }

    #[test]
    fn collapsing_a_file_hides_its_issues_and_survives_refresh() {
        let mut panel = panel();
        panel.toggle("/work/app/src/a.js");
        assert_eq!(
            labels(&panel),
            vec!["src/a.js", "src/b.py", "Unused import os"]
        );
        let revision = panel.revision;

        let files = panel.files.clone();
        panel.set_files(files);
        assert_eq!(
            labels(&panel),
            vec!["src/a.js", "src/b.py", "Unused import os"]
        );
        assert_ne!(panel.revision, revision);
    }

    #[test]
    fn issue_rows_point_at_their_location() {
        let panel = panel();
        let rows = panel.rows(0, 100);
        assert_eq!(
            rows[2].detail.as_deref(),
            Some("ESLint (Codacy) no-console · 4:3")
        );
        assert_eq!(
            panel.issue_location(&rows[2].id),
            Some(("/work/app/src/a.js".to_string(), 4, 3))
        );
        assert_eq!(panel.issue_location(&rows[0].id), None);
        assert_eq!(panel.rows(3, 100).len(), 2);
        assert!(panel.rows(10, 5).is_empty());
    }
}
