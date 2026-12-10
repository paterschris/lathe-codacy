//! The first message of an agent thread that resolves Codacy issues: what
//! each issue is, where it is, and how the agent should work on it.

/// Most issues one thread is asked to work through. A file with more gets
/// the first ones and a note about the rest.
pub const MAX_ISSUES_PER_THREAD: usize = 50;
const MAX_TITLE_CHARS: usize = 100;

/// One issue, wherever it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueContext {
    /// The file's path within the project.
    pub path: String,
    pub line: u32,
    pub column: Option<u32>,
    pub message: String,
    /// "Error", "Warning", "High"...
    pub severity: String,
    /// The tool that found it, such as "ESLint" or "Opengrep".
    pub tool: Option<String>,
    /// The tool's rule or Codacy's pattern id.
    pub rule: Option<String>,
    /// Codacy's category, such as "Security" (Cloud issues only).
    pub category: Option<String>,
    /// The code on the line when it was analyzed (Cloud issues only).
    pub line_text: Option<String>,
    /// Where the rule is explained.
    pub rule_url: Option<String>,
}

/// Where the issues were found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The Codacy language server's analysis of the files on disk.
    Local,
    /// Codacy Cloud's analysis of a commit, which the files may have moved
    /// on from.
    Cloud {
        repository: String,
        commit: Option<String>,
        branch: Option<String>,
    },
}

pub struct Thread {
    pub title: String,
    pub prompt: String,
}

/// A thread that resolves `issues`, all in one file of the project at
/// `project_root`.
pub fn thread(project_root: &str, source: &Source, issues: &[IssueContext]) -> Option<Thread> {
    let first = issues.first()?;
    let file_name = first.path.rsplit('/').next().unwrap_or(&first.path);
    let title = match issues {
        [only] => format!(
            "Fix {}: {}",
            file_location(file_name, only),
            only.rule
                .as_deref()
                .map(short_rule)
                .unwrap_or("Codacy issue")
        ),
        _ => format!("Fix {} Codacy issues in {file_name}", issues.len()),
    };
    Some(Thread {
        title: truncate(&title, MAX_TITLE_CHARS),
        prompt: prompt(project_root, source, issues),
    })
}

fn file_location(file_name: &str, issue: &IssueContext) -> String {
    format!("{file_name}:{}", issue.line)
}

/// The last part of a dotted or slashed rule id, which says the most:
/// `Semgrep_rust.lang.security.unsafe-usage.unsafe-usage` to `unsafe-usage`.
pub fn short_rule(rule: &str) -> &str {
    rule.rsplit(['.', '/'])
        .find(|part| !part.is_empty())
        .unwrap_or(rule)
}

fn prompt(project_root: &str, source: &Source, issues: &[IssueContext]) -> String {
    let first = &issues[0];
    let shown = &issues[..issues.len().min(MAX_ISSUES_PER_THREAD)];
    let absolute_path = format!("{}/{}", project_root.trim_end_matches('/'), first.path);

    let mut lines = Vec::new();
    lines.push(match (shown.len(), source) {
        (1, Source::Local) => "Fix this issue that Codacy's analysis found.".to_string(),
        (1, Source::Cloud { repository, .. }) => {
            format!("Fix this issue that Codacy Cloud reports for {repository}.")
        }
        (_, Source::Local) => format!(
            "Fix these {} issues that Codacy's analysis found in one file.",
            issues.len()
        ),
        (_, Source::Cloud { repository, .. }) => format!(
            "Fix these {} issues that Codacy Cloud reports in one file of {repository}.",
            issues.len()
        ),
    });
    lines.push(String::new());
    lines.push(format!("File: {} ({absolute_path})", first.path));
    match source {
        Source::Local => lines.push(
            "These come from analyzing the file as it is on disk now, so the line numbers are \
             current."
                .to_string(),
        ),
        Source::Cloud { commit, branch, .. } => {
            let analyzed = match (commit, branch) {
                (Some(commit), Some(branch)) => {
                    format!("commit {} on {branch}", short_commit(commit))
                }
                (Some(commit), None) => format!("commit {}", short_commit(commit)),
                _ => "an earlier commit".to_string(),
            };
            lines.push(format!(
                "Codacy Cloud found these when it analyzed {analyzed}. If the file has changed \
                 since, the line numbers may be off: find each issue by its code instead."
            ));
        }
    }
    lines.push(String::new());

    for (index, issue) in shown.iter().enumerate() {
        if shown.len() > 1 {
            lines.push(format!("{}. {}", index + 1, describe_position(issue)));
        } else {
            lines.push(describe_position(issue));
        }
        lines.extend(
            describe_issue(issue)
                .into_iter()
                .map(|line| format!("   {line}")),
        );
    }
    if issues.len() > shown.len() {
        lines.push(format!(
            "...and {} more in this file. Work through the ones above first.",
            issues.len() - shown.len()
        ));
    }

    lines.push(String::new());
    lines.push("How to work on it:".to_string());
    lines.push(
        "- Read the surrounding code first, and fix the underlying problem with the smallest \
         change that does it, in the file's existing style."
            .to_string(),
    );
    lines.push(
        "- If an issue is a false positive, or fixing it would change behavior in a way I should \
         decide on, leave that code alone and tell me why."
            .to_string(),
    );
    lines.push(
        "- Don't silence an issue with a suppression comment, an allow attribute or a Codacy \
         configuration change unless I ask."
            .to_string(),
    );
    lines.push("- Build the code you changed and run the tests that cover it.".to_string());
    if *source == Source::Local {
        lines.push(format!(
            "- To check that an issue is gone, run `codacy-cli analyze {}` from the folder that \
             contains `.codacy` (if codacy-cli is installed).",
            first.path
        ));
    }
    lines.push(
        "- Don't commit or push. When you're done, tell me what you changed for each issue, and \
         which you left alone and why."
            .to_string(),
    );
    lines.join("\n")
}

fn describe_position(issue: &IssueContext) -> String {
    let position = match issue.column {
        Some(column) => format!("Line {}, column {column}", issue.line),
        None => format!("Line {}", issue.line),
    };
    let first_line = issue.message.lines().next().unwrap_or_default();
    format!("{position}: {first_line}")
}

fn describe_issue(issue: &IssueContext) -> Vec<String> {
    let mut lines = Vec::new();
    // Messages can run several lines; the first is already shown.
    let rest = issue.message.lines().skip(1).collect::<Vec<_>>();
    if !rest.is_empty() {
        lines.push(rest.join(" ").trim().to_string());
    }
    let mut kind = vec![format!("Severity: {}", issue.severity)];
    if let Some(category) = &issue.category {
        kind.push(format!("category: {category}"));
    }
    if let Some(tool) = &issue.tool {
        kind.push(format!("tool: {tool}"));
    }
    lines.push(kind.join(", "));
    if let Some(rule) = &issue.rule {
        lines.push(match &issue.rule_url {
            Some(url) => format!("Rule: {rule} ({url})"),
            None => format!("Rule: {rule}"),
        });
    }
    if let Some(code) = issue
        .line_text
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        lines.push(format!("Code: `{}`", truncate(code, 200).replace('`', "'")));
    }
    lines
}

/// What a group thread covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Group {
    /// Every issue from one rule (Codacy pattern id).
    Rule(String),
    /// Every issue in one Codacy category, such as "Security".
    Category(String),
}

/// How much of the prompt the list of locations may take. Lathe accepts
/// prompts up to 100,000 characters; this leaves room for the rest.
const LOCATION_BUDGET_CHARS: usize = 60_000;

/// A thread for the next batch of a rule's or category's issues. `issues`
/// are the group's issues not sent to an agent yet, sorted by file then line,
/// and `total` is how many the group has in all. Returns the thread and how
/// many of `issues` (a prefix) it covers: whole files, until the prompt would
/// grow too long.
pub fn group_thread(
    project_root: &str,
    source: &Source,
    group: &Group,
    issues: &[IssueContext],
    total: usize,
) -> Option<(Thread, usize)> {
    if issues.is_empty() {
        return None;
    }
    let covered = batch_size(issues);
    let batch = &issues[..covered];
    let sent_before = total.saturating_sub(issues.len());
    let whole_group = sent_before == 0 && covered == issues.len();
    let files = count_files(batch);

    let name = match group {
        Group::Rule(rule) => short_rule(rule).to_string(),
        Group::Category(category) => category.clone(),
    };
    let title = if whole_group {
        format!(
            "Fix {} {name} issues in {}",
            batch.len(),
            plural(files, "file")
        )
    } else {
        format!(
            "Fix {name} issues {}–{} of {total}",
            sent_before + 1,
            sent_before + batch.len()
        )
    };

    let mut lines = Vec::new();
    let place = match source {
        Source::Local => "in this project".to_string(),
        Source::Cloud { repository, .. } => format!("in {repository}"),
    };
    lines.push(match group {
        Group::Rule(_) => format!("Fix the issues one Codacy rule flags {place}."),
        Group::Category(category) => {
            format!("Fix the issues in Codacy's {category} category {place}.")
        }
    });
    lines.push(String::new());
    if let Source::Cloud { commit, branch, .. } = source {
        let analyzed = match (commit, branch) {
            (Some(commit), Some(branch)) => format!("commit {} on {branch}", short_commit(commit)),
            (Some(commit), None) => format!("commit {}", short_commit(commit)),
            _ => "an earlier commit".to_string(),
        };
        lines.push(format!(
            "Codacy Cloud found these when it analyzed {analyzed}. Where files have changed \
             since, line numbers may be off: find each issue by its code instead."
        ));
    }
    lines.push(format!(
        "Project folder: {}",
        project_root.trim_end_matches('/')
    ));
    if whole_group {
        lines.push(format!(
            "This covers all {} of them, in {}.",
            batch.len(),
            plural(files, "file")
        ));
    } else {
        lines.push(format!(
            "There are {total} in all, too many for one thread. This thread covers issues {}–{} \
             ({} in {}); others cover the rest, so only work on the ones listed here.",
            sent_before + 1,
            sent_before + batch.len(),
            batch.len(),
            plural(files, "file")
        ));
    }

    for (rule, rule_issues) in by_rule(batch) {
        lines.push(String::new());
        lines.extend(describe_rule(rule, &rule_issues));
        lines.push(format!(
            "Where ({} in {}):",
            plural(rule_issues.len(), "issue"),
            plural(count_files_of(&rule_issues), "file")
        ));
        lines.extend(locations(&rule_issues));
    }

    lines.push(String::new());
    lines.push("How to work on it:".to_string());
    lines.push(match group {
        Group::Rule(_) => "- These all come from one rule. Work out the right way to fix it, then \
                           apply that the same way everywhere, unless a case clearly needs \
                           something else."
            .to_string(),
        Group::Category(_) => "- Take one rule at a time. Work out the right way to fix each \
                               rule, then apply it the same way to all of its issues."
            .to_string(),
    });
    lines.push(
        "- Read the surrounding code before changing it, and make the smallest change that fixes \
         the underlying problem, in each file's existing style."
            .to_string(),
    );
    lines.push(
        "- Some flagged code may be fine as it is. Leave those alone and list them with the \
         reason, rather than changing code that doesn't need it."
            .to_string(),
    );
    lines.push(
        "- Don't silence issues with suppression comments, allow attributes or Codacy \
         configuration changes unless I ask."
            .to_string(),
    );
    lines.push(
        "- Go file by file in the order listed. If it's more than you can do well in one go, \
         stop at the end of a file and tell me which files you finished."
            .to_string(),
    );
    lines.push("- Build what you changed and run the tests that cover it.".to_string());
    lines.push(
        "- Don't commit or push. When you're done, summarize what you changed and what you left \
         alone and why."
            .to_string(),
    );

    Some((
        Thread {
            title: truncate(&title, MAX_TITLE_CHARS),
            prompt: lines.join("\n"),
        },
        covered,
    ))
}

/// How many of `issues` fit in one thread: whole files, until the locations
/// would pass [`LOCATION_BUDGET_CHARS`], and at least the first file's worth
/// (cut short if even that is too long).
fn batch_size(issues: &[IssueContext]) -> usize {
    let mut used = 0;
    let mut covered = 0;
    let mut start = 0;
    while start < issues.len() {
        let path = &issues[start].path;
        let end = issues[start..]
            .iter()
            .position(|issue| &issue.path != path)
            .map_or(issues.len(), |offset| start + offset);
        let cost = issues[start..end].iter().map(location_cost).sum::<usize>() + path.len() + 8;
        if used + cost > LOCATION_BUDGET_CHARS {
            if covered == 0 {
                // One enormous file: as many of its issues as fit.
                let mut partial = 0;
                for issue in &issues[start..end] {
                    used += location_cost(issue);
                    if used > LOCATION_BUDGET_CHARS {
                        break;
                    }
                    partial += 1;
                }
                return partial.max(1);
            }
            break;
        }
        used += cost;
        covered = end;
        start = end;
    }
    covered.max(1)
}

/// Roughly what an issue adds to the locations list.
fn location_cost(issue: &IssueContext) -> usize {
    12 + issue.message.lines().next().map_or(0, str::len).min(160)
        + issue
            .line_text
            .as_deref()
            .map_or(0, |code| code.trim().len().min(120))
}

fn count_files(issues: &[IssueContext]) -> usize {
    issues
        .iter()
        .map(|issue| issue.path.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

fn count_files_of(issues: &[&IssueContext]) -> usize {
    issues
        .iter()
        .map(|issue| issue.path.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// Issues by rule, most issues first, keeping each rule's file-then-line
/// order.
fn by_rule(issues: &[IssueContext]) -> Vec<(&str, Vec<&IssueContext>)> {
    let mut rules = std::collections::BTreeMap::<&str, Vec<&IssueContext>>::new();
    for issue in issues {
        rules
            .entry(issue.rule.as_deref().unwrap_or("unknown rule"))
            .or_default()
            .push(issue);
    }
    let mut rules = rules.into_iter().collect::<Vec<_>>();
    rules.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
    rules
}

/// The message most of a rule's issues share, if one does.
fn common_message<'a>(issues: &[&'a IssueContext]) -> Option<&'a str> {
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for issue in issues {
        *counts.entry(issue.message.as_str()).or_default() += 1;
    }
    let (message, count) = counts.into_iter().max_by_key(|(_, count)| *count)?;
    (count * 2 > issues.len()).then_some(message)
}

fn describe_rule(rule: &str, issues: &[&IssueContext]) -> Vec<String> {
    let first = issues[0];
    let mut kind = Vec::new();
    if let Some(tool) = &first.tool {
        kind.push(tool.clone());
    }
    if let Some(category) = &first.category {
        kind.push(format!("category {category}"));
    }
    let mut severities = issues
        .iter()
        .map(|issue| issue.severity.as_str())
        .collect::<Vec<_>>();
    severities.sort_unstable();
    severities.dedup();
    kind.push(format!("severity {}", severities.join("/")));
    let mut lines = vec![format!("Rule {} ({})", short_rule(rule), kind.join(", "))];
    lines.push(match &first.rule_url {
        Some(url) => format!("Full id: {rule} ({url})"),
        None => format!("Full id: {rule}"),
    });
    if let Some(message) = common_message(issues) {
        let first_line = message.lines().next().unwrap_or_default();
        lines.push(format!("It reports: {first_line}"));
    }
    lines
}

/// One line per file: `- path: 12, 40, 88` when the issues share the rule's
/// usual message and there's no code to show, otherwise the line, message and
/// code of each.
fn locations(issues: &[&IssueContext]) -> Vec<String> {
    let common = common_message(issues);
    let mut lines = Vec::new();
    let mut start = 0;
    while start < issues.len() {
        let path = &issues[start].path;
        let end = issues[start..]
            .iter()
            .position(|issue| &issue.path != path)
            .map_or(issues.len(), |offset| start + offset);
        let file = &issues[start..end];
        let plain = file.iter().all(|issue| {
            Some(issue.message.as_str()) == common
                && issue
                    .line_text
                    .as_deref()
                    .is_none_or(|code| code.trim().is_empty())
        });
        if plain {
            let numbers = file
                .iter()
                .map(|issue| issue.line.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("- {path}: {numbers}"));
        } else {
            lines.push(format!("- {path}"));
            for issue in file {
                let mut entry = format!("  - line {}", issue.line);
                if Some(issue.message.as_str()) != common {
                    let message = issue.message.lines().next().unwrap_or_default();
                    entry.push_str(&format!(": {}", truncate(message, 160)));
                }
                if let Some(code) = issue
                    .line_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                {
                    entry.push_str(&format!(" `{}`", truncate(code, 120).replace('`', "'")));
                }
                lines.push(entry);
            }
        }
        start = end;
    }
    lines
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn short_commit(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated = text.chars().take(max_chars - 1).collect::<String>();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloud_issue(line: u32) -> IssueContext {
        IssueContext {
            path: "crates/sqlez/src/connection.rs".to_string(),
            line,
            column: None,
            message: "Detected 'unsafe' usage, please audit for secure usage".to_string(),
            severity: "High".to_string(),
            tool: Some("Opengrep".to_string()),
            rule: Some("Semgrep_rust.lang.security.unsafe-usage.unsafe-usage".to_string()),
            category: Some("Security".to_string()),
            line_text: Some("        unsafe {".to_string()),
            rule_url: None,
        }
    }

    fn cloud() -> Source {
        Source::Cloud {
            repository: "paterschris/lathe".to_string(),
            commit: Some("ae96d1dfc9e5f1a2".to_string()),
            branch: Some("main".to_string()),
        }
    }

    #[test]
    fn one_cloud_issue_carries_everything_an_agent_needs() {
        let thread = thread("/work/lathe/", &cloud(), &[cloud_issue(274)]).unwrap();
        assert_eq!(thread.title, "Fix connection.rs:274: unsafe-usage");
        let prompt = thread.prompt;
        assert!(
            prompt.starts_with(
                "Fix this issue that Codacy Cloud reports for paterschris/lathe.\n\n\
             File: crates/sqlez/src/connection.rs (/work/lathe/crates/sqlez/src/connection.rs)\n\
             Codacy Cloud found these when it analyzed commit ae96d1dfc9 on main."
            ),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "Line 274: Detected 'unsafe' usage, please audit for secure usage\n   \
             Severity: High, category: Security, tool: Opengrep\n   \
             Rule: Semgrep_rust.lang.security.unsafe-usage.unsafe-usage\n   \
             Code: `unsafe {`"
            ),
            "{prompt}"
        );
        assert!(prompt.contains("Don't commit or push."));
        assert!(
            !prompt.contains("codacy-cli analyze"),
            "Cloud issues have no local check"
        );
    }

    #[test]
    fn local_issues_say_the_lines_are_current_and_how_to_check() {
        let issue = IssueContext {
            path: "src/app.js".to_string(),
            line: 2,
            column: Some(7),
            message: "'unused' is assigned a value but never used.".to_string(),
            severity: "Error".to_string(),
            tool: Some("ESLint".to_string()),
            rule: Some("no-unused-vars".to_string()),
            category: None,
            line_text: None,
            rule_url: Some("https://eslint.org/docs/rules/no-unused-vars".to_string()),
        };
        let thread = thread("/work/app", &Source::Local, &[issue]).unwrap();
        assert_eq!(thread.title, "Fix app.js:2: no-unused-vars");
        assert!(thread.prompt.contains("line numbers are current"));
        assert!(thread.prompt.contains("Line 2, column 7: 'unused'"));
        assert!(
            thread
                .prompt
                .contains("Rule: no-unused-vars (https://eslint.org/docs/rules/no-unused-vars)")
        );
        assert!(
            thread
                .prompt
                .contains("run `codacy-cli analyze src/app.js`")
        );
    }

    #[test]
    fn a_file_lists_its_issues_and_caps_them() {
        let issues = (1..=MAX_ISSUES_PER_THREAD as u32 + 3)
            .map(cloud_issue)
            .collect::<Vec<_>>();
        let thread = thread("/work/lathe", &cloud(), &issues).unwrap();
        assert_eq!(thread.title, "Fix 53 Codacy issues in connection.rs");
        assert!(thread.prompt.starts_with(
            "Fix these 53 issues that Codacy Cloud reports in one file of paterschris/lathe."
        ));
        assert!(thread.prompt.contains("\n1. Line 1: "));
        assert!(thread.prompt.contains("\n50. Line 50: "));
        assert!(!thread.prompt.contains("\n51. "));
        assert!(thread.prompt.contains("...and 3 more in this file."));
    }

    #[test]
    fn titles_stay_short_and_code_stays_quotable() {
        let mut issue = cloud_issue(1);
        issue.path = format!("{}.rs", "a".repeat(120));
        issue.line_text = Some("let s = `template`;".to_string());
        let thread = thread("/w", &cloud(), &[issue]).unwrap();
        assert_eq!(thread.title.chars().count(), MAX_TITLE_CHARS);
        assert!(thread.title.ends_with('…'));
        assert!(thread.prompt.contains("Code: `let s = 'template';`"));
        assert!(super::thread("/w", &cloud(), &[]).is_none());
    }

    fn rule_issue(path: &str, line: u32, message: &str) -> IssueContext {
        IssueContext {
            path: path.to_string(),
            line,
            column: None,
            message: message.to_string(),
            severity: "High".to_string(),
            tool: Some("Opengrep".to_string()),
            rule: Some("Semgrep_rust.lang.security.unsafe-usage.unsafe-usage".to_string()),
            category: Some("Security".to_string()),
            line_text: None,
            rule_url: None,
        }
    }

    #[test]
    fn a_rule_is_described_once_and_its_locations_listed_compactly() {
        let unsafe_usage = "Detected 'unsafe' usage, please audit for secure usage";
        let issues = vec![
            rule_issue("crates/a.rs", 12, unsafe_usage),
            rule_issue("crates/a.rs", 40, unsafe_usage),
            rule_issue("crates/b.rs", 7, unsafe_usage),
        ];
        let group = Group::Rule("Semgrep_rust.lang.security.unsafe-usage.unsafe-usage".to_string());
        let (thread, covered) = group_thread("/work/lathe", &cloud(), &group, &issues, 3).unwrap();
        assert_eq!(covered, 3);
        assert_eq!(thread.title, "Fix 3 unsafe-usage issues in 2 files");
        let prompt = thread.prompt;
        assert!(prompt.starts_with("Fix the issues one Codacy rule flags in paterschris/lathe."));
        assert!(prompt.contains("This covers all 3 of them, in 2 files."));
        assert!(
            prompt.contains(
                "Rule unsafe-usage (Opengrep, category Security, severity High)\n\
             Full id: Semgrep_rust.lang.security.unsafe-usage.unsafe-usage\n\
             It reports: Detected 'unsafe' usage, please audit for secure usage\n\
             Where (3 issues in 2 files):\n\
             - crates/a.rs: 12, 40\n\
             - crates/b.rs: 7"
            ),
            "{prompt}"
        );
        assert!(prompt.contains("apply that the same way everywhere"));
        assert_eq!(prompt.matches("Detected 'unsafe' usage").count(), 1);
    }

    #[test]
    fn differing_messages_and_code_are_listed_per_issue() {
        let mut issues = vec![
            rule_issue(
                "big.json",
                1,
                "File big.json has 2627 non-comment lines of code",
            ),
            rule_issue(
                "small.ts",
                1,
                "File small.ts has 525 non-comment lines of code",
            ),
        ];
        issues[1].line_text = Some("import x from 'y';".to_string());
        let (thread, _) = group_thread(
            "/w",
            &Source::Local,
            &Group::Category("Complexity".to_string()),
            &issues,
            2,
        )
        .unwrap();
        assert!(thread.prompt.contains(
            "- big.json\n  - line 1: File big.json has 2627 non-comment lines of code\n\
             - small.ts\n  - line 1: File small.ts has 525 non-comment lines of code `import x from 'y';`"
        ), "{}", thread.prompt);
        assert!(
            !thread.prompt.contains("It reports:"),
            "no message is shared"
        );
        assert!(thread.prompt.contains("Take one rule at a time."));
    }

    #[test]
    fn big_groups_go_out_in_batches_of_whole_files() {
        let message = "Detected 'unsafe' usage, please audit for secure usage";
        let issues = (0..3000)
            .map(|index| {
                let mut issue =
                    rule_issue(&format!("crates/file{:04}.rs", index / 3), index, message);
                issue.line_text =
                    Some("unsafe { std::env::set_var(\"GIT_CONFIG_GLOBAL\", \"\"); }".to_string());
                issue
            })
            .collect::<Vec<_>>();
        let group = Group::Rule("Semgrep_rust.lang.security.unsafe-usage.unsafe-usage".to_string());
        let (first, covered) = group_thread("/w", &cloud(), &group, &issues, 3000).unwrap();
        assert!(covered < 3000 && covered > 100, "{covered}");
        assert_eq!(covered % 3, 0, "stops at a file boundary");
        assert!(first.prompt.chars().count() < 100_000);
        assert_eq!(
            first.title,
            format!("Fix unsafe-usage issues 1–{covered} of 3000")
        );
        assert!(first.prompt.contains("only work on the ones listed here"));

        // The next batch picks up after what was sent.
        let (second, _) = group_thread("/w", &cloud(), &group, &issues[covered..], 3000).unwrap();
        assert!(
            second
                .title
                .starts_with(&format!("Fix unsafe-usage issues {}–", covered + 1))
        );
    }

    #[test]
    fn short_rules() {
        assert_eq!(
            short_rule("Semgrep_rust.lang.security.unsafe-usage.unsafe-usage"),
            "unsafe-usage"
        );
        assert_eq!(short_rule("no-unused-vars"), "no-unused-vars");
        assert_eq!(short_rule("rules/no-eval"), "no-eval");
    }
}
