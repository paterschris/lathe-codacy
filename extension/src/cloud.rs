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

    fn api_path(&self) -> String {
        format!(
            "/analysis/organizations/{}/{}/repositories/{}",
            self.provider,
            encode_path_segment(&self.organization),
            encode_path_segment(&self.name)
        )
    }

    pub fn web_url(&self) -> String {
        format!(
            "https://app.codacy.com/{}/{}/{}/issues",
            self.provider,
            encode_path_segment(&self.organization),
            encode_path_segment(&self.name)
        )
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

fn encode_path_segment(segment: &str) -> String {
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
        Issue {
            id: self.issue_id,
            file_path: self.file_path,
            line: self.line_number,
            message: self.message,
            level: self.pattern_info.level,
            category: self.pattern_info.category,
            tool: self.tool_info.map(|tool| tool.name).unwrap_or_default(),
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
        let git = capabilities
            .iter()
            .find(|capability| {
                capability["kind"].as_str() == Some("process:exec")
                    && capability["command"].as_str() == Some("git")
            })
            .expect("a process:exec capability for git");
        let allowed = git["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("string arg"))
            .collect::<Vec<_>>();
        let used = git_origin_arguments("/Users/me/my project");
        assert_eq!(allowed.len(), used.len());
        for (allowed, used) in allowed.iter().zip(used) {
            assert!(*allowed == "*" || *allowed == used, "{allowed} vs {used}");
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
