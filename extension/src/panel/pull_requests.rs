//! The Codacy panel's Pull Requests view: the repository's pull requests,
//! whether each passes Codacy's quality gates, the issues each adds, and a
//! way to have Codacy analyze one again.

use super::{
    IGNORE_ISSUE, Panel, RESOLVE_ISSUE, ask_ignore_reason, ignore_reason_label, level_icon, plural,
    redraw, redraw_with_progress, spaced_category,
};
use crate::{agent, cloud};
use lathe_extension_api::{
    self as lathe, Disclosure, ListItemNode, MenuEntry, TextStyle, Tone, ViewBuilder,
};
use std::collections::{BTreeMap, HashSet};

pub(super) const PULL_REQUEST_LIST_ID: &str = "pull-requests";
pub(super) const PULL_REQUEST_ROW_PREFIX: &str = "pr:";
pub(super) const PULL_REQUEST_ISSUE_ROW_PREFIX: &str = "pr-issue:";
/// The Reanalyze button's id, and the pull request menu entry's.
pub(super) const REANALYZE: &str = "pr-reanalyze";
const DISABLE_PATTERN: &str = "disable-pattern";
const VIEW_FILE: &str = "view-file";
const VIEW_IN_PULL_REQUEST: &str = "view-in-pull-request";
const IGNORE_FILE: &str = "ignore-file";
const IGNORED_FROM_LATHE: &str = "Ignored from the Codacy panel in Lathe";

/// A pull request issue's menu: what Codacy's own pull request page offers
/// for an issue, and resolving it with an agent.
fn pull_request_issue_menu() -> Vec<MenuEntry> {
    [
        (RESOLVE_ISSUE, "Resolve with Agent…"),
        (IGNORE_ISSUE, "Ignore Issue on Codacy…"),
        (DISABLE_PATTERN, "Disable Pattern on Codacy…"),
        (VIEW_IN_PULL_REQUEST, "View in Pull Request"),
        (VIEW_FILE, "View File"),
        (IGNORE_FILE, "Ignore File on Codacy…"),
    ]
    .into_iter()
    .map(|(id, label)| MenuEntry {
        id: id.to_string(),
        label: label.to_string(),
    })
    .collect()
}

const STATE_OPTIONS: [(&str, &str); 2] = [("open", "Open"), ("merged", "Merged")];

/// A visible row of the Pull Requests view: a pull request by its index,
/// one of its new issues as (number, index), or a line about its issues
/// as (number, text).
#[derive(Clone, PartialEq, Eq, Debug)]
enum PullRequestRow {
    PullRequest(usize),
    Issue(u32, usize),
    Note(u32, String),
}

/// One project's pull requests. The panel keeps one per project folder, so
/// switching windows shows each window's without asking Codacy again.
#[derive(Default)]
pub(super) struct PullRequestsState {
    /// Which pull requests the user asked for.
    pub(super) wanted: cloud::PullRequestState,
    pull_requests: Vec<cloud::PullRequest>,
    /// How many Codacy has, which can be more than were listed.
    total: u64,
    /// Which pull requests `pull_requests` holds, once loaded.
    loaded: Option<cloud::PullRequestState>,
    error: Option<String>,
    current_branch: Option<String>,
    /// The pull request whose details show above the list.
    selected: Option<u32>,
    expanded: HashSet<u32>,
    /// The issues each pull request adds, loaded when it's first expanded.
    issues: BTreeMap<u32, Result<cloud::PullRequestIssues, String>>,
    rows: Vec<PullRequestRow>,
    /// Why the Merged list may also hold pull requests closed without
    /// merging, when the Git host couldn't say which were merged.
    merged_note: Option<String>,
}

impl PullRequestsState {
    fn find(&self, number: u32) -> Option<&cloud::PullRequest> {
        self.pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
    }

    fn is_current_branch(&self, pull_request: &cloud::PullRequest) -> bool {
        self.current_branch.is_some() && pull_request.origin_branch == self.current_branch
    }

    /// Takes in a fresh list. The current branch's pull request goes first
    /// and is selected if nothing else is.
    fn set_pull_requests(
        &mut self,
        mut pull_requests: Vec<cloud::PullRequest>,
        total: u64,
        current_branch: Option<String>,
    ) {
        self.current_branch = current_branch;
        if let Some(position) = pull_requests
            .iter()
            .position(|pull_request| self.is_current_branch(pull_request))
        {
            let current = pull_requests.remove(position);
            pull_requests.insert(0, current);
        }
        let present = pull_requests
            .iter()
            .map(|pull_request| pull_request.number)
            .collect::<HashSet<_>>();
        self.expanded.retain(|number| present.contains(number));
        self.issues.clear();
        if self
            .selected
            .is_none_or(|number| !present.contains(&number))
        {
            self.selected = pull_requests
                .first()
                .filter(|pull_request| self.is_current_branch(pull_request))
                .map(|pull_request| pull_request.number);
        }
        self.pull_requests = pull_requests;
        self.total = total;
        self.loaded = Some(self.wanted);
        self.error = None;
    }
}

/// "#67", the title, the author or a branch contains `filter`.
fn pull_request_matches(pull_request: &cloud::PullRequest, filter: &str) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty()
        || [
            Some(format!("#{}", pull_request.number)),
            Some(pull_request.title.clone()),
            Some(pull_request.author.clone()),
            pull_request.origin_branch.clone(),
        ]
        .into_iter()
        .flatten()
        .any(|text| text.to_lowercase().contains(&filter))
}

/// The icon for a pull request's standing with Codacy, colored to match.
fn status_icon(pull_request: &cloud::PullRequest) -> &'static str {
    if pull_request.analyzing {
        "arrow_circle:accent"
    } else if pull_request.not_analyzable.is_some() {
        "dash"
    } else {
        match pull_request.up_to_standards {
            Some(true) => "check:success",
            Some(false) => "x_circle:error",
            None => "circle",
        }
    }
}

/// A pull request's standing with Codacy in a few words, and its color.
fn status_text(pull_request: &cloud::PullRequest) -> (String, Tone) {
    if pull_request.analyzing {
        return ("Codacy is analyzing it".to_string(), Tone::Accent);
    }
    if let Some(reason) = &pull_request.not_analyzable {
        return (format!("Codacy can't analyze it: {reason}"), Tone::Warning);
    }
    match pull_request.up_to_standards {
        Some(true) => ("Up to standards".to_string(), Tone::Success),
        Some(false) => ("Not up to standards".to_string(), Tone::Error),
        None => ("Not analyzed yet".to_string(), Tone::Neutral),
    }
}

/// "3 new issues · 0 fixed · complexity +91 · duplication +31".
fn metrics(pull_request: &cloud::PullRequest) -> Option<String> {
    let signed = |value: i64| {
        if value > 0 {
            format!("+{value}")
        } else {
            value.to_string()
        }
    };
    let parts = [
        pull_request
            .new_issues
            .map(|count| plural(count as usize, "new issue")),
        pull_request
            .fixed_issues
            .map(|count| format!("{count} fixed")),
        pull_request
            .delta_complexity
            .map(|delta| format!("complexity {}", signed(delta))),
        pull_request
            .delta_clones
            .map(|delta| format!("duplication {}", signed(delta))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The number of the pull request row `row_id`.
pub(super) fn pull_request_number(row_id: &str) -> Option<u32> {
    row_id.strip_prefix(PULL_REQUEST_ROW_PREFIX)?.parse().ok()
}

fn short_commit(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

impl Panel {
    /// The current project's pull requests, if any were asked for.
    fn pull_requests_here(&self) -> Option<(cloud::Project, &PullRequestsState)> {
        let project = self.cloud_project(&cloud::projects())?;
        let state = self.pull_requests.get(&project.root)?;
        Some((project, state))
    }

    pub(super) fn selected_pull_request(&self) -> Option<u32> {
        self.pull_requests_here()?.1.selected
    }

    pub(super) fn rebuild_pull_request_rows(&mut self) {
        let Some(project) = self.cloud_project(&cloud::projects()) else {
            return;
        };
        let filter = self.filter.clone();
        let Some(state) = self.pull_requests.get_mut(&project.root) else {
            return;
        };
        let mut rows = Vec::new();
        for (index, pull_request) in state.pull_requests.iter().enumerate() {
            if !pull_request_matches(pull_request, &filter) {
                continue;
            }
            rows.push(PullRequestRow::PullRequest(index));
            let number = pull_request.number;
            if !state.expanded.contains(&number) {
                continue;
            }
            match state.issues.get(&number) {
                None => rows.push(PullRequestRow::Note(
                    number,
                    "Loading the issues it adds…".to_string(),
                )),
                Some(Err(error)) => rows.push(PullRequestRow::Note(number, error.clone())),
                Some(Ok(loaded)) if !loaded.analyzed => rows.push(PullRequestRow::Note(
                    number,
                    "Codacy hasn't analyzed its latest commit yet.".to_string(),
                )),
                Some(Ok(loaded)) if loaded.issues.is_empty() => rows.push(PullRequestRow::Note(
                    number,
                    "It adds no issues.".to_string(),
                )),
                Some(Ok(loaded)) => {
                    let mut order = (0..loaded.issues.len()).collect::<Vec<_>>();
                    order.sort_by(|&a, &b| {
                        let (a, b) = (&loaded.issues[a], &loaded.issues[b]);
                        (&a.file_path, a.line).cmp(&(&b.file_path, b.line))
                    });
                    rows.extend(
                        order
                            .into_iter()
                            .map(|index| PullRequestRow::Issue(number, index)),
                    );
                    if loaded.total > loaded.issues.len() as u64 {
                        rows.push(PullRequestRow::Note(
                            number,
                            format!(
                                "Showing the first {} of {}. The rest are on Codacy.",
                                loaded.issues.len(),
                                loaded.total
                            ),
                        ));
                    }
                }
            }
        }
        state.rows = rows;
        self.revision = self.revision.wrapping_add(1);
    }

    /// `progress` replaces the list while pull requests load.
    pub(super) fn pull_requests_view(
        &self,
        view: &mut ViewBuilder,
        progress: Option<(&str, Option<f32>)>,
    ) {
        let Some(project) = self.cloud_preamble(view, "pull requests") else {
            return;
        };
        let repository = &project.repository;
        let state = self.pull_requests.get(&project.root);
        let wanted = state.map(|state| state.wanted).unwrap_or_default();
        if progress.is_none()
            && state.is_none_or(|state| state.loaded.is_none() && state.error.is_none())
        {
            view.text(
                &format!(
                    "{}'s pull requests haven't loaded yet.",
                    repository.display_name()
                ),
                TextStyle::Muted,
            );
            view.button("pr-load", "Load Pull Requests", Some("download"));
            return;
        }
        view.text(&repository.display_name(), TextStyle::Body);
        view.text_input(
            "filter",
            &self.filter,
            Some("Filter by number, title, author or branch"),
        );
        view.select(
            "pr-state",
            &STATE_OPTIONS,
            Some(match wanted {
                cloud::PullRequestState::Open => "open",
                cloud::PullRequestState::Merged => "merged",
            }),
        );
        if let Some((label, fraction)) = progress {
            view.progress(fraction, Some(label));
            return;
        }
        let Some(state) = state else {
            return;
        };
        if let Some(error) = &state.error {
            view.toned_text(error, TextStyle::Body, Tone::Error);
        }
        if let Some((notice, tone)) = &self.notice {
            view.toned_text(notice, TextStyle::Body, *tone);
        }
        if state.loaded.is_none() {
            return;
        }
        if wanted == cloud::PullRequestState::Merged
            && let Some(note) = &state.merged_note
        {
            view.text(note, TextStyle::Muted);
        }
        if let Some(pull_request) = state.selected.and_then(|number| state.find(number)) {
            self.pull_request_details(view, &project, state, pull_request);
        }
        let listed = state.pull_requests.len() as u64;
        if state.total > listed {
            view.toned_text(
                &format!(
                    "Showing the newest {listed} of {} pull requests.",
                    state.total
                ),
                TextStyle::Body,
                Tone::Warning,
            );
        }
        if state.rows.is_empty() {
            let message = match (state.pull_requests.is_empty(), wanted) {
                (true, cloud::PullRequestState::Open) => {
                    "Codacy has no open pull requests for this repository."
                }
                (true, cloud::PullRequestState::Merged) => {
                    "Codacy has no merged pull requests for this repository."
                }
                (false, _) => "No pull requests match the filter.",
            };
            view.text(message, TextStyle::Muted);
            return;
        }
        if state.selected.is_none() {
            view.text(
                "Click a pull request for its quality gates and the issues it adds. \
                 Right-click one to have Codacy analyze it again.",
                TextStyle::Muted,
            );
        }
        view.virtual_list(PULL_REQUEST_LIST_ID, state.rows.len() as u32, self.revision);
    }

    fn pull_request_details(
        &self,
        view: &mut ViewBuilder,
        project: &cloud::Project,
        state: &PullRequestsState,
        pull_request: &cloud::PullRequest,
    ) {
        view.divider();
        view.text(
            &format!("#{} {}", pull_request.number, pull_request.title),
            TextStyle::Heading,
        );
        let mut byline = Vec::new();
        if !pull_request.author.is_empty() {
            byline.push(pull_request.author.clone());
        }
        match (&pull_request.origin_branch, &pull_request.target_branch) {
            (Some(origin), Some(target)) => byline.push(format!("{origin} → {target}")),
            (Some(origin), None) => byline.push(origin.clone()),
            _ => {}
        }
        if state.is_current_branch(pull_request) {
            byline.push("checked out here".to_string());
        }
        if let Some(date) = pull_request.updated.get(..10) {
            byline.push(format!("updated {date}"));
        }
        if !byline.is_empty() {
            view.text(&byline.join(" · "), TextStyle::Muted);
        }
        let (status, tone) = status_text(pull_request);
        let status = match &pull_request.head_commit {
            Some(sha) if !pull_request.analyzing => {
                format!("{status} at {}", short_commit(sha))
            }
            _ => status,
        };
        view.toned_text(&status, TextStyle::Body, tone);
        for gate in &pull_request.failed_gates {
            view.toned_text(&format!("✗ {gate}"), TextStyle::Body, Tone::Error);
        }
        if let Some(metrics) = metrics(pull_request) {
            view.text(&metrics, TextStyle::Muted);
        }
        let mut links = vec![format!(
            "[Open in Codacy]({})",
            project.repository.pull_request_web_url(pull_request.number)
        )];
        if !pull_request.url.is_empty() {
            links.push(format!(
                "[Open on {}]({})",
                cloud::provider_name(project.repository.provider),
                pull_request.url
            ));
        }
        view.markdown(&links.join(" · "));
        if pull_request.head_commit.is_some() {
            view.button(REANALYZE, "Reanalyze", Some("rotate_cw"));
        }
        view.divider();
    }

    pub(super) fn pull_request_rows(&self, start: u32, count: u32) -> Vec<ListItemNode> {
        let Some((_, state)) = self.pull_requests_here() else {
            return Vec::new();
        };
        let start = start as usize;
        let end = start.saturating_add(count as usize).min(state.rows.len());
        state
            .rows
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| pull_request_row_node(state, row))
            .collect()
    }

    fn pull_request_issue(
        &self,
        row_id: &str,
    ) -> Option<(cloud::Project, &cloud::PullRequest, &cloud::Issue)> {
        let (number, index) = row_id
            .strip_prefix(PULL_REQUEST_ISSUE_ROW_PREFIX)?
            .split_once(':')?;
        let number = number.parse::<u32>().ok()?;
        let index = index.parse::<usize>().ok()?;
        let (project, state) = self.pull_requests_here()?;
        let pull_request = state.find(number)?;
        let issue = state
            .issues
            .get(&number)?
            .as_ref()
            .ok()?
            .issues
            .get(index)?;
        Some((project, pull_request, issue))
    }

    /// The (absolute path, line) a pull request's issue row points at.
    pub(super) fn pull_request_issue_location(&self, row_id: &str) -> Option<(String, u32)> {
        let (project, _, issue) = self.pull_request_issue(row_id)?;
        Some((
            format!("{}/{}", project.root.trim_end_matches('/'), issue.file_path),
            issue.line,
        ))
    }

    /// Why the local copy of an issue's file may not match the pull request,
    /// when its branch isn't the one checked out.
    pub(super) fn not_checked_out_notice(&self, row_id: &str) -> Option<String> {
        let (_, state) = self.pull_requests_here()?;
        let (_, pull_request, _) = self.pull_request_issue(row_id)?;
        if state.is_current_branch(pull_request) {
            return None;
        }
        let branch = pull_request
            .origin_branch
            .as_deref()
            .map_or_else(|| "its branch".to_string(), |branch| format!("`{branch}`"));
        Some(format!(
            "#{} isn't checked out here, so this file is your branch's version and Codacy's \
             line may point somewhere else. Check out {branch} to see it as the pull request \
             has it.",
            pull_request.number
        ))
    }

    /// The agent thread that resolves a pull request's issue, or why there
    /// isn't one: an agent edits the files on disk, so the pull request's
    /// branch has to be the one checked out.
    pub(super) fn pull_request_issue_thread(
        &self,
        row_id: &str,
    ) -> Option<Result<agent::Thread, String>> {
        let (project, pull_request, issue) = self.pull_request_issue(row_id)?;
        let (_, state) = self.pull_requests_here()?;
        if !state.is_current_branch(pull_request) {
            let branch = pull_request
                .origin_branch
                .as_deref()
                .unwrap_or("the pull request's branch");
            return Some(Err(format!(
                "An agent would edit the files checked out here, which aren't #{}'s. Check out \
                 {branch} first, then resolve it.",
                pull_request.number
            )));
        }
        let source = agent::Source::Cloud {
            repository: project.repository.display_name(),
            commit: pull_request.head_commit.clone(),
            branch: pull_request.origin_branch.clone(),
        };
        agent::thread(&project.root, &source, &[self.cloud_issue_context(issue)]).map(Ok)
    }

    /// Drops issue `index` of pull request `number` once it's ignored on
    /// Codacy, and counts one fewer new issue.
    fn forget_pull_request_issue(&mut self, root: &str, number: u32, index: usize) {
        let Some(state) = self.pull_requests.get_mut(root) else {
            return;
        };
        if let Some(Ok(loaded)) = state.issues.get_mut(&number)
            && index < loaded.issues.len()
        {
            loaded.issues.remove(index);
            loaded.total = loaded.total.saturating_sub(1);
        }
        if let Some(pull_request) = state
            .pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
        {
            pull_request.new_issues = pull_request.new_issues.map(|count| count.saturating_sub(1));
        }
        self.rebuild_pull_request_rows();
    }

    /// Selects a pull request, or opens and closes its issues if it's
    /// already selected. Returns whether its issues need loading.
    pub(super) fn click_pull_request(&mut self, number: u32) -> bool {
        let Some(project) = self.cloud_project(&cloud::projects()) else {
            return false;
        };
        let Some(state) = self.pull_requests.get_mut(&project.root) else {
            return false;
        };
        if state.selected == Some(number) {
            return self.toggle_pull_request(number);
        }
        state.selected = Some(number);
        if state.expanded.contains(&number) {
            self.rebuild_pull_request_rows();
            false
        } else {
            self.toggle_pull_request(number)
        }
    }

    /// Opens or closes a pull request's issues. Returns whether they need
    /// loading.
    pub(super) fn toggle_pull_request(&mut self, number: u32) -> bool {
        let Some(project) = self.cloud_project(&cloud::projects()) else {
            return false;
        };
        let Some(state) = self.pull_requests.get_mut(&project.root) else {
            return false;
        };
        let needs_issues = if state.expanded.remove(&number) {
            false
        } else {
            state.expanded.insert(number);
            !state.issues.contains_key(&number)
        };
        self.rebuild_pull_request_rows();
        needs_issues
    }
}

fn pull_request_row_node(state: &PullRequestsState, row: &PullRequestRow) -> Option<ListItemNode> {
    match row {
        PullRequestRow::PullRequest(index) => {
            let pull_request = state.pull_requests.get(*index)?;
            let mut detail = match (pull_request.analyzing, pull_request.new_issues) {
                (true, _) => "analyzing".to_string(),
                (false, Some(count)) => format!("{count} new"),
                (false, None) if pull_request.not_analyzable.is_some() => {
                    "can't analyze".to_string()
                }
                (false, None) => "not analyzed".to_string(),
            };
            if state.is_current_branch(pull_request) {
                detail.push_str(" · this branch");
            }
            let (status, _) = status_text(pull_request);
            let mut tooltip = vec![
                format!("#{} {}", pull_request.number, pull_request.title),
                status,
            ];
            tooltip.extend(
                pull_request
                    .failed_gates
                    .iter()
                    .map(|gate| format!("✗ {gate}")),
            );
            tooltip.extend(metrics(pull_request));
            Some(ListItemNode {
                id: format!("{PULL_REQUEST_ROW_PREFIX}{}", pull_request.number),
                label: format!("#{} {}", pull_request.number, pull_request.title),
                detail: Some(detail),
                icon: Some(status_icon(pull_request).to_string()),
                tooltip: Some(tooltip.join("\n")),
                selected: state.selected == Some(pull_request.number),
                disabled: false,
                indent: 0,
                disclosure: if state.expanded.contains(&pull_request.number) {
                    Disclosure::Expanded
                } else {
                    Disclosure::Collapsed
                },
                menu: if pull_request.head_commit.is_some() {
                    vec![MenuEntry {
                        id: REANALYZE.to_string(),
                        label: "Reanalyze on Codacy".to_string(),
                    }]
                } else {
                    Vec::new()
                },
            })
        }
        PullRequestRow::Issue(number, index) => {
            let issue = state
                .issues
                .get(number)?
                .as_ref()
                .ok()?
                .issues
                .get(*index)?;
            Some(ListItemNode {
                id: format!("{PULL_REQUEST_ISSUE_ROW_PREFIX}{number}:{index}"),
                label: issue.message.lines().next().unwrap_or_default().to_string(),
                detail: Some(format!("{}:{}", issue.file_path, issue.line)),
                icon: Some(level_icon(&issue.level).to_string()),
                tooltip: Some(format!(
                    "{}\n\n{} {} · {}",
                    issue.message,
                    issue.level,
                    spaced_category(&issue.category),
                    issue.pattern
                )),
                selected: false,
                disabled: false,
                indent: 1,
                disclosure: Disclosure::None,
                menu: pull_request_issue_menu(),
            })
        }
        PullRequestRow::Note(number, text) => Some(ListItemNode {
            id: format!("pr-note:{number}:{text}"),
            label: text.clone(),
            detail: None,
            icon: None,
            tooltip: None,
            selected: false,
            disabled: true,
            indent: 1,
            disclosure: Disclosure::None,
            menu: Vec::new(),
        }),
    }
}

/// Lists the current project's pull requests from Codacy, unless they're
/// already listed and `force` is off. Pull requests whose issues were open
/// get them loaded again.
pub(super) fn load_pull_requests(panel: &mut Panel, force: bool) {
    let Some(project) = panel.cloud_project(&cloud::projects()) else {
        return;
    };
    let Some(token) = project.token.clone() else {
        return;
    };
    let state = panel.pull_requests.entry(project.root.clone()).or_default();
    let wanted = state.wanted;
    if !force && state.loaded == Some(wanted) {
        return;
    }
    redraw_with_progress(panel, "Asking Codacy for pull requests…", None);
    let mut send = cloud::http_send(&token);
    let result = cloud::fetch_pull_requests(&project.repository, wanted, &mut send);
    let current_branch = cloud::current_branch(&project.root);
    let state = panel.pull_requests.entry(project.root.clone()).or_default();
    let reload = match result {
        Ok((pull_requests, total)) => {
            let (pull_requests, total, merged_note) = match wanted {
                cloud::PullRequestState::Open => (pull_requests, total, None),
                cloud::PullRequestState::Merged => {
                    only_merged(pull_requests, total, &project.repository)
                }
            };
            state.merged_note = merged_note;
            state.set_pull_requests(pull_requests, total, current_branch);
            state.expanded.iter().copied().collect::<Vec<_>>()
        }
        Err(error) => {
            state.pull_requests.clear();
            state.issues.clear();
            state.loaded = None;
            state.error = Some(error);
            Vec::new()
        }
    };
    for number in reload {
        load_pull_request_issues(panel, number);
    }
    panel.rebuild_pull_request_rows();
}

/// Codacy's "merged" pull requests are all its closed ones, merged or not.
/// Drops the ones GitHub says were closed without merging, and the total
/// with them. Returns why closed ones may remain when GitHub couldn't say.
fn only_merged(
    pull_requests: Vec<cloud::PullRequest>,
    total: u64,
    repository: &cloud::Repository,
) -> (Vec<cloud::PullRequest>, u64, Option<String>) {
    match crate::git_host::closed_pull_requests_merged(repository) {
        Some(Ok(merged)) => {
            let (kept, dropped) = keep_merged(pull_requests, &merged);
            (kept, total.saturating_sub(dropped as u64), None)
        }
        Some(Err(why)) => (
            pull_requests,
            total,
            Some(format!(
                "Codacy doesn't say which closed pull requests were merged, and {why}, so \
                 ones closed without merging show here too."
            )),
        ),
        None => (
            pull_requests,
            total,
            Some(
                "Codacy doesn't say which closed pull requests were merged, so ones closed \
                 without merging show here too."
                    .to_string(),
            ),
        ),
    }
}

/// Keeps the pull requests `merged` doesn't say were closed without merging,
/// and counts the rest. One it doesn't mention (older than GitHub's page) is
/// kept, since it can't be ruled out.
fn keep_merged(
    pull_requests: Vec<cloud::PullRequest>,
    merged: &BTreeMap<u32, bool>,
) -> (Vec<cloud::PullRequest>, usize) {
    let before = pull_requests.len();
    let kept = pull_requests
        .into_iter()
        .filter(|pull_request| merged.get(&pull_request.number) != Some(&false))
        .collect::<Vec<_>>();
    let dropped = before - kept.len();
    (kept, dropped)
}

/// Loads the issues pull request `number` adds.
pub(super) fn load_pull_request_issues(panel: &mut Panel, number: u32) {
    let Some(project) = panel.cloud_project(&cloud::projects()) else {
        return;
    };
    let Some(token) = project.token.clone() else {
        return;
    };
    let mut send = cloud::http_send(&token);
    let result = cloud::fetch_pull_request_issues(&project.repository, number, &mut send);
    if let Some(state) = panel.pull_requests.get_mut(&project.root) {
        state.issues.insert(number, result);
    }
    panel.rebuild_pull_request_rows();
}

/// Asks Codacy to analyze pull request `number`'s head commit again.
pub(super) fn reanalyze_pull_request(panel: &mut Panel, number: u32) {
    let Some(project) = panel.cloud_project(&cloud::projects()) else {
        return;
    };
    let Some(token) = project.token.clone() else {
        return;
    };
    let Some(commit) = panel
        .pull_requests
        .get(&project.root)
        .and_then(|state| state.find(number))
        .and_then(|pull_request| pull_request.head_commit.clone())
    else {
        return;
    };
    let mut send = cloud::http_send(&token);
    panel.notice = Some(
        match cloud::reanalyze_commit(&project.repository, &commit, &mut send) {
            Ok(()) => {
                if let Some(state) = panel.pull_requests.get_mut(&project.root) {
                    if let Some(pull_request) = state
                        .pull_requests
                        .iter_mut()
                        .find(|pull_request| pull_request.number == number)
                    {
                        pull_request.analyzing = true;
                    }
                    state.issues.remove(&number);
                }
                (
                    format!(
                        "Codacy is analyzing #{number} again at {}. Refresh in a minute or two \
                         for the result.",
                        short_commit(&commit)
                    ),
                    Tone::Neutral,
                )
            }
            Err(error) => (
                format!("Couldn't ask Codacy to reanalyze #{number}: {error}"),
                Tone::Error,
            ),
        },
    );
    panel.rebuild_pull_request_rows();
}

/// Asks the user to confirm a change on Codacy with a one-item pick.
fn confirm(question: &str, action: &str, consequence: &str) -> Result<bool, String> {
    let items = [lathe::PickItem {
        id: "confirm".to_string(),
        label: action.to_string(),
        detail: Some(consequence.to_string()),
    }];
    lathe::quick_pick(question, &items)
        .map(|choice| choice.is_some())
        .map_err(|error| format!("Couldn't ask: {error}"))
}

/// Opens the file a pull request issue is in, at its line. When the pull
/// request's branch isn't checked out, the panel says the line may be off
/// first.
pub(super) fn issue_clicked(panel: &mut Panel, row_id: &str) -> lathe::Result<()> {
    if panel.not_checked_out_notice(row_id).is_some() {
        return open_in_pull_request(panel, row_id);
    }
    let Some((abs_path, line)) = panel.pull_request_issue_location(row_id) else {
        return Ok(());
    };
    if panel.notice.take().is_some() {
        redraw(panel)?;
    }
    lathe::open_location(&abs_path, Some(line), None)
}

/// Opens the issue's pull request in Lathe's pull request view, scrolled to
/// the issue, where the file is the pull request's version. Failing that,
/// the panel says why and opens the local file.
fn open_in_pull_request(panel: &mut Panel, row_id: &str) -> lathe::Result<()> {
    let Some((project, number, path, line)) =
        panel
            .pull_request_issue(row_id)
            .map(|(project, pull_request, issue)| {
                (
                    project,
                    pull_request.number,
                    issue.file_path.clone(),
                    issue.line,
                )
            })
    else {
        return Ok(());
    };
    match lathe::open_pull_request(&project.root, number, Some(&path), Some(line)) {
        Ok(()) => {
            if panel.notice.take().is_some() {
                redraw(panel)?;
            }
            Ok(())
        }
        Err(error) => {
            panel.notice = Some((
                format!(
                    "Couldn't open #{number} in Lathe ({error}), so this is your branch's \
                     version of the file; Codacy's line may point somewhere else."
                ),
                Tone::Warning,
            ));
            redraw(panel)?;
            let abs_path = format!("{}/{path}", project.root.trim_end_matches('/'));
            lathe::open_location(&abs_path, Some(line), None)
        }
    }
}

/// Runs menu entry `entry` of pull request issue row `row_id`.
pub(super) fn issue_menu_chosen(panel: &mut Panel, row_id: &str, entry: &str) -> lathe::Result<()> {
    let Some((project, number, index, issue)) =
        panel
            .pull_request_issue(row_id)
            .map(|(project, pull_request, issue)| {
                let index = row_id
                    .rsplit_once(':')
                    .and_then(|(_, index)| index.parse::<usize>().ok())
                    .unwrap_or_default();
                (project, pull_request.number, index, issue.clone())
            })
    else {
        return Ok(());
    };
    let Some(token) = project.token.clone() else {
        return Ok(());
    };
    let repository = &project.repository;
    let mut send = cloud::http_send(&token);
    let notice = match entry {
        RESOLVE_ISSUE => match panel.pull_request_issue_thread(row_id) {
            None => return Ok(()),
            Some(Err(why)) => (why, Tone::Warning),
            Some(Ok(thread)) => match lathe::start_agent_thread(&thread.title, &thread.prompt) {
                Ok(()) => return Ok(()),
                Err(error) => (
                    format!("Couldn't start an agent thread: {error}"),
                    Tone::Error,
                ),
            },
        },
        VIEW_IN_PULL_REQUEST => return open_in_pull_request(panel, row_id),
        VIEW_FILE => {
            let path = format!("{}/{}", project.root.trim_end_matches('/'), issue.file_path);
            return lathe::open_location(&path, Some(issue.line), None);
        }
        IGNORE_ISSUE => {
            let reason = match ask_ignore_reason(1) {
                Ok(Some(reason)) => reason,
                Ok(None) => return Ok(()),
                Err(error) => {
                    panel.notice = Some((error, Tone::Error));
                    return Ok(());
                }
            };
            match cloud::ignore_issues(
                repository,
                std::slice::from_ref(&issue.id),
                &reason,
                IGNORED_FROM_LATHE,
                &mut send,
            ) {
                Ok(()) => {
                    panel.forget_pull_request_issue(&project.root, number, index);
                    (
                        format!(
                            "Ignored it on Codacy as {}. If #{number}'s quality gate doesn't \
                             change on Codacy, Reanalyze it.",
                            ignore_reason_label(&reason).to_lowercase()
                        ),
                        Tone::Neutral,
                    )
                }
                Err(error) => (
                    format!("Couldn't ignore it on Codacy: {error}"),
                    Tone::Error,
                ),
            }
        }
        DISABLE_PATTERN => match disable_pattern(repository, number, &issue, &mut send) {
            Some(notice) => notice,
            None => return Ok(()),
        },
        IGNORE_FILE => {
            match confirm(
                &format!("Ignore {} on Codacy?", issue.file_path),
                "Ignore File",
                &format!(
                    "Codacy stops analyzing it in {}, for everyone",
                    repository.display_name()
                ),
            ) {
                Ok(true) => match cloud::ignore_file(repository, &issue.file_path, &mut send) {
                    Ok(()) => (
                        format!(
                            "Codacy ignores {} from now on. Reanalyze #{number} to drop its \
                             issues there.",
                            issue.file_path
                        ),
                        Tone::Neutral,
                    ),
                    Err(error) => (
                        format!("Couldn't ignore {}: {error}", issue.file_path),
                        Tone::Error,
                    ),
                },
                Ok(false) => return Ok(()),
                Err(error) => (error, Tone::Error),
            }
        }
        _ => return Ok(()),
    };
    panel.notice = Some(notice);
    Ok(())
}

/// Turns off the pattern that found `issue`, once the user confirms, or
/// says why it can't be turned off here. `None` if the user backed out.
fn disable_pattern(
    repository: &cloud::Repository,
    number: u32,
    issue: &cloud::Issue,
    send: &mut cloud::Send,
) -> Option<(String, Tone)> {
    let rule = agent::short_rule(&issue.pattern);
    if issue.tool_uuid.is_empty() {
        return Some((
            "Codacy didn't say which tool found this issue, so its pattern can't be turned off \
             from here."
                .to_string(),
            Tone::Warning,
        ));
    }
    let setup = match cloud::fetch_pattern(repository, &issue.tool_uuid, &issue.pattern, send) {
        Ok(setup) => setup,
        Err(error) => return Some((format!("Couldn't look up {rule}: {error}"), Tone::Error)),
    };
    if !setup.standards.is_empty() {
        return Some((
            format!(
                "{rule} is turned on by the coding standard {}, and Codacy doesn't let one \
                 repository turn off what a standard turns on. Turn it off in the coding \
                 standard on Codacy instead.",
                setup
                    .standards
                    .iter()
                    .map(|standard| format!("\"{standard}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Tone::Warning,
        ));
    }
    if !setup.enabled {
        return Some((
            format!("{rule} is already off. Reanalyze #{number} to drop its issues there."),
            Tone::Neutral,
        ));
    }
    match confirm(
        &format!(
            "Turn off {} in {} on Codacy?",
            issue.pattern,
            repository.display_name()
        ),
        "Disable Pattern",
        "Codacy stops reporting it from the next analysis on, for everyone",
    ) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => return Some((error, Tone::Error)),
    }
    Some(
        match cloud::disable_pattern(repository, &issue.tool_uuid, &issue.pattern, send) {
            Ok(()) => (
                format!(
                    "Turned off {rule} in {}. Reanalyze #{number} to drop its issues there.",
                    repository.display_name()
                ),
                Tone::Neutral,
            ),
            Err(error) => (format!("Couldn't turn off {rule}: {error}"), Tone::Error),
        },
    )
}

/// Shows the state the user picked, loading it if it isn't loaded.
pub(super) fn choose_state(panel: &mut Panel, value: &str) {
    let Some(project) = panel.cloud_project(&cloud::projects()) else {
        return;
    };
    let state = panel.pull_requests.entry(project.root).or_default();
    state.wanted = if value == "merged" {
        cloud::PullRequestState::Merged
    } else {
        cloud::PullRequestState::Open
    };
    state.selected = None;
    state.expanded.clear();
    load_pull_requests(panel, false);
}

#[cfg(test)]
pub(super) fn set_for_test(
    panel: &mut Panel,
    root: &str,
    pull_requests: Vec<cloud::PullRequest>,
    current_branch: Option<&str>,
) {
    let state = panel.pull_requests.entry(root.to_string()).or_default();
    let total = pull_requests.len() as u64;
    state.set_pull_requests(pull_requests, total, current_branch.map(str::to_string));
    panel.rebuild_pull_request_rows();
}

#[cfg(test)]
pub(super) fn set_issues_for_test(
    panel: &mut Panel,
    root: &str,
    number: u32,
    issues: Result<cloud::PullRequestIssues, String>,
) {
    if let Some(state) = panel.pull_requests.get_mut(root) {
        state.issues.insert(number, issues);
    }
    panel.rebuild_pull_request_rows();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_keeps_only_what_github_does_not_rule_out() {
        let pull_request = |number| cloud::PullRequest {
            number,
            ..Default::default()
        };
        let merged = BTreeMap::from([(70, false), (69, true), (67, true)]);
        let (kept, dropped) = keep_merged(
            vec![
                pull_request(70),
                pull_request(69),
                pull_request(67),
                pull_request(12),
            ],
            &merged,
        );
        assert_eq!(
            kept.iter()
                .map(|pull_request| pull_request.number)
                .collect::<Vec<_>>(),
            vec![69, 67, 12],
            "#70 was closed without merging; #12 is older than GitHub's page"
        );
        assert_eq!(dropped, 1);
    }
}
