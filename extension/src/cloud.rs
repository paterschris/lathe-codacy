//! Issues Codacy Cloud has recorded for a repository: the backlog the Codacy
//! panel's Cloud view lists.
//!
//! The extension talks to Codacy's API itself. It learns which repository a
//! project is and finds the account token when Lathe starts the Codacy
//! language server for it (see [`remember_worktree`]), since that's the one
//! time the extension can see the project's files and the user's shell
//! environment.

use serde::Deserialize;
use std::cell::RefCell;
use std::collections::BTreeMap;
use zed_extension_api::{self as zed, serde_json};

const API_BASE: &str = "https://app.codacy.com/api/v3";
pub const TOKEN_VARIABLE: &str = "CODACY_ACCOUNT_TOKEN";
/// Codacy's largest page.
const PAGE_SIZE: u32 = 1000;
/// Most issues loaded at once. Past this, the filters narrow the backlog
/// down instead of the panel loading all of it.
pub const MAX_ISSUES: usize = 5000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    /// Codacy's provider code: `gh`, `gl` or `bb`.
    pub provider: &'static str,
    pub organization: String,
    pub name: String,
}

impl Repository {
    pub fn display_name(&self) -> String {
        format!("{}/{}", self.organization, self.name)
    }

    /// The repository under `/organizations`, where Codacy keeps actions
    /// such as reanalyzing a commit.
    fn repository_path(&self) -> String {
        format!(
            "/organizations/{}/{}/repositories/{}",
            self.provider,
            encode_path_segment(&self.organization),
            encode_path_segment(&self.name)
        )
    }

    /// The repository under `/analysis`, where Codacy keeps its results.
    fn api_path(&self) -> String {
        format!("/analysis{}", self.repository_path())
    }

    fn web_base(&self) -> String {
        format!(
            "https://app.codacy.com/{}/{}/{}",
            self.provider,
            encode_path_segment(&self.organization),
            encode_path_segment(&self.name)
        )
    }

    pub fn web_url(&self) -> String {
        format!("{}/issues", self.web_base())
    }

    pub fn pull_request_web_url(&self, number: u32) -> String {
        format!("{}/pull-requests/{number}/issues", self.web_base())
    }
}

/// A project folder that's a clone of a repository on GitHub, GitLab or
/// Bitbucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    /// The folder's absolute path.
    pub root: String,
    pub repository: Repository,
    pub token: Option<String>,
}

thread_local! {
    static PROJECTS: RefCell<BTreeMap<String, Project>> = const { RefCell::new(BTreeMap::new()) };
    /// Why a folder isn't in `PROJECTS`, by folder path.
    static PROBLEMS: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
}

fn note_problem(root: &str, problem: String) {
    PROBLEMS.with(|problems| problems.borrow_mut().insert(root.to_string(), problem));
}

/// The project recorded for folder `root`, if its repository is known.
pub fn project_for(root: &str) -> Option<Project> {
    PROJECTS.with(|projects| projects.borrow().get(root).cloned())
}

/// Why folder `root` isn't a project the Cloud view can show, if it isn't.
pub fn problem_for(root: &str) -> Option<String> {
    PROBLEMS.with(|problems| problems.borrow().get(root).cloned())
}

pub fn provider_name(provider: &str) -> &'static str {
    match provider {
        "gh" => "GitHub",
        "gl" => "GitLab",
        "bb" => "Bitbucket",
        _ => "your Git host",
    }
}

/// Why folders Codacy's language server started for aren't in the Cloud view.
/// Why folders in the active window can't be shown on Codacy Cloud.
pub fn problems() -> Vec<String> {
    PROBLEMS.with(|problems| {
        problems
            .borrow()
            .iter()
            .filter(|(root, _)| crate::setup::in_window(root))
            .map(|(_, problem)| problem.clone())
            .collect()
    })
}

fn folder_name(root: &str) -> &str {
    root.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(root)
}

/// The arguments the extension runs git with. They must match the
/// `process:exec` capability in `extension.toml` exactly, apart from the
/// folder, which the manifest leaves as `*`.
fn git_origin_arguments(root: &str) -> [&str; 5] {
    ["-C", root, "remote", "get-url", "origin"]
}

/// The arguments for asking git which branch is checked out. Like
/// [`git_origin_arguments`], they must match `extension.toml`.
fn git_branch_arguments(root: &str) -> [&str; 4] {
    ["-C", root, "branch", "--show-current"]
}

/// The branch checked out in folder `root`, to point out its pull request.
/// `None` when git can't tell, or HEAD is detached.
pub fn current_branch(root: &str) -> Option<String> {
    let mut command = zed::process::Command::new("git").args(git_branch_arguments(root));
    if let Some(path) = crate::setup::shell_path(root) {
        command = command.env("PATH", path);
    }
    match command.output() {
        Ok(output) if output.status == Some(0) => {
            let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!branch.is_empty()).then_some(branch)
        }
        Ok(_) => None,
        Err(error) => {
            eprintln!("Codacy: couldn't ask git for the current branch: {error}");
            None
        }
    }
}

/// The URL of the folder's `origin` remote. Asks git, because extensions
/// can't read files inside `.git` through the worktree: Lathe leaves `.git`
/// out of the project's files. Reading `.git/config` is kept as a fallback
/// for when git can't run.
fn origin_remote(worktree: &zed::Worktree, root: &str) -> Result<String, String> {
    // Plain `git`, not the full path `which` finds: Lathe checks the program
    // against the manifest's `command = "git"` exactly. It's looked up on the
    // PATH passed here, the user's shell PATH.
    let git_error = match zed::process::Command::new("git")
        .args(git_origin_arguments(root))
        .envs(worktree.shell_env())
        .output()
    {
        Ok(output) if output.status == Some(0) => {
            let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !url.is_empty() {
                return Ok(url);
            }
            "git found no origin remote".to_string()
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.lines().next().unwrap_or("no output").trim();
            format!("git said: {message}")
        }
        Err(error) => format!("running git failed: {error}"),
    };
    worktree
        .read_text_file(".git/config")
        .ok()
        .and_then(|config| origin_url(&config))
        .ok_or(git_error)
}

/// Records which repository `worktree` is a clone of, and the account token
/// in the user's shell, for the Cloud view.
pub fn remember_worktree(worktree: &zed::Worktree) {
    let root = worktree.root_path();
    let repository = match origin_remote(worktree, &root) {
        Ok(url) => match parse_remote_url(&url) {
            Some(repository) => repository,
            None => {
                note_problem(
                    &root,
                    format!(
                        "{} isn't a GitHub, GitLab or Bitbucket repository (its origin is {url}).",
                        folder_name(&root)
                    ),
                );
                return;
            }
        },
        Err(error) => {
            note_problem(
                &root,
                format!(
                    "Couldn't tell which repository {} is: {error}",
                    folder_name(&root)
                ),
            );
            return;
        }
    };
    PROBLEMS.with(|problems| problems.borrow_mut().remove(&root));
    let token = worktree
        .shell_env()
        .into_iter()
        .find(|(name, _)| name == TOKEN_VARIABLE)
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty());
    PROJECTS.with(|projects| {
        projects.borrow_mut().insert(
            root.clone(),
            Project {
                root,
                repository,
                token,
            },
        );
    });
}

/// Replaces the recorded projects, for tests elsewhere in the crate.
#[cfg(test)]
pub fn set_projects_for_test(projects: Vec<Project>) {
    PROJECTS.with(|recorded| {
        *recorded.borrow_mut() = projects
            .into_iter()
            .map(|project| (project.root.clone(), project))
            .collect();
    });
}

/// Projects seen so far in the active window's folders, by folder path.
pub fn projects() -> Vec<Project> {
    PROJECTS.with(|projects| {
        projects
            .borrow()
            .values()
            .filter(|project| crate::setup::in_window(&project.root))
            .cloned()
            .collect()
    })
}

/// The `url` of `[remote "origin"]` in a `.git/config`.
fn origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_origin = line.replace(' ', "") == "[remote\"origin\"]";
            continue;
        }
        if !in_origin {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "url"
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Reads the provider, organization and repository from a GitHub, GitLab or
/// Bitbucket remote in https, ssh or scp-like form.
fn parse_remote_url(url: &str) -> Option<Repository> {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let without_user = without_scheme
        .split_once('@')
        .filter(|(user, _)| !user.contains('/'))
        .map_or(without_scheme, |(_, rest)| rest);
    let (host, path) = without_user.split_once([':', '/'])?;
    // An scp-like remote has a path where an ssh URL would have a port.
    let path = path
        .split_once('/')
        .filter(|(port, _)| port.chars().all(|character| character.is_ascii_digit()))
        .map_or(path, |(_, rest)| rest);
    let provider = match host.to_ascii_lowercase().as_str() {
        "github.com" => "gh",
        "gitlab.com" => "gl",
        "bitbucket.org" => "bb",
        _ => return None,
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (organization, name) = path.rsplit_once('/')?;
    if organization.is_empty() || name.is_empty() {
        return None;
    }
    Some(Repository {
        provider,
        organization: organization.to_string(),
        name: name.to_string(),
    })
}

pub(crate) fn encode_path_segment(segment: &str) -> String {
    segment
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
}

/// Sends one API request: method, path under [`API_BASE`] (with any query
/// string), and JSON body. Returns the response body, or a message for the
/// user.
pub type Send<'a> =
    dyn FnMut(Method, &str, Option<&serde_json::Value>) -> Result<Vec<u8>, String> + 'a;

/// Sends requests with Lathe's HTTP client.
pub fn http_send(
    token: &str,
) -> impl FnMut(Method, &str, Option<&serde_json::Value>) -> Result<Vec<u8>, String> + '_ {
    move |method, path, body| {
        let mut request = zed::http_client::HttpRequest::builder()
            .method(match method {
                Method::Get => zed::http_client::HttpMethod::Get,
                Method::Post => zed::http_client::HttpMethod::Post,
                Method::Patch => zed::http_client::HttpMethod::Patch,
            })
            .url(format!("{API_BASE}{path}"))
            // Only ever sent in this header, over HTTPS to Codacy.
            .header("api-token", token)
            .header("Accept", "application/json");
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_string().into_bytes());
        }
        let request = request.build()?;
        request
            .fetch()
            .map(|response| response.body)
            .map_err(|error| explain_http_error(&error))
    }
}

/// What a request Codacy answered with 409 Conflict fails with.
pub const CONFLICT: &str =
    "Codacy refused, because it conflicts with how the repository is set up.";

/// Lathe reports failed requests as "failed to fetch '<url>': status code
/// <n>". Turns the codes that have a fix into one.
fn explain_http_error(error: &str) -> String {
    let status = error
        .rsplit_once("status code ")
        .and_then(|(_, code)| code.trim().parse::<u16>().ok());
    match status {
        Some(401) => format!(
            "Codacy didn't accept {TOKEN_VARIABLE}. It needs an account API token, from \
             My Account > Access management on Codacy, not a repository token."
        ),
        Some(403) => "Your Codacy account isn't allowed to do that in this repository.".to_string(),
        Some(404) => {
            "This repository isn't on Codacy Cloud, or your account can't see it.".to_string()
        }
        Some(409) => CONFLICT.to_string(),
        Some(429) => "Codacy is rate limiting requests. Try again in a minute.".to_string(),
        _ => format!("Couldn't reach Codacy: {error}"),
    }
}

/// When Codacy last analyzed the repository, and how its open issues break
/// down, for the filters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub commit: Option<String>,
    pub analyzed_at: Option<String>,
    pub branch: Option<String>,
    /// `(level, count)`, most severe first.
    pub levels: Vec<(String, u64)>,
    /// `(category, count)`, most issues first.
    pub categories: Vec<(String, u64)>,
}

/// Codacy's levels, most severe first.
pub const LEVELS: [&str; 4] = ["Error", "High", "Warning", "Info"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub level: Option<String>,
    pub category: Option<String>,
}

impl Filters {
    fn body(&self) -> serde_json::Value {
        let mut body = serde_json::Map::new();
        if let Some(level) = &self.level {
            body.insert("levels".into(), serde_json::json!([level]));
        }
        if let Some(category) = &self.category {
            body.insert("categories".into(), serde_json::json!([category]));
        }
        serde_json::Value::Object(body)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    /// Codacy's id for the issue, for ignoring it.
    pub id: String,
    pub file_path: String,
    pub line: u32,
    pub message: String,
    pub level: String,
    pub category: String,
    pub tool: String,
    /// Codacy's id for the tool, for turning the pattern off.
    pub tool_uuid: String,
    pub pattern: String,
    /// The code on the line when Codacy analyzed it.
    pub line_text: Option<String>,
}

pub struct Issues {
    pub issues: Vec<Issue>,
    /// How many match the filters on Codacy, which can be more than were
    /// loaded.
    pub total: u64,
}

#[derive(Deserialize)]
struct RepositoryResponse {
    data: RepositoryData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryData {
    last_analysed_commit: Option<Commit>,
    branch: Option<Branch>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    sha: String,
    ended_analysis: Option<String>,
}

#[derive(Deserialize)]
struct Branch {
    name: String,
}

#[derive(Deserialize)]
struct OverviewResponse {
    data: OverviewData,
}

#[derive(Deserialize)]
struct OverviewData {
    counts: OverviewCounts,
}

#[derive(Deserialize)]
struct OverviewCounts {
    #[serde(default)]
    levels: Vec<Count>,
    #[serde(default)]
    categories: Vec<Count>,
}

#[derive(Deserialize)]
struct Count {
    name: Option<String>,
    total: u64,
}

#[derive(Deserialize)]
struct IssuesResponse {
    data: Vec<IssueData>,
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueData {
    #[serde(default)]
    issue_id: String,
    file_path: String,
    line_number: u32,
    message: String,
    pattern_info: PatternInfo,
    tool_info: Option<ToolInfo>,
    #[serde(default)]
    line_text: Option<String>,
}

impl IssueData {
    fn into_issue(self) -> Issue {
        let (tool, tool_uuid) = self
            .tool_info
            .map(|tool| (tool.name, tool.uuid))
            .unwrap_or_default();
        Issue {
            id: self.issue_id,
            file_path: self.file_path,
            line: self.line_number,
            message: self.message,
            level: self.pattern_info.level,
            category: self.pattern_info.category,
            tool,
            tool_uuid,
            pattern: self.pattern_info.id,
            line_text: self.line_text,
        }
    }
}

#[derive(Deserialize)]
struct PatternInfo {
    id: String,
    category: String,
    level: String,
}

#[derive(Deserialize)]
struct ToolInfo {
    name: String,
    #[serde(default)]
    uuid: String,
}

#[derive(Deserialize)]
struct Pagination {
    cursor: Option<String>,
    total: Option<u64>,
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8], what: &str) -> Result<T, String> {
    serde_json::from_slice(body)
        .map_err(|error| format!("Codacy sent an unexpected {what}: {error}"))
}

pub fn fetch_summary(repository: &Repository, send: &mut Send) -> Result<Summary, String> {
    let base = repository.api_path();
    let details: RepositoryResponse = parse(&send(Method::Get, &base, None)?, "repository")?;
    let overview: OverviewResponse = parse(
        &send(
            Method::Post,
            &format!("{base}/issues/overview"),
            Some(&serde_json::json!({})),
        )?,
        "issue overview",
    )?;
    let counted = |counts: Vec<Count>| {
        counts
            .into_iter()
            .filter_map(|count| Some((count.name?, count.total)))
            .filter(|(_, total)| *total > 0)
            .collect::<Vec<_>>()
    };
    let mut levels = counted(overview.data.counts.levels);
    levels.sort_by_key(|(level, _)| {
        LEVELS
            .iter()
            .position(|known| known == level)
            .unwrap_or(LEVELS.len())
    });
    let mut categories = counted(overview.data.counts.categories);
    categories.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let commit = details.data.last_analysed_commit;
    Ok(Summary {
        analyzed_at: commit
            .as_ref()
            .and_then(|commit| commit.ended_analysis.clone()),
        commit: commit.map(|commit| commit.sha),
        branch: details.data.branch.map(|branch| branch.name),
        levels,
        categories,
    })
}

/// Codacy's reasons for ignoring an issue: `(value, label, explanation)`.
pub const IGNORE_REASONS: [(&str, &str, &str); 5] = [
    (
        "FalsePositive",
        "False positive",
        "The tool is wrong about this code",
    ),
    (
        "AcceptedUse",
        "Accepted use",
        "Flagged correctly, but done on purpose",
    ),
    (
        "NotExploitable",
        "Not exploitable",
        "A security finding that can't be exploited here",
    ),
    (
        "TestCode",
        "Test code",
        "Only in tests, where it doesn't matter",
    ),
    (
        "ExternalCode",
        "External code",
        "Vendored or generated code you don't maintain",
    ),
];

/// Codacy takes up to this many issues per bulk-ignore request.
const IGNORE_BATCH: usize = 100;

/// Ignores the issues with `ids` on Codacy, with one of
/// [`IGNORE_REASONS`]. Ignored issues drop out of the repository's open
/// issues for everyone who uses it on Codacy.
pub fn ignore_issues(
    repository: &Repository,
    ids: &[String],
    reason: &str,
    comment: &str,
    send: &mut Send,
) -> Result<(), String> {
    let path = format!("{}/issues/bulk-ignore", repository.api_path());
    for chunk in ids.chunks(IGNORE_BATCH) {
        let body = serde_json::json!({
            "issueIds": chunk,
            "reason": reason,
            "comment": comment,
        });
        send(Method::Post, &path, Some(&body))?;
    }
    Ok(())
}

/// An issue someone ignored on Codacy, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredIssue {
    pub issue: Issue,
    /// One of [`IGNORE_REASONS`]' values, when one was given.
    pub reason: Option<String>,
    pub ignored_by: Option<String>,
    /// When, as Codacy sent it (ISO 8601).
    pub ignored_at: Option<String>,
}

/// The repository's ignored issues matching `filters`, up to
/// [`MAX_ISSUES`], and how many there are. Codacy's issue search keeps
/// returning an issue after it's ignored, until the next analysis, so the
/// panel also uses these to take ignored issues out of the open ones.
pub fn fetch_ignored(
    repository: &Repository,
    filters: &Filters,
    send: &mut Send,
) -> Result<(Vec<IgnoredIssue>, u64), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IgnoredData {
        #[serde(flatten)]
        issue: IssueData,
        reason: Option<String>,
        ignored_by_name: Option<String>,
        ignored_timestamp: Option<String>,
    }
    #[derive(Deserialize)]
    struct IgnoredResponse {
        data: Vec<IgnoredData>,
        pagination: Option<Pagination>,
    }

    let path = format!("{}/ignoredIssues/search", repository.api_path());
    let body = filters.body();
    let mut ignored = Vec::new();
    let mut cursor: Option<String> = None;
    let total = loop {
        let mut url = format!("{path}?limit={PAGE_SIZE}");
        if let Some(cursor) = &cursor {
            url.push_str(&format!("&cursor={}", encode_path_segment(cursor)));
        }
        let page: IgnoredResponse = parse(
            &send(Method::Post, &url, Some(&body))?,
            "ignored issue list",
        )?;
        let page_was_empty = page.data.is_empty();
        ignored.extend(page.data.into_iter().map(|data| IgnoredIssue {
            issue: data.issue.into_issue(),
            reason: data.reason,
            ignored_by: data.ignored_by_name,
            ignored_at: data.ignored_timestamp,
        }));
        let pagination = page.pagination;
        let total = pagination
            .as_ref()
            .and_then(|pagination| pagination.total)
            .unwrap_or(ignored.len() as u64);
        cursor = pagination.and_then(|pagination| pagination.cursor);
        if cursor.is_none() || page_was_empty || ignored.len() >= MAX_ISSUES {
            break total;
        }
    };
    Ok((ignored, total))
}

/// Restores an ignored issue on Codacy, so it's reported again.
pub fn unignore_issue(repository: &Repository, id: &str, send: &mut Send) -> Result<(), String> {
    let path = format!(
        "{}/issues/{}",
        repository.api_path(),
        encode_path_segment(id)
    );
    send(
        Method::Patch,
        &path,
        Some(&serde_json::json!({ "ignored": false })),
    )?;
    Ok(())
}

/// Loads up to [`MAX_ISSUES`] of the repository's open issues matching
/// `filters`, page by page. `progress` hears `(loaded, total)` after each.
pub fn fetch_issues(
    repository: &Repository,
    filters: &Filters,
    send: &mut Send,
    progress: &mut dyn FnMut(usize, u64),
) -> Result<Issues, String> {
    let path = format!("{}/issues/search", repository.api_path());
    let body = filters.body();
    let mut issues = Vec::new();
    let mut total = 0;
    let mut cursor: Option<String> = None;
    loop {
        let page_size = PAGE_SIZE.min((MAX_ISSUES - issues.len()) as u32);
        let mut url = format!("{path}?limit={page_size}");
        if let Some(cursor) = &cursor {
            url.push_str(&format!("&cursor={}", encode_path_segment(cursor)));
        }
        let page: IssuesResponse = parse(&send(Method::Post, &url, Some(&body))?, "issue list")?;
        let pagination = page.pagination;
        total = pagination
            .as_ref()
            .and_then(|pagination| pagination.total)
            .unwrap_or(total);
        let page_was_empty = page.data.is_empty();
        issues.extend(page.data.into_iter().map(IssueData::into_issue));
        progress(issues.len(), total.max(issues.len() as u64));
        cursor = pagination.and_then(|pagination| pagination.cursor);
        if cursor.is_none() || page_was_empty || issues.len() >= MAX_ISSUES {
            break;
        }
    }
    Ok(Issues {
        total: total.max(issues.len() as u64),
        issues,
    })
}

/// Which pull requests to list. Codacy lists open ones unless asked for
/// merged ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PullRequestState {
    #[default]
    Open,
    Merged,
}

/// Most pull requests listed at once: Codacy's newest first.
pub const MAX_PULL_REQUESTS: u32 = 100;
/// Most new issues loaded for one pull request.
pub const MAX_PULL_REQUEST_ISSUES: usize = 1000;

/// A pull request and what Codacy made of its latest analyzed commit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PullRequest {
    pub number: u32,
    pub title: String,
    pub author: String,
    /// "Open" or "Closed", as Codacy sends it.
    pub status: String,
    /// When it last changed (ISO 8601).
    pub updated: String,
    /// The pull request on GitHub, GitLab or Bitbucket.
    pub url: String,
    pub head_commit: Option<String>,
    pub origin_branch: Option<String>,
    pub target_branch: Option<String>,
    pub analyzing: bool,
    /// Why Codacy can't analyze it, when it can't.
    pub not_analyzable: Option<String>,
    /// Whether it passes the repository's quality gates; `None` until it's
    /// analyzed.
    pub up_to_standards: Option<bool>,
    pub new_issues: Option<u32>,
    pub fixed_issues: Option<u32>,
    pub delta_complexity: Option<i64>,
    pub delta_clones: Option<i64>,
    /// The quality gates it fails, described for people.
    pub failed_gates: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestWithAnalysis {
    #[serde(default)]
    is_analysing: bool,
    is_up_to_standards: Option<bool>,
    new_issues: Option<u32>,
    fixed_issues: Option<u32>,
    delta_complexity: Option<i64>,
    delta_clones_count: Option<i64>,
    pull_request: PullRequestData,
    meta: Option<AnalysisMeta>,
    quality: Option<GateResults>,
    coverage: Option<GateResults>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestData {
    number: u32,
    title: String,
    #[serde(default)]
    updated: String,
    #[serde(default)]
    status: String,
    owner: Option<PullRequestOwner>,
    #[serde(default)]
    git_href: String,
    head_commit_sha: Option<String>,
    origin_branch: Option<String>,
    target_branch: Option<String>,
}

#[derive(Deserialize)]
struct PullRequestOwner {
    name: Option<String>,
    username: Option<String>,
}

#[derive(Deserialize)]
struct AnalysisMeta {
    #[serde(default = "analyzable_by_default")]
    analyzable: bool,
    reason: Option<String>,
}

fn analyzable_by_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateResults {
    delta_complexity: Option<i64>,
    delta_clones_count: Option<i64>,
    #[serde(default)]
    result_reasons: Option<Vec<GateResult>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateResult {
    gate: String,
    #[serde(default)]
    is_up_to_standards: bool,
    expected_threshold: Option<GateThreshold>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateThreshold {
    threshold: Option<f64>,
    minimum_severity: Option<String>,
}

/// A gate's threshold for people: `0`, not `0.0`.
fn threshold_number(threshold: Option<f64>) -> String {
    match threshold {
        Some(value) if value.fract() == 0.0 => format!("{value:.0}"),
        Some(value) => value.to_string(),
        None => "?".to_string(),
    }
}

/// What a failed quality gate asks for, in words.
fn describe_gate(result: &GateResult) -> String {
    let threshold = result
        .expected_threshold
        .as_ref()
        .and_then(|expected| expected.threshold);
    let limit = threshold_number(threshold);
    let severity = result
        .expected_threshold
        .as_ref()
        .and_then(|expected| expected.minimum_severity.as_deref())
        .filter(|severity| *severity != "Info")
        .map(|severity| format!(" at {severity} or above"))
        .unwrap_or_default();
    match result.gate.as_str() {
        "issueThreshold" => format!("New issues{severity}: at most {limit} allowed"),
        "securityIssueThreshold" => {
            format!("New security issues{severity}: at most {limit} allowed")
        }
        "duplicationThreshold" => format!("New duplicated blocks: at most {limit} allowed"),
        "complexityThreshold" => format!("Added complexity: at most {limit} allowed"),
        "coverageThreshold" => format!("Coverage change: at least {limit}% required"),
        "diffCoverageThreshold" => format!("Coverage of changed lines: at least {limit}% required"),
        gate => format!("{gate}: threshold {limit}"),
    }
}

impl PullRequestWithAnalysis {
    fn into_pull_request(self) -> PullRequest {
        let failed_gates = [&self.quality, &self.coverage]
            .into_iter()
            .flatten()
            .flat_map(|results| results.result_reasons.iter().flatten())
            .filter(|result| !result.is_up_to_standards)
            .map(describe_gate)
            .collect();
        let quality = self.quality.as_ref();
        let data = self.pull_request;
        let meta = self.meta;
        PullRequest {
            number: data.number,
            title: data.title,
            author: data
                .owner
                .and_then(|owner| owner.username.or(owner.name))
                .unwrap_or_default(),
            status: data.status,
            updated: data.updated,
            url: data.git_href,
            head_commit: data.head_commit_sha.filter(|sha| !sha.is_empty()),
            origin_branch: data.origin_branch,
            target_branch: data.target_branch,
            analyzing: self.is_analysing,
            not_analyzable: meta.filter(|meta| !meta.analyzable).map(|meta| {
                meta.reason
                    .unwrap_or_else(|| "Codacy can't analyze it".to_string())
            }),
            up_to_standards: self.is_up_to_standards,
            new_issues: self.new_issues,
            fixed_issues: self.fixed_issues,
            delta_complexity: self
                .delta_complexity
                .or_else(|| quality.and_then(|quality| quality.delta_complexity)),
            delta_clones: self
                .delta_clones_count
                .or_else(|| quality.and_then(|quality| quality.delta_clones_count)),
            failed_gates,
        }
    }
}

/// The repository's open or merged pull requests, newest first, up to
/// [`MAX_PULL_REQUESTS`], and how many there are.
pub fn fetch_pull_requests(
    repository: &Repository,
    state: PullRequestState,
    send: &mut Send,
) -> Result<(Vec<PullRequest>, u64), String> {
    #[derive(Deserialize)]
    struct PullRequestsResponse {
        data: Vec<PullRequestWithAnalysis>,
        pagination: Option<Pagination>,
    }

    let mut url = format!(
        "{}/pull-requests?limit={MAX_PULL_REQUESTS}",
        repository.api_path()
    );
    if state == PullRequestState::Merged {
        url.push_str("&search=merged");
    }
    let response: PullRequestsResponse =
        parse(&send(Method::Get, &url, None)?, "pull request list")?;
    let pull_requests = response
        .data
        .into_iter()
        .map(PullRequestWithAnalysis::into_pull_request)
        .collect::<Vec<_>>();
    let total = response
        .pagination
        .and_then(|pagination| pagination.total)
        .unwrap_or(pull_requests.len() as u64)
        .max(pull_requests.len() as u64);
    Ok((pull_requests, total))
}

/// The issues a pull request adds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullRequestIssues {
    /// False while Codacy hasn't analyzed the pull request's latest commit,
    /// when it sends no issues.
    pub analyzed: bool,
    pub issues: Vec<Issue>,
    /// How many there are, which can be more than were loaded.
    pub total: u64,
}

/// Loads up to [`MAX_PULL_REQUEST_ISSUES`] of the issues pull request
/// `number` adds, page by page.
pub fn fetch_pull_request_issues(
    repository: &Repository,
    number: u32,
    send: &mut Send,
) -> Result<PullRequestIssues, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DeltaIssue {
        commit_issue: IssueData,
    }
    #[derive(Deserialize)]
    struct PullRequestIssuesResponse {
        #[serde(default)]
        analyzed: bool,
        data: Vec<DeltaIssue>,
        pagination: Option<Pagination>,
    }

    let path = format!("{}/pull-requests/{number}/issues", repository.api_path());
    let mut loaded = PullRequestIssues::default();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = format!("{path}?status=new&limit={PAGE_SIZE}");
        if let Some(cursor) = &cursor {
            url.push_str(&format!("&cursor={}", encode_path_segment(cursor)));
        }
        let page: PullRequestIssuesResponse =
            parse(&send(Method::Get, &url, None)?, "pull request issue list")?;
        loaded.analyzed = page.analyzed;
        let page_was_empty = page.data.is_empty();
        loaded.issues.extend(
            page.data
                .into_iter()
                .map(|delta| delta.commit_issue.into_issue()),
        );
        let pagination = page.pagination;
        loaded.total = pagination
            .as_ref()
            .and_then(|pagination| pagination.total)
            .unwrap_or(loaded.total);
        cursor = pagination.and_then(|pagination| pagination.cursor);
        if cursor.is_none() || page_was_empty || loaded.issues.len() >= MAX_PULL_REQUEST_ISSUES {
            break;
        }
    }
    loaded.issues.truncate(MAX_PULL_REQUEST_ISSUES);
    loaded.total = loaded.total.max(loaded.issues.len() as u64);
    Ok(loaded)
}

/// How a pattern is set up in a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatternSetup {
    pub enabled: bool,
    /// The coding standards that turn it on. A repository can't turn off a
    /// pattern a standard turns on; that takes changing the standard.
    pub standards: Vec<String>,
}

fn pattern_path(repository: &Repository, tool_uuid: &str) -> String {
    format!(
        "{}/tools/{}",
        repository.api_path(),
        encode_path_segment(tool_uuid)
    )
}

/// How `pattern` of tool `tool_uuid` is set up in the repository.
pub fn fetch_pattern(
    repository: &Repository,
    tool_uuid: &str,
    pattern: &str,
    send: &mut Send,
) -> Result<PatternSetup, String> {
    #[derive(Deserialize)]
    struct Standard {
        name: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Configured {
        enabled: bool,
        #[serde(default)]
        enabled_by: Option<Vec<Standard>>,
    }
    #[derive(Deserialize)]
    struct PatternResponse {
        data: Configured,
    }

    let url = format!(
        "{}/patterns/{}",
        pattern_path(repository, tool_uuid),
        encode_path_segment(pattern)
    );
    let response: PatternResponse = parse(&send(Method::Get, &url, None)?, "pattern")?;
    Ok(PatternSetup {
        enabled: response.data.enabled,
        standards: response
            .data
            .enabled_by
            .unwrap_or_default()
            .into_iter()
            .map(|standard| standard.name)
            .collect(),
    })
}

/// Turns `pattern` of tool `tool_uuid` off in the repository, so Codacy
/// stops reporting it from the next analysis on.
pub fn disable_pattern(
    repository: &Repository,
    tool_uuid: &str,
    pattern: &str,
    send: &mut Send,
) -> Result<(), String> {
    send(
        Method::Patch,
        &pattern_path(repository, tool_uuid),
        Some(&serde_json::json!({ "patterns": [{ "id": pattern, "enabled": false }] })),
    )?;
    Ok(())
}

/// Has Codacy skip the file at `path` (relative to the repository) from now
/// on.
pub fn ignore_file(repository: &Repository, path: &str, send: &mut Send) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Failed {
        message: Option<String>,
    }
    #[derive(Deserialize)]
    struct IgnoreRulesResponse {
        #[serde(default)]
        failed: Vec<Failed>,
    }

    let body = serde_json::json!({
        "rules": [{
            "path": path,
            "type": "file",
            "reason": "Ignored from the Codacy panel in Lathe",
        }]
    });
    let url = format!("{}/ignore-rules", repository.repository_path());
    let response = match send(Method::Post, &url, Some(&body)) {
        Ok(response) => response,
        // Codacy takes no ignore rules from its API for a repository that
        // has a configuration file: the file is where they go.
        Err(error) if error == CONFLICT => {
            return Err(format!(
                "This repository has a Codacy configuration file (such as .codacy.yml), so \
                 Codacy only takes ignored files from it. Add {path} under exclude_paths there."
            ));
        }
        Err(error) => return Err(error),
    };
    let response: IgnoreRulesResponse = parse(&response, "ignore rule result")?;
    match response.failed.into_iter().next() {
        Some(failed) => Err(failed
            .message
            .unwrap_or_else(|| "Codacy didn't add the rule.".to_string())),
        None => Ok(()),
    }
}

/// Asks Codacy to analyze `commit` again, such as a pull request's head
/// commit. Codacy queues it and answers right away; the result shows up
/// once the analysis finishes.
pub fn reanalyze_commit(
    repository: &Repository,
    commit: &str,
    send: &mut Send,
) -> Result<(), String> {
    let path = format!("{}/reanalyzeCommit", repository.repository_path());
    send(
        Method::Post,
        &path,
        Some(&serde_json::json!({ "commitUuid": commit })),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn lathe() -> Repository {
        Repository {
            provider: "gh",
            organization: "paterschris".to_string(),
            name: "lathe".to_string(),
        }
    }

    #[test]
    fn finds_the_origin_remote_in_git_config() {
        let config = r#"[core]
	repositoryformatversion = 0
[remote "upstream"]
	url = git@github.com:zed-industries/zed.git
[remote "origin"]
	url = git@github.com:paterschris/lathe.git
	fetch = +refs/heads/*:refs/remotes/origin/*
[branch "main"]
	remote = origin
"#;
        assert_eq!(
            origin_url(config).as_deref(),
            Some("git@github.com:paterschris/lathe.git")
        );
        assert_eq!(origin_url("[core]\n\tbare = false\n"), None);
        assert_eq!(
            origin_url(config).and_then(|url| parse_remote_url(&url)),
            Some(lathe())
        );
    }

    #[test]
    fn git_arguments_match_the_manifest_capability() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../extension.toml")).expect("extension.toml parses");
        let capabilities = manifest["capabilities"].as_array().expect("capabilities");
        let allowed_git_runs = capabilities
            .iter()
            .filter(|capability| {
                capability["kind"].as_str() == Some("process:exec")
                    && capability["command"].as_str() == Some("git")
            })
            .map(|capability| {
                capability["args"]
                    .as_array()
                    .expect("args")
                    .iter()
                    .map(|arg| arg.as_str().expect("string arg"))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let root = "/Users/me/my project";
        let runs: [&[&str]; 2] = [&git_origin_arguments(root), &git_branch_arguments(root)];
        for used in runs {
            let allowed = allowed_git_runs.iter().any(|allowed| {
                allowed.len() == used.len()
                    && allowed
                        .iter()
                        .zip(used)
                        .all(|(allowed, used)| *allowed == "*" || allowed == used)
            });
            assert!(allowed, "extension.toml doesn't allow git {used:?}");
        }
    }

    #[test]
    fn parses_hosted_git_remotes() {
        assert_eq!(
            parse_remote_url("https://github.com/paterschris/lathe"),
            Some(lathe())
        );
        let gitlab = parse_remote_url("ssh://git@gitlab.com:22/group/sub/project.git").unwrap();
        assert_eq!(
            (
                gitlab.provider,
                gitlab.organization.as_str(),
                gitlab.name.as_str()
            ),
            ("gl", "group/sub", "project")
        );
        assert_eq!(parse_remote_url("git@example.com:team/repo.git"), None);
        assert_eq!(parse_remote_url("https://github.com/only-owner"), None);
    }

    #[test]
    fn builds_api_and_web_paths() {
        assert_eq!(
            lathe().api_path(),
            "/analysis/organizations/gh/paterschris/repositories/lathe"
        );
        let nested = Repository {
            provider: "gl",
            organization: "group/sub".to_string(),
            name: "my project".to_string(),
        };
        assert_eq!(
            nested.api_path(),
            "/analysis/organizations/gl/group%2Fsub/repositories/my%20project"
        );
        assert_eq!(
            lathe().web_url(),
            "https://app.codacy.com/gh/paterschris/lathe/issues"
        );
    }

    #[test]
    fn explains_status_codes_people_can_fix() {
        let explained =
            explain_http_error("failed to fetch 'https://app.codacy.com/x': status code 401");
        assert!(explained.contains("account API token"), "{explained}");
        assert!(explain_http_error("status code 404").contains("isn't on Codacy Cloud"));
        assert!(explain_http_error("connection refused").starts_with("Couldn't reach Codacy"));
    }

    /// Answers requests from a script, and records what was asked.
    struct FakeCodacy {
        responses: VecDeque<serde_json::Value>,
        requests: Vec<(Method, String, Option<serde_json::Value>)>,
    }

    impl FakeCodacy {
        fn new(responses: Vec<serde_json::Value>) -> Self {
            Self {
                responses: responses.into(),
                requests: Vec::new(),
            }
        }

        fn send(
            &mut self,
        ) -> impl FnMut(Method, &str, Option<&serde_json::Value>) -> Result<Vec<u8>, String> + '_
        {
            |method, path, body| {
                self.requests
                    .push((method, path.to_string(), body.cloned()));
                self.responses
                    .pop_front()
                    .map(|response| response.to_string().into_bytes())
                    .ok_or_else(|| "no more responses".to_string())
            }
        }
    }

    fn issue(path: &str, line: u32) -> serde_json::Value {
        serde_json::json!({
            "issueId": "abc",
            "resultDataId": 1,
            "filePath": path,
            "fileId": 2,
            "patternInfo": {
                "id": "Semgrep_rust.lang.security.unsafe-usage",
                "category": "Security",
                "level": "Warning",
                "severityLevel": "Warning"
            },
            "toolInfo": { "uuid": "u", "name": "Opengrep" },
            "lineNumber": line,
            "message": "Detected 'unsafe' usage",
            "language": "Rust",
            "lineText": "unsafe {",
            "falsePositiveThreshold": 0,
            "commitInfo": { "sha": "ae96d1d", "commiter": "x", "commiterName": "x", "timestamp": "t" }
        })
    }

    fn page(issues: Vec<serde_json::Value>, cursor: Option<&str>, total: u64) -> serde_json::Value {
        let mut pagination = serde_json::json!({ "limit": 1000, "total": total });
        if let Some(cursor) = cursor {
            pagination["cursor"] = serde_json::json!(cursor);
        }
        serde_json::json!({ "data": issues, "pagination": pagination })
    }

    #[test]
    fn loads_every_page_with_the_filters() {
        let mut codacy = FakeCodacy::new(vec![
            page(vec![issue("a.rs", 1), issue("a.rs", 9)], Some("2"), 3),
            page(vec![issue("b.rs", 4)], None, 3),
        ]);
        let mut progress = Vec::new();
        let filters = Filters {
            level: Some("Warning".to_string()),
            category: Some("Security".to_string()),
        };
        let issues = fetch_issues(
            &lathe(),
            &filters,
            &mut codacy.send(),
            &mut |loaded, total| progress.push((loaded, total)),
        )
        .expect("loading issues");
        assert_eq!(issues.total, 3);
        assert_eq!(
            issues
                .issues
                .iter()
                .map(|issue| (issue.file_path.as_str(), issue.line))
                .collect::<Vec<_>>(),
            vec![("a.rs", 1), ("a.rs", 9), ("b.rs", 4)]
        );
        assert_eq!(issues.issues[0].tool, "Opengrep");
        assert_eq!(issues.issues[0].level, "Warning");
        assert_eq!(issues.issues[0].id, "abc");
        assert_eq!(issues.issues[0].line_text.as_deref(), Some("unsafe {"));
        assert_eq!(progress, vec![(2, 3), (3, 3)]);
        let base = "/analysis/organizations/gh/paterschris/repositories/lathe/issues/search";
        assert_eq!(codacy.requests[0].1, format!("{base}?limit=1000"));
        assert_eq!(codacy.requests[1].1, format!("{base}?limit=1000&cursor=2"));
        assert_eq!(
            codacy.requests[0].2,
            Some(serde_json::json!({ "levels": ["Warning"], "categories": ["Security"] }))
        );
        assert!(
            codacy
                .requests
                .iter()
                .all(|(method, ..)| *method == Method::Post)
        );
    }

    #[test]
    fn stops_at_the_cap_and_reports_the_real_total() {
        let full_page = |count: usize| {
            (0..count)
                .map(|line| issue("big.rs", line as u32))
                .collect()
        };
        let mut codacy = FakeCodacy::new(
            (0..5)
                .map(|index| page(full_page(1000), Some(&(index + 2).to_string()), 9000))
                .collect(),
        );
        let issues = fetch_issues(
            &lathe(),
            &Filters::default(),
            &mut codacy.send(),
            &mut |_, _| {},
        )
        .expect("loading issues");
        assert_eq!(issues.issues.len(), MAX_ISSUES);
        assert_eq!(issues.total, 9000);
        assert_eq!(codacy.requests.len(), 5);
        assert_eq!(codacy.requests[0].2, Some(serde_json::json!({})));
    }

    #[test]
    fn ignores_in_batches_of_a_hundred() {
        let ids = (0..250)
            .map(|index| format!("issue-{index}"))
            .collect::<Vec<_>>();
        let mut codacy = FakeCodacy::new(vec![serde_json::json!(null); 3]);
        ignore_issues(
            &lathe(),
            &ids,
            "FalsePositive",
            "from the panel",
            &mut codacy.send(),
        )
        .expect("ignoring");
        assert_eq!(codacy.requests.len(), 3);
        for (method, path, _) in &codacy.requests {
            assert_eq!(*method, Method::Post);
            assert_eq!(
                path,
                "/analysis/organizations/gh/paterschris/repositories/lathe/issues/bulk-ignore"
            );
        }
        let body = codacy.requests[2].2.clone().unwrap();
        assert_eq!(body["issueIds"].as_array().unwrap().len(), 50);
        assert_eq!(body["issueIds"][0], "issue-200");
        assert_eq!(body["reason"], "FalsePositive");
        assert_eq!(body["comment"], "from the panel");
    }

    #[test]
    fn lists_ignored_issues_with_their_reasons_across_pages() {
        let ignored = |path: &str, by: &str| {
            let mut issue = issue(path, 6);
            issue["reason"] = serde_json::json!("FalsePositive");
            issue["ignoredByName"] = serde_json::json!(by);
            issue["ignoredTimestamp"] = serde_json::json!("2026-12-10T18:03:49.099Z");
            issue["comment"] = serde_json::json!("Ignored from the Codacy panel in Lathe");
            issue
        };
        let mut codacy = FakeCodacy::new(vec![
            serde_json::json!({ "data": [ignored(".zed/settings.json", "paterschris")], "pagination": { "cursor": "2", "total": 2 } }),
            serde_json::json!({ "data": [ignored("assets/keymaps/vim.json", "paterschris")], "pagination": { "total": 2 } }),
        ]);
        let filters = Filters {
            level: None,
            category: Some("ErrorProne".to_string()),
        };
        let (ignored, total) =
            fetch_ignored(&lathe(), &filters, &mut codacy.send()).expect("listing");
        assert_eq!(total, 2);
        assert_eq!(ignored.len(), 2);
        assert_eq!(ignored[0].issue.file_path, ".zed/settings.json");
        assert_eq!(ignored[0].reason.as_deref(), Some("FalsePositive"));
        assert_eq!(ignored[0].ignored_by.as_deref(), Some("paterschris"));
        assert_eq!(
            codacy.requests[0].1,
            "/analysis/organizations/gh/paterschris/repositories/lathe/ignoredIssues/search?limit=1000"
        );
        assert_eq!(
            codacy.requests[0].2,
            Some(serde_json::json!({ "categories": ["ErrorProne"] }))
        );
    }

    #[test]
    fn unignores_with_a_patch() {
        let mut codacy = FakeCodacy::new(vec![serde_json::json!(null)]);
        unignore_issue(&lathe(), "bf2234", &mut codacy.send()).expect("unignoring");
        assert_eq!(
            codacy.requests[0],
            (
                Method::Patch,
                "/analysis/organizations/gh/paterschris/repositories/lathe/issues/bf2234"
                    .to_string(),
                Some(serde_json::json!({ "ignored": false }))
            )
        );
    }

    #[test]
    fn summarizes_the_repository() {
        let mut codacy = FakeCodacy::new(vec![
            serde_json::json!({ "data": {
                "lastAnalysedCommit": { "sha": "ae96d1dfc9", "endedAnalysis": "2026-12-10T04:04:35.491Z" },
                "branch": { "name": "main" },
                "issuesCount": 2754
            } }),
            serde_json::json!({ "data": { "counts": {
                "levels": [
                    { "name": "High", "total": 1057 },
                    { "name": "Warning", "total": 1118 },
                    { "name": "Error", "total": 570 },
                    { "name": "Info", "total": 9 }
                ],
                "categories": [
                    { "name": "Complexity", "total": 805 },
                    { "name": "Security", "total": 1634 },
                    { "name": "Compatibility", "total": 0 }
                ],
                "patterns": [ { "total": 1 } ]
            } } }),
        ]);
        let summary = fetch_summary(&lathe(), &mut codacy.send()).expect("summarizing");
        assert_eq!(summary.commit.as_deref(), Some("ae96d1dfc9"));
        assert_eq!(summary.branch.as_deref(), Some("main"));
        assert_eq!(
            summary
                .levels
                .iter()
                .map(|(level, _)| level.as_str())
                .collect::<Vec<_>>(),
            vec!["Error", "High", "Warning", "Info"]
        );
        assert_eq!(
            summary.categories,
            vec![
                ("Security".to_string(), 1634),
                ("Complexity".to_string(), 805)
            ]
        );
        assert_eq!(codacy.requests[0].0, Method::Get);
        assert_eq!(
            codacy.requests[1].1,
            "/analysis/organizations/gh/paterschris/repositories/lathe/issues/overview"
        );
    }

    /// PR #67 on lathe as Codacy sent it on 2026-12-21.
    fn pull_request_67() -> serde_json::Value {
        serde_json::json!({
            "isAnalysing": false,
            "pullRequest": {
                "id": 25771025,
                "number": 67,
                "updated": "2026-12-21T15:16:45Z",
                "status": "Open",
                "repository": "lathe",
                "title": "Let custom edit-prediction servers suggest edits away from the cursor",
                "owner": { "name": "coledeb", "avatarUrl": "https://example.com/a.png" },
                "gitHref": "https://github.com/paterschris/lathe/pull/67",
                "headCommitSha": "1d7e32672214206b00b0b51fd8a8a0a51104915c",
                "commonAncestorCommitSha": "8e36fedd1da66c48d7a4275e14e1bd719b73496e",
                "originBranch": "edit-prediction-structured-custom-server",
                "targetBranch": "main"
            },
            "meta": { "analyzable": true },
            "isUpToStandards": false,
            "newIssues": 3,
            "fixedIssues": 0,
            "deltaClonesCount": 31,
            "coverage": {
                "diffCoverage": { "cause": "MissingRequirements" },
                "isUpToStandards": true,
                "resultReasons": []
            },
            "quality": {
                "newIssues": 3,
                "fixedIssues": 0,
                "deltaComplexity": 91,
                "deltaClonesCount": 31,
                "isUpToStandards": false,
                "resultReasons": [{
                    "gate": "issueThreshold",
                    "expectedThreshold": { "threshold": 0, "minimumSeverity": "Info" },
                    "isUpToStandards": false,
                    "expected": 0
                }]
            }
        })
    }

    #[test]
    fn lists_pull_requests_with_their_gates() {
        let mut never_analyzed = pull_request_67();
        never_analyzed["pullRequest"]["number"] = serde_json::json!(70);
        never_analyzed["meta"] = serde_json::json!({ "analyzable": false, "reason": "Too big" });
        for field in [
            "isUpToStandards",
            "newIssues",
            "fixedIssues",
            "quality",
            "coverage",
        ] {
            never_analyzed
                .as_object_mut()
                .expect("an object")
                .remove(field);
        }
        let mut codacy = FakeCodacy::new(vec![serde_json::json!({
            "data": [pull_request_67(), never_analyzed],
            "pagination": { "limit": 100, "total": 2 }
        })]);
        let (pull_requests, total) =
            fetch_pull_requests(&lathe(), PullRequestState::Open, &mut codacy.send())
                .expect("listing");
        assert_eq!(total, 2);
        let first = &pull_requests[0];
        assert_eq!(first.number, 67);
        assert_eq!(first.author, "coledeb");
        assert_eq!(first.up_to_standards, Some(false));
        assert_eq!(first.new_issues, Some(3));
        assert_eq!(first.delta_complexity, Some(91));
        assert_eq!(first.delta_clones, Some(31));
        assert_eq!(
            first.head_commit.as_deref(),
            Some("1d7e32672214206b00b0b51fd8a8a0a51104915c")
        );
        assert_eq!(first.failed_gates, vec!["New issues: at most 0 allowed"]);
        assert_eq!(first.not_analyzable, None);
        let second = &pull_requests[1];
        assert_eq!(second.up_to_standards, None);
        assert_eq!(second.not_analyzable.as_deref(), Some("Too big"));
        assert!(second.failed_gates.is_empty());
        assert_eq!(
            codacy.requests[0],
            (
                Method::Get,
                "/analysis/organizations/gh/paterschris/repositories/lathe/pull-requests?limit=100"
                    .to_string(),
                None
            )
        );

        let mut codacy = FakeCodacy::new(vec![serde_json::json!({ "data": [] })]);
        let (merged, total) =
            fetch_pull_requests(&lathe(), PullRequestState::Merged, &mut codacy.send())
                .expect("listing merged");
        assert!(merged.is_empty());
        assert_eq!(total, 0);
        assert!(codacy.requests[0].1.ends_with("?limit=100&search=merged"));
    }

    #[test]
    fn describes_failed_gates() {
        let gate = |gate: &str, threshold: f64, severity: Option<&str>| GateResult {
            gate: gate.to_string(),
            is_up_to_standards: false,
            expected_threshold: Some(GateThreshold {
                threshold: Some(threshold),
                minimum_severity: severity.map(str::to_string),
            }),
        };
        assert_eq!(
            describe_gate(&gate("securityIssueThreshold", 0.0, Some("Warning"))),
            "New security issues at Warning or above: at most 0 allowed"
        );
        assert_eq!(
            describe_gate(&gate("diffCoverageThreshold", 72.5, None)),
            "Coverage of changed lines: at least 72.5% required"
        );
        assert_eq!(
            describe_gate(&gate("somethingNew", 4.0, None)),
            "somethingNew: threshold 4"
        );
    }

    #[test]
    fn loads_the_issues_a_pull_request_adds() {
        let delta = |path: &str, line: u32| serde_json::json!({ "commitIssue": issue(path, line), "deltaType": "Added" });
        let mut codacy = FakeCodacy::new(vec![
            serde_json::json!({
                "analyzed": true,
                "data": [delta("a.rs", 3), delta("b.rs", 7)],
                "pagination": { "cursor": "next", "limit": 1000, "total": 3 }
            }),
            serde_json::json!({
                "analyzed": true,
                "data": [delta("c.rs", 1)],
                "pagination": { "limit": 1000, "total": 3 }
            }),
        ]);
        let loaded = fetch_pull_request_issues(&lathe(), 67, &mut codacy.send()).expect("issues");
        assert!(loaded.analyzed);
        assert_eq!(loaded.total, 3);
        assert_eq!(
            loaded
                .issues
                .iter()
                .map(|issue| (issue.file_path.as_str(), issue.line))
                .collect::<Vec<_>>(),
            vec![("a.rs", 3), ("b.rs", 7), ("c.rs", 1)]
        );
        let base =
            "/analysis/organizations/gh/paterschris/repositories/lathe/pull-requests/67/issues";
        assert_eq!(
            codacy.requests[0].1,
            format!("{base}?status=new&limit=1000")
        );
        assert_eq!(
            codacy.requests[1].1,
            format!("{base}?status=new&limit=1000&cursor=next")
        );

        let mut codacy =
            FakeCodacy::new(vec![serde_json::json!({ "analyzed": false, "data": [] })]);
        let pending = fetch_pull_request_issues(&lathe(), 67, &mut codacy.send()).expect("pending");
        assert!(!pending.analyzed);
        assert!(pending.issues.is_empty());
    }

    #[test]
    fn reanalyzes_a_commit() {
        let mut codacy = FakeCodacy::new(vec![serde_json::json!(null)]);
        reanalyze_commit(&lathe(), "1d7e326", &mut codacy.send()).expect("reanalyzing");
        assert_eq!(
            codacy.requests[0],
            (
                Method::Post,
                "/organizations/gh/paterschris/repositories/lathe/reanalyzeCommit".to_string(),
                Some(serde_json::json!({ "commitUuid": "1d7e326" }))
            )
        );
        assert_eq!(
            lathe().pull_request_web_url(67),
            "https://app.codacy.com/gh/paterschris/lathe/pull-requests/67/issues"
        );
    }

    #[test]
    fn reads_a_patterns_setup_and_disables_it() {
        let mut codacy = FakeCodacy::new(vec![
            serde_json::json!({ "data": {
                "enabled": true,
                "isCustom": false,
                "enabledBy": [{ "id": 177924, "name": "Default coding standard" }],
                "parameters": [],
                "patternDefinition": { "id": "Lizard_file-nloc-medium" }
            } }),
            serde_json::json!(null),
        ]);
        let tool = "76348462-84b3-409a-90d3-955e90abfb87";
        let setup = fetch_pattern(
            &lathe(),
            tool,
            "ESLint8_@typescript-eslint_no-shadow",
            &mut codacy.send(),
        )
        .expect("pattern");
        assert!(setup.enabled);
        assert_eq!(setup.standards, vec!["Default coding standard"]);
        assert_eq!(
            codacy.requests[0].1,
            format!(
                "/analysis/organizations/gh/paterschris/repositories/lathe/tools/{tool}/patterns/\
                 ESLint8_%40typescript-eslint_no-shadow"
            )
        );
        disable_pattern(
            &lathe(),
            tool,
            "Lizard_file-nloc-medium",
            &mut codacy.send(),
        )
        .expect("disabling");
        assert_eq!(
            codacy.requests[1],
            (
                Method::Patch,
                format!("/analysis/organizations/gh/paterschris/repositories/lathe/tools/{tool}"),
                Some(
                    serde_json::json!({ "patterns": [{ "id": "Lizard_file-nloc-medium", "enabled": false }] })
                )
            )
        );
    }

    #[test]
    fn ignores_a_file_or_says_why_not() {
        let mut codacy = FakeCodacy::new(vec![
            serde_json::json!({ "successful": [{ "path": "src/a.rs" }], "failed": [] }),
            serde_json::json!({ "successful": [], "failed": [{
                "path": "src/b.rs", "type": "file", "error": "AlreadyCovered",
                "message": "An organization rule already ignores it."
            }] }),
        ]);
        ignore_file(&lathe(), "src/a.rs", &mut codacy.send()).expect("ignoring");
        assert_eq!(
            codacy.requests[0].1,
            "/organizations/gh/paterschris/repositories/lathe/ignore-rules"
        );
        assert_eq!(
            codacy.requests[0]
                .2
                .as_ref()
                .map(|body| body["rules"][0]["type"].clone()),
            Some(serde_json::json!("file"))
        );
        assert_eq!(
            ignore_file(&lathe(), "src/b.rs", &mut codacy.send()),
            Err("An organization rule already ignores it.".to_string())
        );

        let mut conflict = |_: Method, _: &str, _: Option<&serde_json::Value>| {
            Err::<Vec<u8>, _>(CONFLICT.to_string())
        };
        let error = ignore_file(&lathe(), "src/c.rs", &mut conflict).expect_err("a conflict");
        assert!(error.contains("exclude_paths"), "{error}");
        assert_eq!(explain_http_error("status code 409"), CONFLICT);
    }

    #[test]
    fn reports_unexpected_responses() {
        let mut codacy = FakeCodacy::new(vec![serde_json::json!({ "message": "nope" })]);
        let error = fetch_issues(
            &lathe(),
            &Filters::default(),
            &mut codacy.send(),
            &mut |_, _| {},
        )
        .err()
        .expect("an error");
        assert!(error.contains("unexpected issue list"), "{error}");
    }
}
