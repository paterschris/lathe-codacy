//! The Codacy panel. "Local Analysis" lists what the Codacy language server
//! reported in the open projects, live as files are analyzed. "Codacy Cloud"
//! lists the repository's open issues on Codacy Cloud: a backlog to work
//! through. Both group issues by file and open an issue's location on click.
//! "Pull Requests" lists the repository's pull requests on Codacy, with
//! their quality gates and the issues each adds.

mod pull_requests;

use crate::{agent, cloud, setup};
use lathe_extension_api::{
    self as lathe, Diagnostic, Disclosure, DockSide, FileDiagnostics, ListItemNode, MenuEntry,
    Severity, SurfaceEvent, TextStyle, Tone, ViewBuilder, ViewEvent,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

pub const PANEL_ID: &str = "codacy";
const LIST_ID: &str = "issues";
const CLOUD_LIST_ID: &str = "cloud-issues";
const CLOUD_GROUP_ROW_PREFIX: &str = "cloud-group:";
const CLOUD_ISSUE_ROW_PREFIX: &str = "cloud-issue:";
/// Select value for "no filter".
const ALL: &str = "all";
const RESOLVE_ISSUE: &str = "resolve";
const RESOLVE_FILE: &str = "resolve-file";
const RESOLVE_GROUP: &str = "resolve-group";
const FORGET_SENT: &str = "forget-sent";
const RESOLVE_HINT: &str = "Right-click an issue or a group to resolve it with an agent.";

fn issue_menu() -> Vec<MenuEntry> {
    vec![MenuEntry {
        id: RESOLVE_ISSUE.to_string(),
        label: "Resolve with Agent…".to_string(),
    }]
}

const IGNORE_ISSUE: &str = "ignore";
const IGNORE_GROUP: &str = "ignore-group";
const UNIGNORE_ISSUE: &str = "unignore";
const UNIGNORE_GROUP: &str = "unignore-group";
const IGNORED_HINT: &str = "Issues ignored on Codacy. Right-click to report one again. They leave the open list right \
     away here, and on Codacy after its next analysis.";

fn unignore_group_entry(count: usize) -> MenuEntry {
    MenuEntry {
        id: UNIGNORE_GROUP.to_string(),
        label: if count == 1 {
            "Unignore It on Codacy".to_string()
        } else {
            format!("Unignore All {count} on Codacy")
        },
    }
}

/// A Cloud issue's menu: resolving it, or ignoring it on Codacy.
fn cloud_issue_menu() -> Vec<MenuEntry> {
    let mut menu = issue_menu();
    menu.push(MenuEntry {
        id: IGNORE_ISSUE.to_string(),
        label: "Ignore on Codacy…".to_string(),
    });
    menu
}

fn ignore_group_entry(count: usize) -> MenuEntry {
    MenuEntry {
        id: IGNORE_GROUP.to_string(),
        label: if count == 1 {
            "Ignore It on Codacy…".to_string()
        } else {
            format!("Ignore All {count} on Codacy…")
        },
    }
}

fn file_menu() -> Vec<MenuEntry> {
    vec![MenuEntry {
        id: RESOLVE_FILE.to_string(),
        label: "Resolve All in File with Agent…".to_string(),
    }]
}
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

/// A visible row of the Local view: a file header, a rule header (its key
/// and how many issues pass the filters), or an issue as (file, issue)
/// indexes.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Row {
    File(usize),
    Rule(String, usize),
    Issue(usize, usize),
}

/// How the Local view groups issues. It only holds files you've opened or
/// saved, so files are the default.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum LocalGroupBy {
    #[default]
    File,
    Rule,
}

impl LocalGroupBy {
    const OPTIONS: [(&'static str, &'static str); 2] =
        [("file", "Group by File"), ("rule", "Group by Rule")];

    fn value(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Rule => "rule",
        }
    }

    fn from_value(value: &str) -> Self {
        match value {
            "rule" => Self::Rule,
            _ => Self::File,
        }
    }
}

/// A local issue's rule group: the tool and the rule, since two tools can
/// use the same rule name.
fn local_rule_key(diagnostic: &Diagnostic) -> String {
    format!(
        "{}\u{1f}{}",
        diagnostic
            .source
            .as_deref()
            .map(|source| source.trim_end_matches(" (Codacy)"))
            .unwrap_or_default(),
        diagnostic.code.as_deref().unwrap_or("(no rule)")
    )
}

fn split_local_rule_key(key: &str) -> (&str, &str) {
    key.split_once('\u{1f}').unwrap_or(("", key))
}

/// Identifies a local issue, to remember which went to an agent. Saving
/// re-analyzes a file, so this outlives the indexes.
fn local_issue_key(file: &FileDiagnostics, diagnostic: &Diagnostic) -> String {
    format!(
        "{}:{}:{}",
        file.abs_path,
        diagnostic.line,
        diagnostic.code.as_deref().unwrap_or_default()
    )
}

const LOCAL_RULE_ROW_PREFIX: &str = "rule:";

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Mode {
    #[default]
    Local,
    Cloud,
    PullRequests,
}

impl Mode {
    const OPTIONS: [(&'static str, &'static str); 3] = [
        ("local", "Local Analysis"),
        ("cloud", "Codacy Cloud"),
        ("pull-requests", "Pull Requests"),
    ];

    fn value(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
            Self::PullRequests => "pull-requests",
        }
    }

    fn from_value(value: &str) -> Self {
        match value {
            "cloud" => Self::Cloud,
            "pull-requests" => Self::PullRequests,
            _ => Self::Local,
        }
    }
}

/// How the Cloud view groups issues. Rule is the default: with thousands of
/// issues, a rule's issues are the ones that share a fix.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum GroupBy {
    #[default]
    Rule,
    Category,
    File,
}

impl GroupBy {
    const OPTIONS: [(&'static str, &'static str); 3] = [
        ("rule", "Group by Rule"),
        ("category", "Group by Category"),
        ("file", "Group by File"),
    ];

    fn value(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Category => "category",
            Self::File => "file",
        }
    }

    fn from_value(value: &str) -> Self {
        match value {
            "category" => Self::Category,
            "file" => Self::File,
            _ => Self::Rule,
        }
    }

    fn key(self, issue: &cloud::Issue) -> &str {
        match self {
            Self::Rule => &issue.pattern,
            Self::Category => &issue.category,
            Self::File => &issue.file_path,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Category => "category",
            Self::File => "file",
        }
    }

    /// Files list their issues right away; rules and categories, which can
    /// hold hundreds, start collapsed.
    fn starts_expanded(self) -> bool {
        self == Self::File
    }
}

/// A visible row of the Cloud view: a group header (key and how many of its
/// issues pass the text filter), or an issue by its index in `issues`.
#[derive(Clone, PartialEq, Eq, Debug)]
enum CloudRow {
    Group(String, usize),
    Issue(usize),
}

/// Identifies an issue across reloads, to remember which went to an agent.
fn issue_key(issue: &cloud::Issue) -> String {
    format!("{}:{}:{}", issue.file_path, issue.line, issue.pattern)
}

#[derive(Default)]
struct CloudState {
    /// The project folder being shown, when there's more than one.
    root: Option<String>,
    filters: cloud::Filters,
    summary: Option<cloud::Summary>,
    /// The issues the list shows: `open`, or the ignored ones.
    issues: Vec<cloud::Issue>,
    /// Open issues; how many match the filters on Codacy is `total`, which
    /// can exceed `open.len()`.
    open: Vec<cloud::Issue>,
    total: u64,
    ignored: Vec<cloud::IgnoredIssue>,
    ignored_total: u64,
    show_ignored: bool,
    /// The project and filters `issues` were loaded for.
    loaded: Option<(String, cloud::Filters)>,
    error: Option<String>,
    group_by: GroupBy,
    /// Group keys whose expanded state differs from `group_by`'s default.
    toggled: HashSet<String>,
    /// Issues sent to an agent this session, by [`issue_key`].
    sent: HashSet<String>,
    rows: Vec<CloudRow>,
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
    mode: Mode,
    local_group_by: LocalGroupBy,
    /// Collapsed rule groups in the Local view.
    collapsed_rules: HashSet<String>,
    /// Local issues sent to an agent this session, by [`local_issue_key`].
    local_sent: HashSet<String>,
    cloud: CloudState,
    /// Cloud issues loaded for other windows' projects, by folder, so
    /// switching windows shows them without asking Codacy again.
    cloud_stash: BTreeMap<String, CloudState>,
    /// Each project's pull requests, by folder.
    pull_requests: BTreeMap<String, pull_requests::PullRequestsState>,
    /// Whether the Setup checklist is open, once the user has toggled it;
    /// until then it's open while local analysis isn't ready.
    setup_expanded: Option<bool>,
}

impl Panel {
    pub fn set_files(&mut self, mut files: Vec<FileDiagnostics>) {
        files.retain(|file| setup::in_window(&file.abs_path));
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

    /// The (file, issue) indexes in local rule group `key` that pass the
    /// filters, by file then line.
    fn local_rule_issues(&self, key: &str) -> Vec<(usize, usize)> {
        let mut issues = Vec::new();
        for (file_index, file) in self.files.iter().enumerate() {
            for (issue_index, diagnostic) in file.diagnostics.iter().enumerate() {
                if local_rule_key(diagnostic) == key && self.matches(file, diagnostic) {
                    issues.push((file_index, issue_index));
                }
            }
        }
        issues.sort_by(|&(file_a, issue_a), &(file_b, issue_b)| {
            let a = (
                &self.files[file_a].abs_path,
                self.files[file_a].diagnostics[issue_a].line,
            );
            let b = (
                &self.files[file_b].abs_path,
                self.files[file_b].diagnostics[issue_b].line,
            );
            a.cmp(&b)
        });
        issues
    }

    fn rebuild_rows(&mut self) {
        if self.local_group_by == LocalGroupBy::Rule {
            let mut rules = BTreeMap::<String, Vec<(usize, usize)>>::new();
            for (file_index, file) in self.files.iter().enumerate() {
                for (issue_index, diagnostic) in file.diagnostics.iter().enumerate() {
                    if self.matches(file, diagnostic) {
                        rules
                            .entry(local_rule_key(diagnostic))
                            .or_default()
                            .push((file_index, issue_index));
                    }
                }
            }
            let mut rules = rules.into_iter().collect::<Vec<_>>();
            rules.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
            let mut rows = Vec::new();
            for (key, _) in rules {
                let issues = self.local_rule_issues(&key);
                let expanded = !self.collapsed_rules.contains(&key);
                rows.push(Row::Rule(key, issues.len()));
                if expanded {
                    rows.extend(
                        issues
                            .into_iter()
                            .map(|(file_index, issue_index)| Row::Issue(file_index, issue_index)),
                    );
                }
            }
            self.rows = rows;
            self.revision = self.revision.wrapping_add(1);
            return;
        }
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
        let mut view = ViewBuilder::column();
        header(&mut view, self.mode);
        self.setup_view(&mut view);
        match self.mode {
            Mode::Local => self.local_view(&mut view),
            Mode::Cloud => self.cloud_view(&mut view, None),
            Mode::PullRequests => self.pull_requests_view(&mut view, None),
        }
        view.build()
    }

    fn setup_expanded(&self, folders: &[setup::Folder]) -> bool {
        self.setup_expanded.unwrap_or_else(|| {
            folders.is_empty() || !folders.iter().all(setup::Folder::local_ready)
        })
    }

    /// The Setup checklist: what Codacy needs in each folder, and a way to
    /// do or explain each step.
    fn setup_view(&self, view: &mut ViewBuilder) {
        let folders = setup::window_folders();
        let expanded = self.setup_expanded(&folders);
        let waiting = folders
            .iter()
            .filter(|folder| !folder.local_ready())
            .count();
        let summary = if folders.is_empty() {
            "Setup · waiting for a file to analyze".to_string()
        } else if waiting == 0 {
            "Setup · ready".to_string()
        } else {
            format!("Setup · {} needs attention", plural(waiting, "folder"))
        };
        view.tree_item(
            "setup-toggle",
            &summary,
            0,
            if expanded {
                Disclosure::Expanded
            } else {
                Disclosure::Collapsed
            },
            false,
        );
        if !expanded {
            return;
        }
        if folders.is_empty() {
            view.text(
                "Open a file Codacy analyzes, such as JavaScript, Python or Rust. Lathe starts \
                 Codacy's language server for its folder, and the steps show up here.",
                TextStyle::Muted,
            );
            return;
        }
        for folder in &folders {
            if folders.len() > 1 {
                view.text(folder.name(), TextStyle::Heading);
            }
            step_line(
                view,
                "Language server",
                &folder.server,
                "starts when you open a file it analyzes",
            );
            step_line(
                view,
                "Codacy CLI",
                &folder.cli,
                "found when the language server starts",
            );
            step_line(
                view,
                "This folder",
                &folder.configured,
                "checked when the language server starts",
            );
            if matches!(folder.configured, setup::Step::Needed(_))
                && matches!(folder.server, setup::Step::Done(_))
            {
                view.markdown(
                    "Setting up writes a `.codacy` folder here with Codacy's rules, or your \
                     repository's rules on Codacy Cloud when `CODACY_PROJECT_TOKEN` is set.",
                );
                view.button(
                    &format!("{SETUP_RUN_PREFIX}{}", folder.root),
                    "Set Up Codacy",
                    Some("play_filled"),
                );
            }

            view.text("For Codacy Cloud (optional)", TextStyle::Muted);
            let project = cloud::project_for(&folder.root);
            let repository = match (&project, cloud::problem_for(&folder.root)) {
                (Some(project), _) => setup::Step::Done(format!(
                    "{} on {}",
                    project.repository.display_name(),
                    cloud::provider_name(project.repository.provider)
                )),
                (None, Some(problem)) => setup::Step::Needed(problem),
                (None, None) => setup::Step::Unknown,
            };
            step_line(
                view,
                "Repository",
                &repository,
                "read from the folder's origin remote",
            );
            let Some(project) = project else {
                continue;
            };
            if project.token.is_some() {
                step_line(
                    view,
                    "Token",
                    &setup::Step::Done(format!("{} is set", cloud::TOKEN_VARIABLE)),
                    "",
                );
            } else {
                step_line(
                    view,
                    "Token",
                    &setup::Step::Needed(format!("{} isn't set", cloud::TOKEN_VARIABLE)),
                    "",
                );
                view.markdown(&format!(
                    "1. On Codacy, open [Access management]({TOKEN_PAGE}) and create an \
                     **account** API token.\n\
                     2. Add this line to your shell profile, such as `~/.zshrc`:\n\
                     `export {}=<the token>`\n\
                     3. Quit Lathe completely and reopen it, so it reads the profile again.",
                    cloud::TOKEN_VARIABLE
                ));
                continue;
            }
            step_line(view, "Access", &folder.cloud_access, "not checked yet");
            match &folder.cloud_access {
                setup::Step::Done(_) => {}
                setup::Step::Needed(_) => {
                    view.markdown(&format!(
                        "If the repository isn't on Codacy yet, [add it]({ADD_REPOSITORY_DOCS}), \
                         then check again."
                    ));
                    view.button(
                        &format!("{SETUP_CHECK_PREFIX}{}", folder.root),
                        "Check Again",
                        Some("rotate_cw"),
                    );
                }
                setup::Step::Unknown => {
                    view.button(
                        &format!("{SETUP_CHECK_PREFIX}{}", folder.root),
                        "Check",
                        Some("rotate_cw"),
                    );
                }
            }
        }
        view.divider();
    }

    fn local_view(&self, view: &mut ViewBuilder) {
        let (errors, warnings, other) = self.counts();
        view.nested(true, |row| {
            row.badge(&plural(errors, "error"), Tone::Error)
                .badge(&plural(warnings, "warning"), Tone::Warning)
                .badge(&format!("{other} info"), Tone::Neutral)
                .spacer()
                .button("analyze-modified", "Analyze Modified", Some("play_filled"));
        });
        view.text_input(
            "filter",
            &self.filter,
            Some("Filter by message, file or rule"),
        );
        view.nested(true, |row| {
            row.select(
                "severity",
                &MinimumSeverity::OPTIONS,
                Some(self.minimum.value()),
            )
            .select(
                "local-group-by",
                &LocalGroupBy::OPTIONS,
                Some(self.local_group_by.value()),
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
            view.text(RESOLVE_HINT, TextStyle::Muted);
            view.virtual_list(LIST_ID, self.rows.len() as u32, self.revision);
        }
    }

    pub fn rows(&self, start: u32, count: u32) -> Vec<ListItemNode> {
        let start = start as usize;
        let end = start.saturating_add(count as usize).min(self.rows.len());
        self.rows
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| self.row_node(row))
            .collect()
    }

    fn row_node(&self, row: &Row) -> Option<ListItemNode> {
        match *row {
            Row::Rule(ref key, count) => {
                let (tool, rule) = split_local_rule_key(key);
                let issues = self.local_rule_issues(key);
                let sent = issues
                    .iter()
                    .filter(|&&(file_index, issue_index)| {
                        let file = &self.files[file_index];
                        self.local_sent
                            .contains(&local_issue_key(file, &file.diagnostics[issue_index]))
                    })
                    .count();
                let files = issues
                    .iter()
                    .map(|&(file_index, _)| file_index)
                    .collect::<HashSet<_>>()
                    .len();
                let mut detail = [tool.to_string(), plural(files, "file"), count.to_string()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                if sent > 0 {
                    detail.push_str(&format!(" · {sent} sent to agents"));
                }
                let left = issues.len() - sent;
                let mut menu = Vec::new();
                if left > 0 {
                    menu.push(MenuEntry {
                        id: RESOLVE_GROUP.to_string(),
                        label: if sent == 0 {
                            format!("Resolve All {} with Agent…", issues.len())
                        } else {
                            format!("Resolve the Remaining {left} with Agent…")
                        },
                    });
                }
                if sent > 0 {
                    menu.push(MenuEntry {
                        id: FORGET_SENT.to_string(),
                        label: "Forget Which Were Sent".to_string(),
                    });
                }
                Some(ListItemNode {
                    id: format!("{LOCAL_RULE_ROW_PREFIX}{key}"),
                    label: agent::short_rule(rule).to_string(),
                    detail: Some(detail),
                    icon: None,
                    tooltip: Some(if tool.is_empty() {
                        rule.to_string()
                    } else {
                        format!("{tool}: {rule}")
                    }),
                    selected: false,
                    disabled: false,
                    indent: 0,
                    disclosure: if self.collapsed_rules.contains(key) {
                        Disclosure::Collapsed
                    } else {
                        Disclosure::Expanded
                    },
                    menu,
                })
            }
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
                    menu: file_menu(),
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
                let mut detail = match self.local_group_by {
                    LocalGroupBy::File if rule.is_empty() => position,
                    LocalGroupBy::File => format!("{rule} · {position}"),
                    LocalGroupBy::Rule => format!("{}:{position}", file.path),
                };
                if self.local_sent.contains(&local_issue_key(file, diagnostic)) {
                    detail.push_str(" · sent");
                }
                Some(ListItemNode {
                    id: format!("{ISSUE_ROW_PREFIX}{issue_index}:{}", file.abs_path),
                    label: diagnostic
                        .message
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    detail: Some(detail),
                    icon: Some(severity_icon(diagnostic.severity).to_string()),
                    tooltip: Some(match &diagnostic.code_url {
                        Some(url) => format!("{}\n\n{url}", diagnostic.message),
                        None => diagnostic.message.clone(),
                    }),
                    selected: false,
                    disabled: false,
                    indent: 1,
                    disclosure: Disclosure::None,
                    menu: issue_menu(),
                })
            }
        }
    }

    /// Puts the Cloud issues loaded for `root` in view, keeping the ones in
    /// view now for when their window is active again. Returns whether
    /// `root`'s issues were loaded before.
    fn switch_cloud_project(&mut self, root: &str) -> bool {
        if self
            .cloud
            .loaded
            .as_ref()
            .is_some_and(|(loaded, _)| loaded == root)
        {
            return true;
        }
        let chosen = self.cloud.root.clone();
        let group_by = self.cloud.group_by;
        let show_ignored = self.cloud.show_ignored;
        let previous = std::mem::take(&mut self.cloud);
        if let Some((loaded, _)) = &previous.loaded {
            self.cloud_stash.insert(loaded.clone(), previous);
        }
        let restored = match self.cloud_stash.remove(root) {
            Some(state) => {
                self.cloud = state;
                true
            }
            None => {
                self.cloud.group_by = group_by;
                self.cloud.show_ignored = show_ignored;
                false
            }
        };
        self.cloud.root = chosen;
        if restored {
            self.rebuild_cloud_rows();
        }
        restored
    }

    /// Shows the Cloud issues of the active window's project, if they were
    /// loaded before. Loading new ones is left to the user, since a window
    /// switch handler must finish quickly.
    fn follow_window(&mut self) {
        let projects = cloud::projects();
        if let Some(project) = self.cloud_project(&projects) {
            self.switch_cloud_project(&project.root);
        }
        // The filter may have changed while another window was active.
        self.rebuild_pull_request_rows();
    }

    /// The project the Cloud view shows: the chosen one, or the first.
    fn cloud_project(&self, projects: &[cloud::Project]) -> Option<cloud::Project> {
        projects
            .iter()
            .find(|project| Some(&project.root) == self.cloud.root.as_ref())
            .or_else(|| projects.first())
            .cloned()
    }

    fn cloud_matches(&self, issue: &cloud::Issue) -> bool {
        let filter = self.filter.trim().to_lowercase();
        filter.is_empty()
            || [
                issue.message.as_str(),
                issue.file_path.as_str(),
                issue.category.as_str(),
                issue.tool.as_str(),
                issue.pattern.as_str(),
            ]
            .into_iter()
            .any(|text| text.to_lowercase().contains(&filter))
    }

    fn cloud_group_expanded(&self, key: &str) -> bool {
        self.cloud.group_by.starts_expanded() != self.cloud.toggled.contains(key)
    }

    /// Indexes of the issues in group `key` that pass the text filter, by
    /// file then line.
    fn cloud_group_issues(&self, key: &str) -> Vec<usize> {
        let group_by = self.cloud.group_by;
        let mut indexes = (0..self.cloud.issues.len())
            .filter(|&index| {
                let issue = &self.cloud.issues[index];
                group_by.key(issue) == key && self.cloud_matches(issue)
            })
            .collect::<Vec<_>>();
        indexes.sort_by(|&a, &b| {
            let (a, b) = (&self.cloud.issues[a], &self.cloud.issues[b]);
            (&a.file_path, a.line).cmp(&(&b.file_path, b.line))
        });
        indexes
    }

    fn rebuild_cloud_rows(&mut self) {
        let group_by = self.cloud.group_by;
        let mut groups = BTreeMap::<&str, Vec<usize>>::new();
        for (index, issue) in self.cloud.issues.iter().enumerate() {
            if self.cloud_matches(issue) {
                groups.entry(group_by.key(issue)).or_default().push(index);
            }
        }
        let mut groups = groups.into_iter().collect::<Vec<_>>();
        if group_by != GroupBy::File {
            // Biggest first: that's where a batch does the most.
            groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
        }
        let mut rows = Vec::new();
        for (key, mut indexes) in groups {
            indexes.sort_by(|&a, &b| {
                let (a, b) = (&self.cloud.issues[a], &self.cloud.issues[b]);
                (&a.file_path, a.line).cmp(&(&b.file_path, b.line))
            });
            rows.push(CloudRow::Group(key.to_string(), indexes.len()));
            if self.cloud_group_expanded(key) {
                rows.extend(indexes.into_iter().map(CloudRow::Issue));
            }
        }
        self.cloud.rows = rows;
        self.revision = self.revision.wrapping_add(1);
    }

    /// What the Cloud and Pull Requests views start with: the project to
    /// show, a choice of project when the window has several, and what's
    /// missing when Codacy can't be asked about any. Returns the project
    /// when the view can go on to show `what` (such as "issues").
    fn cloud_preamble(&self, view: &mut ViewBuilder, what: &str) -> Option<cloud::Project> {
        let projects = cloud::projects();
        let Some(project) = self.cloud_project(&projects) else {
            let problems = cloud::problems();
            if problems.is_empty() {
                view.text(
                    "Open a file in a project cloned from GitHub, GitLab or Bitbucket, and it \
                     shows up here once Codacy's language server starts for it.",
                    TextStyle::Muted,
                );
            }
            for problem in problems {
                view.toned_text(&problem, TextStyle::Body, Tone::Warning);
            }
            return None;
        };
        if projects.len() > 1 {
            let options = projects
                .iter()
                .map(|project| (project.root.clone(), project.repository.display_name()))
                .collect::<Vec<_>>();
            let options = options
                .iter()
                .map(|(root, name)| (root.as_str(), name.as_str()))
                .collect::<Vec<_>>();
            view.select("cloud-project", &options, Some(&project.root));
        }
        if project.token.is_none() {
            view.markdown(&format!(
                "To see **{}**'s {what} on Codacy Cloud, set `{}` to an account API token \
                 in your shell profile (create one on Codacy under **My Account > Access \
                 management**), then quit and reopen Lathe.",
                project.repository.display_name(),
                cloud::TOKEN_VARIABLE
            ));
            return None;
        }
        Some(project)
    }

    /// `progress` replaces the list while issues load: `(label, fraction)`.
    fn cloud_view(&self, view: &mut ViewBuilder, progress: Option<(&str, Option<f32>)>) {
        let Some(project) = self.cloud_preamble(view, "issues") else {
            return;
        };
        let repository = &project.repository;
        let loaded_here = self
            .cloud
            .loaded
            .as_ref()
            .is_some_and(|(root, _)| *root == project.root);
        if progress.is_none() && !loaded_here && self.cloud.error.is_none() {
            view.text(
                &format!("{}'s issues haven't loaded yet.", repository.display_name()),
                TextStyle::Muted,
            );
            view.button("cloud-load", "Load Issues", Some("download"));
            return;
        }

        let analyzed = self.cloud.summary.as_ref().map(|summary| {
            let commit = summary
                .commit
                .as_deref()
                .map(|sha| sha.get(..7).unwrap_or(sha).to_string());
            let date = summary
                .analyzed_at
                .as_deref()
                .map(|time| time.get(..10).unwrap_or(time).to_string());
            match (commit, date, summary.branch.as_deref()) {
                (Some(commit), Some(date), Some(branch)) => {
                    format!("{branch} as of {commit}, analyzed {date}")
                }
                (Some(commit), _, _) => format!("as of {commit}"),
                _ => "not analyzed yet".to_string(),
            }
        });
        view.nested(true, |row| {
            row.text(&repository.display_name(), TextStyle::Body);
            if let Some(analyzed) = &analyzed {
                row.text(analyzed, TextStyle::Muted);
            }
        });
        view.markdown(&format!("[Open in Codacy]({})", repository.web_url()));

        let level_options = self.level_options();
        let category_options = self.category_options();
        view.text_input(
            "filter",
            &self.filter,
            Some("Filter by message, file, tool or rule"),
        );
        view.nested(true, |row| {
            row.select(
                "cloud-level",
                &borrowed(&level_options),
                Some(self.cloud.filters.level.as_deref().unwrap_or(ALL)),
            );
            row.select(
                "cloud-category",
                &borrowed(&category_options),
                Some(self.cloud.filters.category.as_deref().unwrap_or(ALL)),
            );
            row.select(
                "cloud-group-by",
                &GroupBy::OPTIONS,
                Some(self.cloud.group_by.value()),
            );
            let show_options = self.show_options();
            row.select(
                "cloud-show",
                &borrowed(&show_options),
                Some(if self.cloud.show_ignored {
                    "ignored"
                } else {
                    "open"
                }),
            );
        });

        if let Some((label, fraction)) = progress {
            view.progress(fraction, Some(label));
            return;
        }
        if let Some(error) = &self.cloud.error {
            view.toned_text(error, TextStyle::Body, Tone::Error);
        }
        if let Some((notice, tone)) = &self.notice {
            view.toned_text(notice, TextStyle::Body, *tone);
        }
        if self.cloud.loaded.is_none() {
            if self.cloud.error.is_none() {
                view.text("Not loaded yet. Click Refresh.", TextStyle::Muted);
            }
            return;
        }
        let shown = self.cloud.issues.len() as u64;
        let available = if self.cloud.show_ignored {
            self.cloud.ignored_total
        } else {
            self.cloud.total
        };
        if available > shown {
            view.toned_text(
                &format!(
                    "Showing the first {shown} of {available} issues. Narrow them down with \
                     the level and category filters."
                ),
                TextStyle::Body,
                Tone::Warning,
            );
        }
        let groups = self
            .cloud
            .rows
            .iter()
            .filter(|row| matches!(row, CloudRow::Group(..)))
            .count();
        let noun = match (self.cloud.group_by, groups) {
            (GroupBy::Category, 1) => "category".to_string(),
            (GroupBy::Category, _) => "categories".to_string(),
            (group_by, count) => plural(count, group_by.noun())
                .rsplit(' ')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        let visible = self
            .cloud
            .issues
            .iter()
            .filter(|issue| self.cloud_matches(issue))
            .count();
        view.text(
            &format!("{} in {groups} {noun}", plural(visible, "issue")),
            TextStyle::Muted,
        );
        if self.cloud.rows.is_empty() {
            let message = match (self.cloud.issues.is_empty(), self.cloud.show_ignored) {
                (true, false) => "Codacy has no open issues here that match the filters.",
                (true, true) => "Nothing that matches the filters is ignored on Codacy.",
                (false, _) => "No issues match the filter.",
            };
            view.text(message, TextStyle::Muted);
        } else {
            view.text(
                if self.cloud.show_ignored {
                    IGNORED_HINT
                } else {
                    RESOLVE_HINT
                },
                TextStyle::Muted,
            );
            view.virtual_list(CLOUD_LIST_ID, self.cloud.rows.len() as u32, self.revision);
        }
    }

    fn show_options(&self) -> Vec<(String, String)> {
        vec![
            ("open".to_string(), format!("Open ({})", self.cloud.total)),
            (
                "ignored".to_string(),
                format!("Ignored ({})", self.cloud.ignored_total),
            ),
        ]
    }

    fn level_options(&self) -> Vec<(String, String)> {
        let levels = self
            .cloud
            .summary
            .as_ref()
            .map(|summary| summary.levels.clone())
            .unwrap_or_default();
        let total = levels.iter().map(|(_, count)| count).sum::<u64>();
        let mut options = vec![(ALL.to_string(), format!("All levels ({total})"))];
        options.extend(
            levels
                .into_iter()
                .map(|(level, count)| (level.clone(), format!("{level} ({count})"))),
        );
        options
    }

    fn category_options(&self) -> Vec<(String, String)> {
        let categories = self
            .cloud
            .summary
            .as_ref()
            .map(|summary| summary.categories.clone())
            .unwrap_or_default();
        let mut options = vec![(ALL.to_string(), "All categories".to_string())];
        options.extend(categories.into_iter().map(|(category, count)| {
            (
                category.clone(),
                format!("{} ({count})", spaced_category(&category)),
            )
        }));
        options
    }

    pub fn cloud_rows(&self, start: u32, count: u32) -> Vec<ListItemNode> {
        let start = start as usize;
        let end = start
            .saturating_add(count as usize)
            .min(self.cloud.rows.len());
        self.cloud
            .rows
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| self.cloud_row_node(row))
            .collect()
    }

    fn cloud_row_node(&self, row: &CloudRow) -> Option<ListItemNode> {
        let group_by = self.cloud.group_by;
        match row {
            CloudRow::Group(key, count) => {
                let issues = self.cloud_group_issues(key);
                let sent = issues
                    .iter()
                    .filter(|&&index| {
                        self.cloud
                            .sent
                            .contains(&issue_key(&self.cloud.issues[index]))
                    })
                    .count();
                let first = issues
                    .first()
                    .and_then(|&index| self.cloud.issues.get(index));
                let (label, mut detail, tooltip) = match group_by {
                    GroupBy::File => (key.clone(), count.to_string(), None),
                    GroupBy::Rule => (
                        agent::short_rule(key).to_string(),
                        match first {
                            Some(issue) => format!(
                                "{} · {} · {count}",
                                issue.tool,
                                spaced_category(&issue.category)
                            ),
                            None => count.to_string(),
                        },
                        Some(match first {
                            Some(issue) => format!(
                                "{key}\n\n{}",
                                issue.message.lines().next().unwrap_or_default()
                            ),
                            None => key.clone(),
                        }),
                    ),
                    GroupBy::Category => (spaced_category(key), count.to_string(), None),
                };
                if sent > 0 {
                    detail.push_str(&format!(" · {sent} sent to agents"));
                }
                Some(ListItemNode {
                    id: format!("{CLOUD_GROUP_ROW_PREFIX}{key}"),
                    label,
                    detail: Some(detail),
                    icon: None,
                    tooltip,
                    selected: false,
                    disabled: false,
                    indent: 0,
                    disclosure: if self.cloud_group_expanded(key) {
                        Disclosure::Expanded
                    } else {
                        Disclosure::Collapsed
                    },
                    menu: match group_by {
                        _ if self.cloud.show_ignored => vec![unignore_group_entry(issues.len())],
                        GroupBy::File => {
                            let mut menu = file_menu();
                            menu.push(ignore_group_entry(issues.len()));
                            menu
                        }
                        GroupBy::Rule | GroupBy::Category => {
                            let left = issues.len() - sent;
                            let mut menu = Vec::new();
                            if left > 0 {
                                menu.push(MenuEntry {
                                    id: RESOLVE_GROUP.to_string(),
                                    label: if sent == 0 {
                                        format!("Resolve All {} with Agent…", issues.len())
                                    } else {
                                        format!("Resolve the Remaining {left} with Agent…")
                                    },
                                });
                            }
                            if sent > 0 {
                                menu.push(MenuEntry {
                                    id: FORGET_SENT.to_string(),
                                    label: "Forget Which Were Sent".to_string(),
                                });
                            }
                            menu.push(ignore_group_entry(issues.len()));
                            menu
                        }
                    },
                })
            }
            CloudRow::Issue(index) => {
                let issue = self.cloud.issues.get(*index)?;
                let mut detail = match group_by {
                    GroupBy::File => format!(
                        "{} · {} · line {}",
                        spaced_category(&issue.category),
                        issue.tool,
                        issue.line
                    ),
                    GroupBy::Rule | GroupBy::Category => {
                        format!("{}:{}", issue.file_path, issue.line)
                    }
                };
                if self.cloud.sent.contains(&issue_key(issue)) {
                    detail.push_str(" · sent");
                }
                if self.cloud.show_ignored
                    && let Some(ignored) = self
                        .cloud
                        .ignored
                        .iter()
                        .find(|ignored| ignored.issue.id == issue.id)
                {
                    detail.push_str(&format!(" · {}", describe_ignore(ignored)));
                }
                Some(ListItemNode {
                    id: format!("{CLOUD_ISSUE_ROW_PREFIX}{index}"),
                    label: issue.message.lines().next().unwrap_or_default().to_string(),
                    detail: Some(detail),
                    icon: Some(level_icon(&issue.level).to_string()),
                    tooltip: Some(format!(
                        "{}\n\n{} {} · {}",
                        issue.message, issue.level, issue.category, issue.pattern
                    )),
                    selected: false,
                    disabled: false,
                    indent: 1,
                    disclosure: Disclosure::None,
                    menu: if self.cloud.show_ignored {
                        vec![MenuEntry {
                            id: UNIGNORE_ISSUE.to_string(),
                            label: "Unignore on Codacy".to_string(),
                        }]
                    } else {
                        cloud_issue_menu()
                    },
                })
            }
        }
    }

    fn toggle_cloud_group(&mut self, key: &str) {
        if !self.cloud.toggled.remove(key) {
            self.cloud.toggled.insert(key.to_string());
        }
        self.rebuild_cloud_rows();
    }

    fn set_cloud_group_by(&mut self, group_by: GroupBy) {
        if self.cloud.group_by != group_by {
            self.cloud.group_by = group_by;
            self.cloud.toggled.clear();
            self.rebuild_cloud_rows();
        }
    }

    /// The (absolute path, line) a Cloud issue row points at.
    fn cloud_issue_location(&self, row_id: &str) -> Option<(String, u32)> {
        let index = row_id
            .strip_prefix(CLOUD_ISSUE_ROW_PREFIX)?
            .parse::<usize>()
            .ok()?;
        let issue = self.cloud.issues.get(index)?;
        let (root, _) = self.cloud.loaded.as_ref()?;
        Some((
            format!("{}/{}", root.trim_end_matches('/'), issue.file_path),
            issue.line,
        ))
    }

    fn set_cloud_issues(&mut self, root: String, filters: cloud::Filters, issues: cloud::Issues) {
        self.cloud.open = issues.issues;
        self.cloud.total = issues.total;
        self.cloud.loaded = Some((root, filters));
        self.cloud.error = None;
        self.show_current_cloud_list();
    }

    fn set_cloud_ignored(&mut self, ignored: Vec<cloud::IgnoredIssue>, total: u64) {
        self.cloud.ignored = ignored;
        self.cloud.ignored_total = total;
        self.show_current_cloud_list();
    }

    /// Points `issues` at the open or ignored list, whichever is showing.
    fn show_current_cloud_list(&mut self) {
        self.cloud.issues = if self.cloud.show_ignored {
            self.cloud
                .ignored
                .iter()
                .map(|ignored| ignored.issue.clone())
                .collect()
        } else {
            self.cloud.open.clone()
        };
        let group_by = self.cloud.group_by;
        let present = self
            .cloud
            .issues
            .iter()
            .map(|issue| group_by.key(issue))
            .collect::<HashSet<_>>();
        let toggled = std::mem::take(&mut self.cloud.toggled);
        self.cloud.toggled = toggled
            .into_iter()
            .filter(|key| present.contains(key.as_str()))
            .collect();
        self.rebuild_cloud_rows();
    }

    fn local_issue_context(
        &self,
        file: &FileDiagnostics,
        diagnostic: &Diagnostic,
    ) -> agent::IssueContext {
        agent::IssueContext {
            path: file.path.clone(),
            line: diagnostic.line,
            column: Some(diagnostic.column),
            message: diagnostic.message.clone(),
            severity: severity_name(diagnostic.severity).to_string(),
            tool: diagnostic
                .source
                .as_deref()
                .map(|source| source.trim_end_matches(" (Codacy)").to_string()),
            rule: diagnostic.code.clone(),
            category: None,
            line_text: None,
            rule_url: diagnostic.code_url.clone(),
        }
    }

    /// The next batch of a local rule group: its issues not sent to an agent
    /// yet, in one project folder (the first that has any). Returns the
    /// thread and the keys of the issues it covers.
    fn local_rule_batch(&self, row_id: &str) -> Option<(agent::Thread, Vec<String>)> {
        let key = row_id.strip_prefix(LOCAL_RULE_ROW_PREFIX)?;
        let (_, rule) = split_local_rule_key(key);
        let all = self.local_rule_issues(key);
        let unsent = all
            .iter()
            .map(|&(file_index, issue_index)| {
                let file = &self.files[file_index];
                (file, &file.diagnostics[issue_index])
            })
            .filter(|(file, diagnostic)| {
                !self.local_sent.contains(&local_issue_key(file, diagnostic))
            })
            .collect::<Vec<_>>();
        let (first_file, _) = unsent.first()?;
        let root = first_file.abs_path.strip_suffix(&first_file.path)?;
        // A thread works in one project folder; other folders' issues of the
        // same rule go in the next batch.
        let in_root = unsent
            .iter()
            .filter(|(file, _)| file.abs_path.strip_suffix(&file.path) == Some(root))
            .collect::<Vec<_>>();
        let contexts = in_root
            .iter()
            .map(|(file, diagnostic)| self.local_issue_context(file, diagnostic))
            .collect::<Vec<_>>();
        let (thread, covered) = agent::group_thread(
            root,
            &agent::Source::Local,
            &agent::Group::Rule(rule.to_string()),
            &contexts,
            all.len(),
        )?;
        let keys = in_root[..covered]
            .iter()
            .map(|(file, diagnostic)| local_issue_key(file, diagnostic))
            .collect();
        Some((thread, keys))
    }

    /// The agent thread for a local issue row or file row.
    fn local_thread(&self, row_id: &str, whole_file: bool) -> Option<agent::Thread> {
        let (file, indexes) = if whole_file {
            let abs_path = row_id.strip_prefix(FILE_ROW_PREFIX)?;
            let file = self.files.iter().find(|file| file.abs_path == abs_path)?;
            let indexes = (0..file.diagnostics.len())
                .filter(|&index| self.matches(file, &file.diagnostics[index]))
                .collect::<Vec<_>>();
            (file, indexes)
        } else {
            let rest = row_id.strip_prefix(ISSUE_ROW_PREFIX)?;
            let (index, abs_path) = rest.split_once(':')?;
            let file = self.files.iter().find(|file| file.abs_path == abs_path)?;
            (file, vec![index.parse::<usize>().ok()?])
        };
        let root = file.abs_path.strip_suffix(&file.path)?;
        let issues = indexes
            .into_iter()
            .filter_map(|index| file.diagnostics.get(index))
            .map(|diagnostic| self.local_issue_context(file, diagnostic))
            .collect::<Vec<_>>();
        agent::thread(root, &agent::Source::Local, &issues)
    }

    fn cloud_issue_context(&self, issue: &cloud::Issue) -> agent::IssueContext {
        agent::IssueContext {
            path: issue.file_path.clone(),
            line: issue.line,
            column: None,
            message: issue.message.clone(),
            severity: issue.level.clone(),
            tool: Some(issue.tool.clone()).filter(|tool| !tool.is_empty()),
            rule: Some(issue.pattern.clone()),
            category: Some(spaced_category(&issue.category)),
            line_text: issue.line_text.clone(),
            rule_url: None,
        }
    }

    fn cloud_source(&self, root: &str) -> agent::Source {
        let repository = cloud::projects()
            .into_iter()
            .find(|project| project.root == root)
            .map(|project| project.repository.display_name())
            .unwrap_or_else(|| "this repository".to_string());
        let summary = self.cloud.summary.as_ref();
        agent::Source::Cloud {
            repository,
            commit: summary.and_then(|summary| summary.commit.clone()),
            branch: summary.and_then(|summary| summary.branch.clone()),
        }
    }

    /// The agent thread for a Cloud issue row, or a file group's row.
    fn cloud_thread(&self, row_id: &str, whole_group: bool) -> Option<agent::Thread> {
        let (root, _) = self.cloud.loaded.as_ref()?;
        let indexes = if whole_group {
            self.cloud_group_issues(row_id.strip_prefix(CLOUD_GROUP_ROW_PREFIX)?)
        } else {
            vec![
                row_id
                    .strip_prefix(CLOUD_ISSUE_ROW_PREFIX)?
                    .parse::<usize>()
                    .ok()?,
            ]
        };
        let issues = indexes
            .into_iter()
            .filter_map(|index| self.cloud.issues.get(index))
            .map(|issue| self.cloud_issue_context(issue))
            .collect::<Vec<_>>();
        agent::thread(root, &self.cloud_source(root), &issues)
    }

    /// The next batch of a rule or category group: its issues not sent to an
    /// agent yet. Returns the thread and the keys of the issues it covers.
    fn cloud_group_batch(&self, row_id: &str) -> Option<(agent::Thread, Vec<String>)> {
        let (root, _) = self.cloud.loaded.as_ref()?;
        let key = row_id.strip_prefix(CLOUD_GROUP_ROW_PREFIX)?;
        let group = match self.cloud.group_by {
            GroupBy::Rule => agent::Group::Rule(key.to_string()),
            GroupBy::Category => agent::Group::Category(spaced_category(key)),
            GroupBy::File => return None,
        };
        let all = self.cloud_group_issues(key);
        let unsent = all
            .iter()
            .map(|&index| &self.cloud.issues[index])
            .filter(|issue| !self.cloud.sent.contains(&issue_key(issue)))
            .collect::<Vec<_>>();
        let contexts = unsent
            .iter()
            .map(|issue| self.cloud_issue_context(issue))
            .collect::<Vec<_>>();
        let (thread, covered) =
            agent::group_thread(root, &self.cloud_source(root), &group, &contexts, all.len())?;
        let keys = unsent[..covered]
            .iter()
            .map(|issue| issue_key(issue))
            .collect();
        Some((thread, keys))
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

fn borrowed(options: &[(String, String)]) -> Vec<(&str, &str)> {
    options
        .iter()
        .map(|(value, label)| (value.as_str(), label.as_str()))
        .collect()
}

/// "BestPractice" to "Best Practice".
fn spaced_category(category: &str) -> String {
    let mut spaced = String::new();
    for (index, character) in category.chars().enumerate() {
        if index > 0 && character.is_ascii_uppercase() {
            spaced.push(' ');
        }
        spaced.push(character);
    }
    spaced
}

fn level_icon(level: &str) -> &'static str {
    match level {
        "Error" => "x_circle",
        "High" | "Warning" => "warning",
        _ => "info",
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "Error",
        Severity::Warning => "Warning",
        Severity::Information => "Information",
        Severity::Hint => "Hint",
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

/// Refresh on its own row in the top right, where nothing it shares a row
/// with can push it out of a narrow panel, then the Local/Cloud switch.
const SETUP_RUN_PREFIX: &str = "setup-run:";
const SETUP_CHECK_PREFIX: &str = "setup-check:";
const SET_UP_COMMAND: &str = "codacy.setUpProject";
const TOKEN_PAGE: &str = "https://app.codacy.com/account/access-management";
const ADD_REPOSITORY_DOCS: &str =
    "https://docs.codacy.com/organizations/managing-repositories/#adding-a-repository";

/// One checklist line: "✓ Codacy CLI: found at …", "! This folder: …", or
/// "· Language server: starts when …" while it isn't known.
fn step_line(view: &mut ViewBuilder, name: &str, step: &setup::Step, unknown: &str) {
    let (mark, text, tone) = match step {
        setup::Step::Done(text) => ("✓", text.as_str(), Tone::Success),
        setup::Step::Needed(text) => ("!", text.as_str(), Tone::Warning),
        setup::Step::Unknown => ("·", unknown, Tone::Neutral),
    };
    let line = if text.is_empty() {
        format!("{mark} {name}")
    } else {
        format!("{mark} {name}: {text}")
    };
    view.toned_text(&line, TextStyle::Body, tone);
}

/// Asks Lathe which folders the active window has, and checks the ones
/// Codacy's language server hasn't started in for a configuration.
fn follow_active_window() {
    let folders = lathe::window_folders().unwrap_or_else(|error| {
        eprintln!("Codacy: couldn't read the window's folders: {error}");
        Vec::new()
    });
    setup::set_window_folders(folders);
    for folder in setup::window_folders() {
        if matches!(folder.configured, setup::Step::Unknown) {
            setup::check_configured(&folder.root);
        }
    }
}

/// Checks each folder for a Codacy configuration again.
fn recheck_setup() {
    for folder in setup::window_folders() {
        setup::check_configured(&folder.root);
    }
}

/// Asks Codacy Cloud about the folder's repository, for the checklist.
fn check_cloud_access(root: &str) {
    let Some(project) = cloud::project_for(root) else {
        return;
    };
    let Some(token) = project.token.clone() else {
        return;
    };
    let mut send = cloud::http_send(&token);
    let result = cloud::fetch_summary(&project.repository, &mut send).map(|_| ());
    setup::note_cloud_access(root, result);
}

fn header(view: &mut ViewBuilder, mode: Mode) {
    view.nested(true, |row| {
        row.spacer().button("refresh", "Refresh", Some("rotate_cw"));
    });
    view.select("mode", &Mode::OPTIONS, Some(mode.value()));
}

fn redraw(panel: &Panel) -> lathe::Result<()> {
    lathe::update_view(PANEL_ID, &panel.view())
}

/// Shows progress in place of the Cloud or Pull Requests list while Codacy
/// answers.
fn redraw_with_progress(panel: &Panel, label: &str, fraction: Option<f32>) {
    let mut view = ViewBuilder::column();
    header(&mut view, panel.mode);
    let progress = Some((label, fraction));
    match panel.mode {
        Mode::PullRequests => panel.pull_requests_view(&mut view, progress),
        Mode::Local | Mode::Cloud => panel.cloud_view(&mut view, progress),
    }
    if let Err(error) = lathe::update_view(PANEL_ID, &view.build()) {
        eprintln!("Codacy: showing progress failed: {error}");
    }
}

/// Asks why `count` issues should be ignored on Codacy: one of
/// [`cloud::IGNORE_REASONS`]' values, or `None` if the user backed out.
fn ask_ignore_reason(count: usize) -> Result<Option<String>, String> {
    let reasons = cloud::IGNORE_REASONS
        .iter()
        .map(|(value, label, explanation)| lathe::PickItem {
            id: value.to_string(),
            label: label.to_string(),
            detail: Some(explanation.to_string()),
        })
        .collect::<Vec<_>>();
    let question = if count == 1 {
        "Ignore this issue on Codacy, for everyone, because it's…".to_string()
    } else {
        format!("Ignore these {count} issues on Codacy, for everyone, because they're…")
    };
    lathe::quick_pick(&question, &reasons).map_err(|error| format!("Couldn't ask why: {error}"))
}

/// "False positive" for "FalsePositive".
fn ignore_reason_label(reason: &str) -> &str {
    cloud::IGNORE_REASONS
        .iter()
        .find(|(value, ..)| *value == reason)
        .map_or(reason, |(_, label, _)| label)
}

/// Asks why, then ignores the Cloud issues at `indexes` on Codacy. Returns
/// whether the panel changed and needs redrawing.
fn ignore_on_codacy(panel: &mut Panel, indexes: &[usize]) -> bool {
    let projects = cloud::projects();
    let Some(project) = panel.cloud_project(&projects) else {
        return false;
    };
    let Some(token) = project.token.clone() else {
        return false;
    };
    let ids = indexes
        .iter()
        .filter_map(|&index| panel.cloud.issues.get(index))
        .map(|issue| issue.id.clone())
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return false;
    }
    let reason = match ask_ignore_reason(ids.len()) {
        Ok(Some(reason)) => reason,
        // Dismissed: nothing to do.
        Ok(None) => return false,
        Err(error) => {
            panel.notice = Some((error, Tone::Error));
            return true;
        }
    };
    let label = ignore_reason_label(&reason);
    let mut send = cloud::http_send(&token);
    match cloud::ignore_issues(
        &project.repository,
        &ids,
        &reason,
        "Ignored from the Codacy panel in Lathe",
        &mut send,
    ) {
        Ok(()) => {
            let ignored = ids.iter().collect::<HashSet<_>>();
            let (now_ignored, still_open): (Vec<_>, Vec<_>) = std::mem::take(&mut panel.cloud.open)
                .into_iter()
                .partition(|issue| ignored.contains(&issue.id));
            panel.cloud.open = still_open;
            let moved = now_ignored.len() as u64;
            panel.cloud.total = panel.cloud.total.saturating_sub(moved);
            panel.cloud.ignored_total += moved;
            panel
                .cloud
                .ignored
                .extend(now_ignored.into_iter().map(|issue| cloud::IgnoredIssue {
                    issue,
                    reason: Some(reason.clone()),
                    ignored_by: None,
                    ignored_at: None,
                }));
            panel.show_current_cloud_list();
            panel.notice = Some((
                format!(
                    "Ignored {} on Codacy as {}. Codacy's level and category counts still \
                     include ignored issues.",
                    plural(ids.len(), "issue"),
                    label.to_lowercase()
                ),
                Tone::Neutral,
            ));
        }
        Err(error) => {
            panel.notice = Some((format!("Couldn't ignore on Codacy: {error}"), Tone::Error));
        }
    }
    true
}

/// "ignored as false positive by paterschris, 2026-12-10"
fn describe_ignore(ignored: &cloud::IgnoredIssue) -> String {
    let mut text = match ignored.reason.as_deref().and_then(|reason| {
        cloud::IGNORE_REASONS
            .iter()
            .find(|(value, ..)| *value == reason)
    }) {
        Some((_, label, _)) => format!("ignored as {}", label.to_lowercase()),
        None => "ignored".to_string(),
    };
    if let Some(by) = &ignored.ignored_by {
        text.push_str(&format!(" by {by}"));
    }
    if let Some(date) = ignored.ignored_at.as_deref().and_then(|at| at.get(..10)) {
        text.push_str(&format!(", {date}"));
    }
    text
}

/// Restores the ignored Cloud issues at `indexes` (into the shown list) on
/// Codacy, one request each, and moves those that worked back to open.
fn unignore_on_codacy(panel: &mut Panel, indexes: &[usize]) -> bool {
    let projects = cloud::projects();
    let Some(project) = panel.cloud_project(&projects) else {
        return false;
    };
    let Some(token) = project.token.clone() else {
        return false;
    };
    let ids = indexes
        .iter()
        .filter_map(|&index| panel.cloud.issues.get(index))
        .map(|issue| issue.id.clone())
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let mut send = cloud::http_send(&token);
    let mut restored = HashSet::new();
    let mut failure = None;
    for id in &ids {
        match cloud::unignore_issue(&project.repository, id, &mut send) {
            Ok(()) => {
                restored.insert(id.clone());
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let (back, still_ignored): (Vec<_>, Vec<_>) = std::mem::take(&mut panel.cloud.ignored)
        .into_iter()
        .partition(|ignored| restored.contains(&ignored.issue.id));
    panel.cloud.ignored = still_ignored;
    let moved = back.len() as u64;
    panel.cloud.ignored_total = panel.cloud.ignored_total.saturating_sub(moved);
    panel.cloud.total += moved;
    panel
        .cloud
        .open
        .extend(back.into_iter().map(|ignored| ignored.issue));
    panel.show_current_cloud_list();
    panel.notice = Some(match failure {
        None => (
            format!(
                "Codacy reports {} again.",
                if restored.len() == 1 {
                    "it".to_string()
                } else {
                    format!("these {}", restored.len())
                }
            ),
            Tone::Neutral,
        ),
        Some(error) => (
            format!(
                "Unignored {} of {} before Codacy refused: {error}",
                restored.len(),
                ids.len()
            ),
            Tone::Error,
        ),
    });
    true
}

/// Loads the Cloud view's issues from Codacy, unless they're already loaded
/// for this project and filters and `force` is off. The summary (commit and
/// filter counts) is fetched again only when forced or the project changed.
fn load_cloud(panel: &mut Panel, force: bool) {
    let projects = cloud::projects();
    let Some(project) = panel.cloud_project(&projects) else {
        return;
    };
    let Some(token) = project.token.clone() else {
        return;
    };
    panel.switch_cloud_project(&project.root);
    let filters = panel.cloud.filters.clone();
    let loaded_for = Some((project.root.clone(), filters.clone()));
    if !force && panel.cloud.loaded == loaded_for {
        return;
    }
    let project_changed = panel
        .cloud
        .loaded
        .as_ref()
        .is_none_or(|(root, _)| *root != project.root);
    if project_changed {
        panel.cloud.toggled.clear();
        panel.cloud.sent.clear();
    }
    let mut send = cloud::http_send(&token);

    if force || project_changed || panel.cloud.summary.is_none() {
        redraw_with_progress(panel, "Asking Codacy about the repository…", None);
        let summary = cloud::fetch_summary(&project.repository, &mut send);
        setup::note_cloud_access(
            &project.root,
            summary.as_ref().map(|_| ()).map_err(Clone::clone),
        );
        match summary {
            Ok(summary) => panel.cloud.summary = Some(summary),
            Err(error) => {
                panel.cloud.summary = None;
                panel.cloud.loaded = None;
                panel.cloud.issues.clear();
                panel.cloud.rows.clear();
                panel.cloud.error = Some(error);
                return;
            }
        }
    }

    let result = {
        let panel: &Panel = panel;
        cloud::fetch_issues(
            &project.repository,
            &filters,
            &mut send,
            &mut |loaded, total| {
                let fraction =
                    (total > 0).then(|| loaded as f32 / total.min(cloud::MAX_ISSUES as u64) as f32);
                redraw_with_progress(
                    panel,
                    &format!("Loaded {loaded} of {total} issues"),
                    fraction,
                );
            },
        )
    };
    let mut issues = match result {
        Ok(issues) => issues,
        Err(error) => {
            panel.cloud.error = Some(error);
            return;
        }
    };
    // Codacy's issue search still returns issues after they're ignored, so
    // take them out here. Showing them is the lesser problem than failing,
    // so a failure only notes it.
    let ignored = match cloud::fetch_ignored(&project.repository, &filters, &mut send) {
        Ok((ignored, ignored_total)) => {
            let ids = ignored
                .iter()
                .map(|ignored| ignored.issue.id.as_str())
                .collect::<HashSet<_>>();
            issues
                .issues
                .retain(|issue| !ids.contains(issue.id.as_str()));
            issues.total = issues.total.saturating_sub(ignored_total);
            (ignored, ignored_total)
        }
        Err(error) => {
            panel.notice = Some((
                format!("Couldn't check which issues are ignored on Codacy: {error}"),
                Tone::Warning,
            ));
            (Vec::new(), 0)
        }
    };
    panel.set_cloud_issues(project.root, filters, issues);
    panel.set_cloud_ignored(ignored.0, ignored.1);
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
            follow_active_window();
            // A setup finishing shows up as its first results; catch it.
            for folder in setup::window_folders() {
                if !matches!(folder.configured, setup::Step::Done(_)) {
                    setup::check_configured(&folder.root);
                }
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
                    follow_active_window();
                    panel.follow_window();
                    recheck_setup();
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

    // Each window keeps showing what the panel drew while it was active, so
    // drawing for the newly active window leaves the others as they were.
    lathe::on_window_changed({
        let panel = panel.clone();
        move || {
            let mut panel = panel.borrow_mut();
            follow_active_window();
            if !panel.shown {
                panel.stale = true;
                return Ok(());
            }
            reload(&mut panel);
            panel.follow_window();
            redraw(&panel)
        }
    });

    lathe::on_provide_rows({
        let panel = panel.clone();
        move |view_id, list_id, start, count| match (view_id, list_id) {
            (PANEL_ID, LIST_ID) => Ok(panel.borrow().rows(start, count)),
            (PANEL_ID, CLOUD_LIST_ID) => Ok(panel.borrow().cloud_rows(start, count)),
            (PANEL_ID, pull_requests::PULL_REQUEST_LIST_ID) => {
                Ok(panel.borrow().pull_request_rows(start, count))
            }
            _ => Err(format!("unknown list {view_id}/{list_id}")),
        }
    });

    lathe::on_view_event(move |view_id, element_id, event| {
        if view_id != PANEL_ID {
            return Ok(());
        }
        let mut panel = panel.borrow_mut();
        match (element_id, event) {
            ("refresh", ViewEvent::Clicked) => match panel.mode {
                Mode::Local => {
                    recheck_setup();
                    reload(&mut panel);
                }
                Mode::Cloud => {
                    recheck_setup();
                    load_cloud(&mut panel, true);
                }
                Mode::PullRequests => {
                    recheck_setup();
                    panel.notice = None;
                    pull_requests::load_pull_requests(&mut panel, true);
                }
            },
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
                panel.rebuild_cloud_rows();
                panel.rebuild_pull_request_rows();
            }
            ("mode", ViewEvent::Selected(value)) => {
                panel.mode = Mode::from_value(value);
                match panel.mode {
                    Mode::Local => {}
                    Mode::Cloud => load_cloud(&mut panel, false),
                    Mode::PullRequests => {
                        pull_requests::load_pull_requests(&mut panel, false);
                        panel.rebuild_pull_request_rows();
                    }
                }
            }
            ("cloud-load", ViewEvent::Clicked) => {
                load_cloud(&mut panel, false);
            }
            ("cloud-project", ViewEvent::Selected(root)) => {
                panel.cloud.root = Some(root.clone());
                if panel.mode == Mode::PullRequests {
                    pull_requests::load_pull_requests(&mut panel, false);
                    panel.rebuild_pull_request_rows();
                } else {
                    load_cloud(&mut panel, false);
                }
            }
            ("pr-load", ViewEvent::Clicked) => {
                pull_requests::load_pull_requests(&mut panel, false);
            }
            ("pr-state", ViewEvent::Selected(value)) => {
                panel.notice = None;
                pull_requests::choose_state(&mut panel, value);
            }
            (pull_requests::REANALYZE, ViewEvent::Clicked) => {
                let Some(number) = panel.selected_pull_request() else {
                    return Ok(());
                };
                pull_requests::reanalyze_pull_request(&mut panel, number);
            }
            (id, ViewEvent::MenuChosen(entry)) if entry == pull_requests::REANALYZE => {
                let Some(number) = pull_requests::pull_request_number(id) else {
                    return Ok(());
                };
                pull_requests::reanalyze_pull_request(&mut panel, number);
            }
            (id, ViewEvent::Clicked) if id.starts_with(pull_requests::PULL_REQUEST_ROW_PREFIX) => {
                let Some(number) = pull_requests::pull_request_number(id) else {
                    return Ok(());
                };
                if panel.click_pull_request(number) {
                    redraw_with_progress(&panel, &format!("Loading #{number}'s issues…"), None);
                    pull_requests::load_pull_request_issues(&mut panel, number);
                }
            }
            (id, ViewEvent::Toggled(_))
                if id.starts_with(pull_requests::PULL_REQUEST_ROW_PREFIX) =>
            {
                let Some(number) = pull_requests::pull_request_number(id) else {
                    return Ok(());
                };
                if panel.toggle_pull_request(number) {
                    redraw_with_progress(&panel, &format!("Loading #{number}'s issues…"), None);
                    pull_requests::load_pull_request_issues(&mut panel, number);
                }
            }
            (id, ViewEvent::Clicked)
                if id.starts_with(pull_requests::PULL_REQUEST_ISSUE_ROW_PREFIX) =>
            {
                return pull_requests::issue_clicked(&mut panel, id);
            }
            (id, ViewEvent::MenuChosen(entry))
                if id.starts_with(pull_requests::PULL_REQUEST_ISSUE_ROW_PREFIX) =>
            {
                pull_requests::issue_menu_chosen(&mut panel, id, entry)?;
            }
            ("cloud-level", ViewEvent::Selected(level)) => {
                panel.cloud.filters.level = (level != ALL).then(|| level.clone());
                load_cloud(&mut panel, false);
            }
            ("cloud-group-by", ViewEvent::Selected(value)) => {
                panel.set_cloud_group_by(GroupBy::from_value(value));
            }
            ("cloud-category", ViewEvent::Selected(category)) => {
                panel.cloud.filters.category = (category != ALL).then(|| category.clone());
                load_cloud(&mut panel, false);
            }
            (id, ViewEvent::Clicked | ViewEvent::Toggled(_))
                if id.starts_with(CLOUD_GROUP_ROW_PREFIX) =>
            {
                let key = id.trim_start_matches(CLOUD_GROUP_ROW_PREFIX).to_string();
                panel.toggle_cloud_group(&key);
            }
            (id, ViewEvent::MenuChosen(entry))
                if id.starts_with(CLOUD_GROUP_ROW_PREFIX) && entry == FORGET_SENT =>
            {
                let Some(key) = id.strip_prefix(CLOUD_GROUP_ROW_PREFIX) else {
                    return Ok(());
                };
                let keys = panel
                    .cloud_group_issues(key)
                    .into_iter()
                    .map(|index| issue_key(&panel.cloud.issues[index]))
                    .collect::<Vec<_>>();
                for key in keys {
                    panel.cloud.sent.remove(&key);
                }
                panel.rebuild_cloud_rows();
            }
            (id, ViewEvent::MenuChosen(entry))
                if id.starts_with(CLOUD_GROUP_ROW_PREFIX) && entry == RESOLVE_GROUP =>
            {
                let Some((thread, keys)) = panel.cloud_group_batch(id) else {
                    return Ok(());
                };
                match lathe::start_agent_thread(&thread.title, &thread.prompt) {
                    // Counted as sent once the picker opens. If it's dismissed,
                    // Lathe can't tell the extension, so the group's menu also
                    // offers to forget what was sent.
                    Ok(()) => {
                        panel.cloud.sent.extend(keys);
                        panel.rebuild_cloud_rows();
                    }
                    Err(error) => {
                        panel.notice = Some((
                            format!("Couldn't start an agent thread: {error}"),
                            Tone::Error,
                        ));
                    }
                }
            }
            (id, ViewEvent::MenuChosen(entry))
                if entry == RESOLVE_ISSUE || entry == RESOLVE_FILE =>
            {
                let whole_file = entry == RESOLVE_FILE;
                let thread = if id.starts_with(CLOUD_ISSUE_ROW_PREFIX)
                    || id.starts_with(CLOUD_GROUP_ROW_PREFIX)
                {
                    panel.cloud_thread(id, whole_file)
                } else {
                    panel.local_thread(id, whole_file)
                };
                let Some(thread) = thread else {
                    return Ok(());
                };
                match lathe::start_agent_thread(&thread.title, &thread.prompt) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        panel.notice = Some((
                            format!("Couldn't start an agent thread: {error}"),
                            Tone::Error,
                        ));
                    }
                }
            }
            (id, ViewEvent::Clicked) if id.starts_with(CLOUD_ISSUE_ROW_PREFIX) => {
                let Some((abs_path, line)) = panel.cloud_issue_location(id) else {
                    return Ok(());
                };
                return lathe::open_location(&abs_path, Some(line), None);
            }
            (id, ViewEvent::MenuChosen(entry))
                if (id.starts_with(CLOUD_ISSUE_ROW_PREFIX) && entry == IGNORE_ISSUE)
                    || (id.starts_with(CLOUD_GROUP_ROW_PREFIX) && entry == IGNORE_GROUP) =>
            {
                let indexes = if let Some(key) = id.strip_prefix(CLOUD_GROUP_ROW_PREFIX) {
                    panel.cloud_group_issues(key)
                } else {
                    match id
                        .trim_start_matches(CLOUD_ISSUE_ROW_PREFIX)
                        .parse::<usize>()
                    {
                        Ok(index) => vec![index],
                        Err(_) => return Ok(()),
                    }
                };
                if !ignore_on_codacy(&mut panel, &indexes) {
                    return Ok(());
                }
            }
            ("setup-toggle", ViewEvent::Clicked | ViewEvent::Toggled(_)) => {
                let expanded = panel.setup_expanded(&setup::window_folders());
                panel.setup_expanded = Some(!expanded);
            }
            (id, ViewEvent::Clicked) if id.starts_with(SETUP_RUN_PREFIX) => {
                let root = id.trim_start_matches(SETUP_RUN_PREFIX);
                let arguments = zed_extension_api::serde_json::json!([root]).to_string();
                panel.notice = Some(
                    match lathe::execute_language_server_command(
                        SERVER_NAME,
                        SET_UP_COMMAND,
                        &arguments,
                    ) {
                        Ok(_) => (
                            "Setting up Codacy. Progress is in the status bar; the first time \
                             installs Codacy's tools, which can take a few minutes."
                                .to_string(),
                            Tone::Neutral,
                        ),
                        Err(error) => (format!("Couldn't start the setup: {error}"), Tone::Error),
                    },
                );
            }
            (id, ViewEvent::Clicked) if id.starts_with(SETUP_CHECK_PREFIX) => {
                check_cloud_access(id.trim_start_matches(SETUP_CHECK_PREFIX));
            }
            ("cloud-show", ViewEvent::Selected(value)) => {
                panel.cloud.show_ignored = value == "ignored";
                panel.cloud.toggled.clear();
                panel.show_current_cloud_list();
            }
            (id, ViewEvent::MenuChosen(entry))
                if (id.starts_with(CLOUD_ISSUE_ROW_PREFIX) && entry == UNIGNORE_ISSUE)
                    || (id.starts_with(CLOUD_GROUP_ROW_PREFIX) && entry == UNIGNORE_GROUP) =>
            {
                let indexes = if let Some(key) = id.strip_prefix(CLOUD_GROUP_ROW_PREFIX) {
                    panel.cloud_group_issues(key)
                } else {
                    match id
                        .trim_start_matches(CLOUD_ISSUE_ROW_PREFIX)
                        .parse::<usize>()
                    {
                        Ok(index) => vec![index],
                        Err(_) => return Ok(()),
                    }
                };
                if !unignore_on_codacy(&mut panel, &indexes) {
                    return Ok(());
                }
            }
            ("local-group-by", ViewEvent::Selected(value)) => {
                panel.local_group_by = LocalGroupBy::from_value(value);
                panel.rebuild_rows();
            }
            (id, ViewEvent::Clicked | ViewEvent::Toggled(_))
                if id.starts_with(LOCAL_RULE_ROW_PREFIX) =>
            {
                let key = id.trim_start_matches(LOCAL_RULE_ROW_PREFIX).to_string();
                if !panel.collapsed_rules.remove(&key) {
                    panel.collapsed_rules.insert(key);
                }
                panel.rebuild_rows();
            }
            (id, ViewEvent::MenuChosen(entry))
                if id.starts_with(LOCAL_RULE_ROW_PREFIX) && entry == RESOLVE_GROUP =>
            {
                let Some((thread, keys)) = panel.local_rule_batch(id) else {
                    return Ok(());
                };
                match lathe::start_agent_thread(&thread.title, &thread.prompt) {
                    Ok(()) => {
                        panel.local_sent.extend(keys);
                        panel.rebuild_rows();
                    }
                    Err(error) => {
                        panel.notice = Some((
                            format!("Couldn't start an agent thread: {error}"),
                            Tone::Error,
                        ));
                    }
                }
            }
            (id, ViewEvent::MenuChosen(entry))
                if id.starts_with(LOCAL_RULE_ROW_PREFIX) && entry == FORGET_SENT =>
            {
                let key = id.trim_start_matches(LOCAL_RULE_ROW_PREFIX);
                let keys = panel
                    .local_rule_issues(key)
                    .into_iter()
                    .map(|(file_index, issue_index)| {
                        let file = &panel.files[file_index];
                        local_issue_key(file, &file.diagnostics[issue_index])
                    })
                    .collect::<Vec<_>>();
                for key in keys {
                    panel.local_sent.remove(&key);
                }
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

    fn cloud_issue(
        path: &str,
        line: u32,
        level: &str,
        category: &str,
        message: &str,
    ) -> cloud::Issue {
        cloud::Issue {
            id: format!("{path}:{line}"),
            file_path: path.to_string(),
            line,
            message: message.to_string(),
            level: level.to_string(),
            category: category.to_string(),
            tool: "Opengrep".to_string(),
            tool_uuid: "opengrep-uuid".to_string(),
            pattern: format!("{category}_rule"),
            line_text: Some(format!("// line {line}")),
        }
    }

    /// Grouped by file, as the Cloud view was before grouping by rule.
    fn cloud_panel() -> Panel {
        let mut panel = Panel::default();
        panel.cloud.group_by = GroupBy::File;
        panel.set_cloud_issues(
            "/work/lathe/".to_string(),
            cloud::Filters::default(),
            cloud::Issues {
                issues: vec![
                    cloud_issue(
                        "crates/b.rs",
                        30,
                        "High",
                        "Security",
                        "Detected 'unsafe' usage",
                    ),
                    cloud_issue(
                        "crates/a.rs",
                        12,
                        "Warning",
                        "Complexity",
                        "Function is too long",
                    ),
                    cloud_issue("crates/b.rs", 4, "Error", "ErrorProne", "Possible panic"),
                ],
                total: 3,
            },
        );
        panel
    }

    fn cloud_labels(panel: &Panel) -> Vec<String> {
        panel
            .cloud_rows(0, 100)
            .into_iter()
            .map(|row| row.label)
            .collect()
    }

    #[test]
    fn cloud_issues_group_by_file_in_line_order() {
        let panel = cloud_panel();
        assert_eq!(
            cloud_labels(&panel),
            vec![
                "crates/a.rs",
                "Function is too long",
                "crates/b.rs",
                "Possible panic",
                "Detected 'unsafe' usage"
            ]
        );
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(rows[2].detail.as_deref(), Some("2"));
        assert_eq!(
            rows[3].detail.as_deref(),
            Some("Error Prone · Opengrep · line 4")
        );
        assert_eq!(rows[3].icon.as_deref(), Some("x_circle"));
        assert_eq!(
            panel.cloud_issue_location(&rows[4].id),
            Some(("/work/lathe/crates/b.rs".to_string(), 30))
        );
        assert_eq!(panel.cloud_issue_location(&rows[0].id), None);
    }

    #[test]
    fn cloud_text_filter_and_collapse() {
        let mut panel = cloud_panel();
        panel.filter = "security".to_string();
        panel.rebuild_cloud_rows();
        assert_eq!(
            cloud_labels(&panel),
            vec!["crates/b.rs", "Detected 'unsafe' usage"]
        );

        panel.filter.clear();
        panel.toggle_cloud_group("crates/b.rs");
        assert_eq!(
            cloud_labels(&panel),
            vec!["crates/a.rs", "Function is too long", "crates/b.rs"]
        );
        // Collapsed files stay collapsed across a reload that still has them.
        let issues = panel.cloud.issues.clone();
        panel.set_cloud_issues(
            "/work/lathe".to_string(),
            cloud::Filters::default(),
            cloud::Issues { issues, total: 3 },
        );
        assert_eq!(cloud_labels(&panel).len(), 3);
    }

    #[test]
    fn resolve_threads_follow_the_row_and_the_text_filter() {
        let mut panel = cloud_panel();
        let rows = panel.cloud_rows(0, 100);
        let one = panel
            .cloud_thread(&rows[4].id, false)
            .expect("issue thread");
        assert_eq!(one.title, "Fix b.rs:30: Security_rule");
        assert!(
            one.prompt
                .contains("File: crates/b.rs (/work/lathe/crates/b.rs)"),
            "{}",
            one.prompt
        );
        assert!(one.prompt.contains("Code: `// line 30`"));

        let file = panel.cloud_thread(&rows[2].id, true).expect("file thread");
        assert_eq!(file.title, "Fix 2 Codacy issues in b.rs");
        assert!(file.prompt.find("1. Line 4").unwrap() < file.prompt.find("2. Line 30").unwrap());

        // Only the issues the filter shows.
        panel.filter = "panic".to_string();
        panel.rebuild_cloud_rows();
        let filtered = panel.cloud_thread("cloud-group:crates/b.rs", true).unwrap();
        assert_eq!(filtered.title, "Fix b.rs:4: ErrorProne_rule");

        let local = super::tests::panel();
        let local_rows = local.rows(0, 100);
        let local_thread = local.local_thread(&local_rows[1].id, false).unwrap();
        assert_eq!(local_thread.title, "Fix a.js:1: no-undef");
        assert!(
            local_thread
                .prompt
                .contains("Line 1, column 3: 'x' is not defined")
        );
        assert!(
            local_thread
                .prompt
                .contains("Severity: Error, tool: ESLint\n"),
            "{}",
            local_thread.prompt
        );
        let local_file = local.local_thread(&local_rows[0].id, true).unwrap();
        assert_eq!(local_file.title, "Fix 2 Codacy issues in a.js");
        assert!(
            local_rows[0]
                .menu
                .iter()
                .any(|entry| entry.id == RESOLVE_FILE)
        );
        assert!(
            local_rows[1]
                .menu
                .iter()
                .any(|entry| entry.id == RESOLVE_ISSUE)
        );
    }

    #[test]
    fn rules_group_collapsed_biggest_first_and_resolve_in_batches() {
        let mut panel = Panel::default();
        let unsafe_rule = |path: &str, line: u32| cloud::Issue {
            id: format!("{path}:{line}"),
            file_path: path.to_string(),
            line,
            message: "Detected 'unsafe' usage".to_string(),
            level: "High".to_string(),
            category: "Security".to_string(),
            tool: "Opengrep".to_string(),
            tool_uuid: "opengrep-uuid".to_string(),
            pattern: "Semgrep_rust.lang.security.unsafe-usage.unsafe-usage".to_string(),
            line_text: None,
        };
        let mut issues = vec![
            unsafe_rule("crates/b.rs", 9),
            unsafe_rule("crates/a.rs", 3),
            unsafe_rule("crates/a.rs", 1),
        ];
        issues.push(cloud_issue(
            "crates/c.rs",
            5,
            "Warning",
            "Complexity",
            "Too long",
        ));
        panel.set_cloud_issues(
            "/work/lathe".to_string(),
            cloud::Filters::default(),
            cloud::Issues { issues, total: 4 },
        );
        assert_eq!(panel.cloud.group_by, GroupBy::Rule, "rules are the default");
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            vec!["unsafe-usage", "Complexity_rule"],
            "collapsed, biggest first"
        );
        assert_eq!(rows[0].detail.as_deref(), Some("Opengrep · Security · 3"));
        assert_eq!(rows[0].menu[0].label, "Resolve All 3 with Agent…");

        // Expanded, a rule's issues go by file then line and say where.
        panel.toggle_cloud_group(&panel.cloud.issues[0].pattern.clone());
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(
            rows[1..4]
                .iter()
                .map(|row| row.detail.clone().unwrap())
                .collect::<Vec<_>>(),
            vec!["crates/a.rs:1", "crates/a.rs:3", "crates/b.rs:9"]
        );

        let (thread, keys) = panel.cloud_group_batch(&rows[0].id).expect("a batch");
        assert_eq!(thread.title, "Fix 3 unsafe-usage issues in 2 files");
        assert!(
            thread
                .prompt
                .contains("- crates/a.rs: 1, 3\n- crates/b.rs: 9"),
            "{}",
            thread.prompt
        );
        assert_eq!(keys.len(), 3);

        // Once sent, the group offers to forget, and nothing is left to send.
        panel.cloud.sent.extend(keys);
        panel.rebuild_cloud_rows();
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("Opengrep · Security · 3 · 3 sent to agents")
        );
        assert_eq!(
            rows[0]
                .menu
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![FORGET_SENT, IGNORE_GROUP]
        );
        assert!(rows[1].detail.as_deref().unwrap().ends_with(" · sent"));
        assert!(panel.cloud_group_batch(&rows[0].id).is_none());

        // Categories group the same way.
        panel.set_cloud_group_by(GroupBy::Category);
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(rows[0].label, "Security");
        assert_eq!(rows[1].label, "Complexity");
        let (category_thread, _) = panel.cloud_group_batch(&rows[1].id).expect("a batch");
        assert!(
            category_thread
                .prompt
                .starts_with("Fix the issues in Codacy's Complexity category")
        );
    }

    #[test]
    fn local_rules_group_and_resolve_in_batches() {
        let mut panel = panel();
        let mut extra = diagnostic(9, Severity::Error, "'y' is not defined", "no-undef");
        extra.source = Some("ESLint (Codacy)".to_string());
        let mut files = panel.files.clone();
        files.push(file("src/c.js", vec![extra]));
        panel.set_files(files);
        panel.local_group_by = LocalGroupBy::Rule;
        panel.rebuild_rows();
        let rows = panel.rows(0, 100);
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "no-undef",
                "'x' is not defined",
                "'y' is not defined",
                "no-console",
                "Unexpected console",
                "unused-import",
                "Unused import os"
            ],
            "biggest rule first, expanded"
        );
        assert_eq!(rows[0].detail.as_deref(), Some("ESLint · 2 files · 2"));
        assert_eq!(rows[1].detail.as_deref(), Some("src/a.js:1:3"));
        assert_eq!(rows[0].menu[0].label, "Resolve All 2 with Agent…");

        let (thread, keys) = panel.local_rule_batch(&rows[0].id).expect("a batch");
        assert_eq!(thread.title, "Fix 2 no-undef issues in 2 files");
        assert!(
            thread.prompt.contains("Project folder: /work/app"),
            "{}",
            thread.prompt
        );
        assert_eq!(keys.len(), 2);
        panel.local_sent.extend(keys);
        panel.rebuild_rows();
        let rows = panel.rows(0, 100);
        assert!(
            rows[0]
                .detail
                .as_deref()
                .unwrap()
                .ends_with("2 sent to agents")
        );
        assert_eq!(rows[0].menu.len(), 1, "only Forget is left");
        assert!(panel.local_rule_batch(&rows[0].id).is_none());

        panel.collapsed_rules.insert(split_key(&rows[0].id));
        panel.rebuild_rows();
        assert_eq!(panel.rows(0, 100)[1].label, "no-console", "collapsed");
    }

    fn split_key(row_id: &str) -> String {
        row_id.trim_start_matches(LOCAL_RULE_ROW_PREFIX).to_string()
    }

    #[test]
    fn cloud_rows_offer_ignoring_on_codacy() {
        let mut panel = cloud_panel();
        let rows = panel.cloud_rows(0, 100);
        assert!(rows[1].menu.iter().any(|entry| entry.id == IGNORE_ISSUE));
        assert_eq!(
            rows[2]
                .menu
                .iter()
                .find(|entry| entry.id == IGNORE_GROUP)
                .map(|entry| entry.label.as_str()),
            Some("Ignore All 2 on Codacy…")
        );
        panel.set_cloud_group_by(GroupBy::Rule);
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(
            rows[0]
                .menu
                .iter()
                .find(|entry| entry.id == IGNORE_GROUP)
                .map(|entry| entry.label.as_str()),
            Some("Ignore It on Codacy…")
        );
        let local = super::tests::panel();
        let local_rows = local.rows(0, 100);
        assert!(
            local_rows
                .iter()
                .all(|row| row.menu.iter().all(|entry| entry.id != IGNORE_ISSUE)),
            "local issues aren't on Codacy, so there's nothing to ignore there"
        );
    }

    #[test]
    fn ignored_issues_show_on_their_own_with_why() {
        let mut panel = cloud_panel();
        let mut ignored_issue = cloud_issue("crates/z.rs", 6, "Error", "ErrorProne", "Bad JSON");
        ignored_issue.id = "ignored-1".to_string();
        panel.set_cloud_ignored(
            vec![cloud::IgnoredIssue {
                issue: ignored_issue,
                reason: Some("FalsePositive".to_string()),
                ignored_by: Some("paterschris".to_string()),
                ignored_at: Some("2026-12-10T18:03:49.099Z".to_string()),
            }],
            1,
        );
        assert_eq!(cloud_labels(&panel).len(), 5, "the open list is unchanged");

        panel.cloud.show_ignored = true;
        panel.show_current_cloud_list();
        let rows = panel.cloud_rows(0, 100);
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            vec!["crates/z.rs", "Bad JSON"]
        );
        assert_eq!(
            rows[1].detail.as_deref(),
            Some(
                "Error Prone · Opengrep · line 6 · ignored as false positive by paterschris, 2026-12-10"
            )
        );
        assert_eq!(
            rows[1]
                .menu
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![UNIGNORE_ISSUE]
        );
        assert_eq!(
            rows[0]
                .menu
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![UNIGNORE_GROUP],
            "no resolving or ignoring what's already ignored"
        );
        assert_eq!(
            panel
                .show_options()
                .into_iter()
                .map(|(_, label)| label)
                .collect::<Vec<_>>(),
            vec!["Open (3)".to_string(), "Ignored (1)".to_string()]
        );
    }

    fn view_texts(panel: &Panel) -> Vec<String> {
        panel
            .view()
            .nodes
            .into_iter()
            .filter_map(|node| match node.kind {
                lathe_extension_api::NodeKind::Text(text) => Some(text.text),
                lathe_extension_api::NodeKind::Markdown(text) => Some(text),
                lathe_extension_api::NodeKind::ListItem(item) => Some(item.label),
                lathe_extension_api::NodeKind::Button(button) => Some(format!("[{}]", button.id)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn setup_checklist_walks_through_what_is_missing() {
        use setup::Step;
        let done = |text: &str| Step::Done(text.to_string());
        setup::set_for_test(vec![setup::folder_for_test(
            "/work/lathe",
            done("found at /Users/me/.cargo/bin/codacy-lsp"),
            done("found at /opt/homebrew/bin/codacy-cli"),
            Step::Needed("Codacy isn't set up in this folder yet".to_string()),
        )]);
        cloud::set_projects_for_test(vec![cloud::Project {
            root: "/work/lathe".to_string(),
            repository: cloud::Repository {
                provider: "gh",
                organization: "paterschris".to_string(),
                name: "lathe".to_string(),
            },
            token: None,
        }]);
        let mut panel = Panel::default();
        let texts = view_texts(&panel);
        assert!(
            texts.contains(&"Setup · 1 folder needs attention".to_string()),
            "{texts:#?}"
        );
        assert!(texts.contains(&"✓ Codacy CLI: found at /opt/homebrew/bin/codacy-cli".to_string()));
        assert!(
            texts.contains(&"! This folder: Codacy isn't set up in this folder yet".to_string())
        );
        assert!(texts.contains(&"[setup-run:/work/lathe]".to_string()));
        assert!(texts.contains(&"✓ Repository: paterschris/lathe on GitHub".to_string()));
        assert!(texts.contains(&"! Token: CODACY_ACCOUNT_TOKEN isn't set".to_string()));
        assert!(
            texts
                .iter()
                .any(|text| text.contains("export CODACY_ACCOUNT_TOKEN=<the token>")),
            "token instructions"
        );
        assert!(
            !texts.iter().any(|text| text.starts_with("[setup-check:")),
            "no access check without a token"
        );

        // Ready: the checklist folds into one line, and opens on request.
        setup::set_for_test(vec![setup::folder_for_test(
            "/work/lathe",
            done("found"),
            done("found"),
            done(".codacy/codacy.yaml is set up"),
        )]);
        let texts = view_texts(&panel);
        assert!(texts.contains(&"Setup · ready".to_string()));
        assert!(
            !texts.iter().any(|text| text.starts_with("✓ Codacy CLI")),
            "folded"
        );
        panel.setup_expanded = Some(true);
        let texts = view_texts(&panel);
        assert!(texts.contains(&"✓ This folder: .codacy/codacy.yaml is set up".to_string()));
        assert!(!texts.contains(&"[setup-run:/work/lathe]".to_string()));

        // Before any folder is known.
        setup::set_for_test(Vec::new());
        panel.setup_expanded = None;
        let texts = view_texts(&panel);
        assert!(texts.contains(&"Setup · waiting for a file to analyze".to_string()));
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("Open a file Codacy analyzes"))
        );
        cloud::set_projects_for_test(Vec::new());
    }

    fn project(root: &str, name: &str) -> cloud::Project {
        cloud::Project {
            root: root.to_string(),
            repository: cloud::Repository {
                provider: "gh",
                organization: "paterschris".to_string(),
                name: name.to_string(),
            },
            token: Some("token".to_string()),
        }
    }

    #[test]
    fn only_the_active_windows_folders_show() {
        use setup::Step;
        let done = |text: &str| Step::Done(text.to_string());
        setup::set_for_test(vec![
            setup::folder_for_test("/work/lathe", done("found"), done("found"), done("set up")),
            setup::folder_for_test(
                "/work/app",
                done("found"),
                done("found"),
                Step::Needed("Codacy isn't set up in this folder yet".to_string()),
            ),
        ]);
        cloud::set_projects_for_test(vec![
            project("/work/lathe", "lathe"),
            project("/work/app", "app"),
        ]);
        setup::set_window_folders(vec!["/work/app/".to_string()]);
        let panel = Panel::default();
        let texts = view_texts(&panel);
        assert!(
            texts.contains(&"Setup · 1 folder needs attention".to_string()),
            "{texts:#?}"
        );
        assert!(texts.contains(&"✓ Repository: paterschris/app on GitHub".to_string()));
        assert!(
            !texts.iter().any(|text| text.contains("lathe")),
            "another window's folder: {texts:#?}"
        );

        // A window folder Codacy hasn't started in still gets its steps.
        setup::set_window_folders(vec!["/work/new".to_string()]);
        let texts = view_texts(&panel);
        assert!(texts.contains(&"Setup · 1 folder needs attention".to_string()));
        assert!(
            texts.contains(
                &"· Language server: starts when you open a file it analyzes".to_string()
            )
        );

        // Local issues are only the window's, by folder, not by name prefix.
        setup::set_window_folders(vec!["/work/ap".to_string()]);
        let mut panel = Panel::default();
        panel.set_files(vec![file("a.rs", Vec::new())]);
        assert!(panel.files.is_empty());
        setup::set_window_folders(vec!["/work/app".to_string()]);
        panel.set_files(vec![file("a.rs", Vec::new())]);
        assert_eq!(panel.files.len(), 1);

        // Without a known window, everything shows, as before.
        setup::set_window_folders(Vec::new());
        assert_eq!(cloud::projects().len(), 2);
        cloud::set_projects_for_test(Vec::new());
        setup::set_for_test(Vec::new());
    }

    #[test]
    fn switching_windows_keeps_each_projects_cloud_issues() {
        let mut panel = Panel::default();
        panel.cloud.group_by = GroupBy::Category;
        panel.cloud.loaded = Some(("/work/lathe".to_string(), cloud::Filters::default()));
        panel.cloud.open = vec![cloud_issue("a.rs", 1, "Error", "Security", "lathe's")];
        panel.cloud.issues = panel.cloud.open.clone();

        assert!(!panel.switch_cloud_project("/work/app"), "never loaded");
        assert!(panel.cloud.issues.is_empty());
        assert_eq!(panel.cloud.group_by, GroupBy::Category, "kept the grouping");
        let texts = {
            cloud::set_projects_for_test(vec![project("/work/app", "app")]);
            panel.mode = Mode::Cloud;
            view_texts(&panel)
        };
        assert!(texts.contains(&"[cloud-load]".to_string()), "{texts:#?}");
        panel.cloud.loaded = Some(("/work/app".to_string(), cloud::Filters::default()));

        assert!(panel.switch_cloud_project("/work/lathe"));
        assert_eq!(panel.cloud.issues.len(), 1);
        assert_eq!(panel.cloud.issues[0].message, "lathe's");
        assert!(panel.switch_cloud_project("/work/app"));
        assert!(panel.cloud.issues.is_empty());
        cloud::set_projects_for_test(Vec::new());
    }

    #[test]
    fn filter_options_carry_codacys_counts() {
        let mut panel = Panel::default();
        panel.cloud.summary = Some(cloud::Summary {
            levels: vec![("Error".to_string(), 570), ("High".to_string(), 1057)],
            categories: vec![("BestPractice".to_string(), 186)],
            ..cloud::Summary::default()
        });
        assert_eq!(
            panel.level_options(),
            vec![
                (ALL.to_string(), "All levels (1627)".to_string()),
                ("Error".to_string(), "Error (570)".to_string()),
                ("High".to_string(), "High (1057)".to_string()),
            ]
        );
        assert_eq!(
            panel.category_options()[1],
            (
                "BestPractice".to_string(),
                "Best Practice (186)".to_string()
            )
        );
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

    fn pull_request(number: u32, title: &str, branch: &str) -> cloud::PullRequest {
        cloud::PullRequest {
            number,
            title: title.to_string(),
            author: "coledeb".to_string(),
            status: "Open".to_string(),
            updated: "2026-12-21T15:16:45Z".to_string(),
            url: format!("https://github.com/paterschris/lathe/pull/{number}"),
            head_commit: Some("1d7e32672214206b00b0b51fd8a8a0a51104915c".to_string()),
            origin_branch: Some(branch.to_string()),
            target_branch: Some("main".to_string()),
            up_to_standards: Some(true),
            new_issues: Some(0),
            fixed_issues: Some(0),
            ..Default::default()
        }
    }

    fn pull_request_panel() -> Panel {
        setup::set_window_folders(Vec::new());
        cloud::set_projects_for_test(vec![project("/work/lathe", "lathe")]);
        let mut panel = Panel {
            mode: Mode::PullRequests,
            ..Panel::default()
        };
        let failing = cloud::PullRequest {
            up_to_standards: Some(false),
            new_issues: Some(2),
            delta_complexity: Some(91),
            failed_gates: vec!["New issues: at most 0 allowed".to_string()],
            ..pull_request(67, "Suggest edits away from the cursor", "edit-prediction")
        };
        pull_requests::set_for_test(
            &mut panel,
            "/work/lathe",
            vec![
                pull_request(66, "Release v1.32.0", "release/v1.32.0"),
                failing,
            ],
            Some("edit-prediction"),
        );
        panel
    }

    fn pull_request_row_labels(panel: &Panel) -> Vec<String> {
        panel
            .pull_request_rows(0, 100)
            .into_iter()
            .map(|row| row.label)
            .collect()
    }

    #[test]
    fn pull_requests_wait_to_be_loaded() {
        setup::set_window_folders(Vec::new());
        cloud::set_projects_for_test(vec![project("/work/lathe", "lathe")]);
        let panel = Panel {
            mode: Mode::PullRequests,
            ..Panel::default()
        };
        let texts = view_texts(&panel);
        assert!(texts.contains(&"[pr-load]".to_string()), "{texts:#?}");

        let mut without_token = project("/work/lathe", "lathe");
        without_token.token = None;
        cloud::set_projects_for_test(vec![without_token]);
        let texts = view_texts(&panel);
        assert!(
            texts.iter().any(|text| text
                .contains("'s pull requests on Codacy Cloud, set `CODACY_ACCOUNT_TOKEN`")),
            "{texts:#?}"
        );
        cloud::set_projects_for_test(Vec::new());
    }

    #[test]
    fn the_current_branchs_pull_request_comes_first_with_its_gates() {
        let panel = pull_request_panel();
        assert_eq!(
            pull_request_row_labels(&panel),
            vec![
                "#67 Suggest edits away from the cursor",
                "#66 Release v1.32.0"
            ]
        );
        let rows = panel.pull_request_rows(0, 100);
        assert_eq!(rows[0].icon.as_deref(), Some("x_circle:error"));
        assert_eq!(rows[0].detail.as_deref(), Some("2 new · this branch"));
        assert!(rows[0].selected, "the current branch's is selected");
        assert_eq!(rows[0].menu[0].id, pull_requests::REANALYZE);
        assert_eq!(rows[1].icon.as_deref(), Some("check:success"));
        assert_eq!(rows[1].disclosure, Disclosure::Collapsed);

        let texts = view_texts(&panel);
        for expected in [
            "#67 Suggest edits away from the cursor",
            "coledeb · edit-prediction → main · checked out here · updated 2026-12-21",
            "Not up to standards at 1d7e326",
            "✗ New issues: at most 0 allowed",
            "2 new issues · 0 fixed · complexity +91",
            "[Open in Codacy](https://app.codacy.com/gh/paterschris/lathe/pull-requests/67/issues) \
             · [Open on GitHub](https://github.com/paterschris/lathe/pull/67)",
            "[pr-reanalyze]",
        ] {
            assert!(
                texts.contains(&expected.to_string()),
                "{expected}: {texts:#?}"
            );
        }
        assert_eq!(panel.selected_pull_request(), Some(67));
        cloud::set_projects_for_test(Vec::new());
    }

    #[test]
    fn clicking_a_pull_request_shows_the_issues_it_adds() {
        let mut panel = pull_request_panel();
        // Not selected yet: the first click selects it and opens it.
        assert!(panel.click_pull_request(66), "its issues need loading");
        assert_eq!(panel.selected_pull_request(), Some(66));
        assert_eq!(
            pull_request_row_labels(&panel),
            vec![
                "#67 Suggest edits away from the cursor",
                "#66 Release v1.32.0",
                "Loading the issues it adds…",
            ]
        );
        pull_requests::set_issues_for_test(
            &mut panel,
            "/work/lathe",
            66,
            Ok(cloud::PullRequestIssues {
                analyzed: true,
                issues: vec![
                    cloud_issue("src/b.rs", 9, "Warning", "Complexity", "Too complex"),
                    cloud_issue("src/a.rs", 4, "Error", "Security", "Unsafe"),
                ],
                total: 5,
            }),
        );
        let rows = panel.pull_request_rows(0, 100);
        let labels = rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            vec![
                "#67 Suggest edits away from the cursor",
                "#66 Release v1.32.0",
                "Unsafe",
                "Too complex",
                "Showing the first 2 of 5. The rest are on Codacy.",
            ]
        );
        assert_eq!(rows[2].detail.as_deref(), Some("src/a.rs:4"));
        assert_eq!(
            rows[2]
                .menu
                .iter()
                .map(|entry| entry.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Resolve with Agent…",
                "Ignore Issue on Codacy…",
                "Disable Pattern on Codacy…",
                "View in Pull Request",
                "View File",
                "Ignore File on Codacy…",
            ]
        );
        assert_eq!(
            panel.pull_request_issue_location(&rows[2].id),
            Some(("/work/lathe/src/a.rs".to_string(), 4))
        );
        // #66 isn't checked out: the local file may not match, and an agent
        // would edit the wrong branch.
        let notice = panel.not_checked_out_notice(&rows[2].id).expect("a notice");
        assert!(notice.contains("Check out `release/v1.32.0`"), "{notice}");
        let refused = panel
            .pull_request_issue_thread(&rows[2].id)
            .expect("an answer")
            .err()
            .expect("refused");
        assert!(
            refused.contains("Check out release/v1.32.0 first"),
            "{refused}"
        );
        assert!(rows[4].disabled);

        // #67 is: its issues open as they are and go to an agent.
        pull_requests::set_issues_for_test(
            &mut panel,
            "/work/lathe",
            67,
            Ok(cloud::PullRequestIssues {
                analyzed: true,
                issues: vec![cloud_issue("src/c.rs", 2, "Error", "Security", "Leak")],
                total: 1,
            }),
        );
        assert!(!panel.toggle_pull_request(67), "already loaded");
        let current = "pr-issue:67:0";
        assert_eq!(panel.not_checked_out_notice(current), None);
        let thread = panel
            .pull_request_issue_thread(current)
            .expect("an answer")
            .expect("a thread");
        assert!(thread.prompt.contains("src/c.rs"), "{}", thread.prompt);
        assert!(thread.prompt.contains("1d7e326"), "{}", thread.prompt);
        assert!(!panel.toggle_pull_request(67), "closing it");

        // A second click on the selected one closes it, with nothing to load.
        assert!(!panel.click_pull_request(66));
        assert_eq!(pull_request_row_labels(&panel).len(), 2);
        // Reopening reuses what was loaded.
        assert!(!panel.toggle_pull_request(66));
        assert_eq!(pull_request_row_labels(&panel).len(), 5);

        // The filter matches numbers, titles, authors and branches.
        panel.filter = "release/".to_string();
        panel.rebuild_pull_request_rows();
        assert_eq!(pull_request_row_labels(&panel)[0], "#66 Release v1.32.0");
        panel.filter = "#67".to_string();
        panel.rebuild_pull_request_rows();
        assert_eq!(
            pull_request_row_labels(&panel),
            vec!["#67 Suggest edits away from the cursor"]
        );
        cloud::set_projects_for_test(Vec::new());
    }

    #[test]
    fn a_pull_request_codacy_has_not_analyzed_says_so() {
        let mut panel = pull_request_panel();
        assert!(panel.toggle_pull_request(67));
        pull_requests::set_issues_for_test(
            &mut panel,
            "/work/lathe",
            67,
            Ok(cloud::PullRequestIssues::default()),
        );
        assert_eq!(
            pull_request_row_labels(&panel)[1],
            "Codacy hasn't analyzed its latest commit yet."
        );
        pull_requests::set_issues_for_test(
            &mut panel,
            "/work/lathe",
            67,
            Err("Codacy is rate limiting requests.".to_string()),
        );
        assert_eq!(
            pull_request_row_labels(&panel)[1],
            "Codacy is rate limiting requests."
        );
        cloud::set_projects_for_test(Vec::new());
    }
}
