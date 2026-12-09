use anyhow::{Context as _, Result};
use lsp_types::{
    CodeDescription, Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range, Url,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// codacy-cli writes `null` for lists it empties (it nulls `rules` on every
// run), so every list field treats `null` the same as a missing field.
fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct SarifLog {
    #[serde(default, deserialize_with = "null_as_empty")]
    runs: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    tool: Option<Tool>,
    #[serde(default, deserialize_with = "null_as_empty")]
    results: Vec<SarifResult>,
    /// Bases that `uriBaseId`s in this run's locations refer to.
    #[serde(default)]
    original_uri_base_ids: Option<HashMap<String, ArtifactLocation>>,
}

#[derive(Deserialize)]
struct Tool {
    driver: Driver,
}

#[derive(Deserialize)]
struct Driver {
    name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rule {
    id: String,
    help_uri: Option<String>,
    default_configuration: Option<RuleConfiguration>,
}

#[derive(Deserialize)]
struct RuleConfiguration {
    level: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult {
    rule_id: Option<String>,
    level: Option<String>,
    message: Option<Message>,
    #[serde(default, deserialize_with = "null_as_empty")]
    locations: Vec<Location>,
}

#[derive(Deserialize)]
struct Message {
    text: Option<String>,
    markdown: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Location {
    physical_location: Option<PhysicalLocation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhysicalLocation {
    artifact_location: Option<ArtifactLocation>,
    region: Option<Region>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactLocation {
    uri: Option<String>,
    uri_base_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Region {
    start_line: Option<u32>,
    start_column: Option<u32>,
    end_line: Option<u32>,
    end_column: Option<u32>,
}

/// A file a report is read for, with its text, used to find line ends for
/// regions that leave the end column out.
pub struct Target<'a> {
    pub path: &'a Path,
    pub text: &'a str,
}

pub struct ParsedFiles {
    /// One entry per target, in the order given, including targets with no
    /// results so their old diagnostics can be cleared.
    pub diagnostics: Vec<Vec<Diagnostic>>,
    pub skipped_runs: Vec<String>,
}

/// Converts a SARIF report into diagnostics for each target, ignoring results
/// about other files. `working_directory` is where codacy-cli ran, which
/// relative URIs are resolved against.
pub fn diagnostics_for_files(
    sarif: &[u8],
    working_directory: &Path,
    targets: &[Target],
) -> Result<ParsedFiles> {
    let log: SarifLog = serde_json::from_slice(sarif).context("parsing SARIF report")?;
    let target_indexes: HashMap<PathBuf, usize> = targets
        .iter()
        .enumerate()
        .map(|(index, target)| (normalize(target.path), index))
        .collect();
    let line_lengths: Vec<Vec<u32>> = targets
        .iter()
        .map(|target| {
            target
                .text
                .lines()
                .map(|line| line.encode_utf16().count() as u32)
                .collect()
        })
        .collect();

    let mut diagnostics = vec![Vec::new(); targets.len()];
    let mut skipped_runs = Vec::new();
    for (index, run) in log.runs.into_iter().enumerate() {
        let run: Run = match serde_json::from_value(run) {
            Ok(run) => run,
            Err(error) => {
                skipped_runs.push(format!("run {index}: {error}"));
                continue;
            }
        };
        let tool_name = run
            .tool
            .as_ref()
            .map(|tool| tool.driver.name.clone())
            .unwrap_or_else(|| "codacy".to_string());
        let rules: HashMap<&str, &Rule> = run
            .tool
            .iter()
            .flat_map(|tool| tool.driver.rules.iter())
            .map(|rule| (rule.id.as_str(), rule))
            .collect();

        for result in &run.results {
            let Some(physical) = result
                .locations
                .first()
                .and_then(|location| location.physical_location.as_ref())
            else {
                continue;
            };
            let Some(artifact) = physical.artifact_location.as_ref() else {
                continue;
            };
            let Some(uri) = artifact.uri.as_deref() else {
                continue;
            };
            let base = artifact
                .uri_base_id
                .as_deref()
                .and_then(|id| run.original_uri_base_ids.as_ref()?.get(id)?.uri.as_deref());
            let Some(path) = resolve_uri(uri, base, working_directory) else {
                continue;
            };
            let Some(&target_index) = target_indexes.get(&normalize(&path)) else {
                continue;
            };

            let rule = result.rule_id.as_deref().and_then(|id| rules.get(id));
            let level = result.level.as_deref().or_else(|| {
                rule.and_then(|rule| rule.default_configuration.as_ref())
                    .and_then(|configuration| configuration.level.as_deref())
            });
            let message = result
                .message
                .as_ref()
                .and_then(|message| message.text.clone().or_else(|| message.markdown.clone()))
                .map(|message| tidy_message(&message))
                .filter(|message| !message.is_empty())
                .or_else(|| result.rule_id.clone())
                .unwrap_or_else(|| "Codacy issue".to_string());

            diagnostics[target_index].push(Diagnostic {
                range: region_to_range(physical.region.as_ref(), &line_lengths[target_index]),
                severity: Some(severity(level)),
                code: result
                    .rule_id
                    .as_deref()
                    .map(|id| NumberOrString::String(display_rule_id(id).to_string())),
                code_description: rule
                    .and_then(|rule| rule.help_uri.as_deref())
                    .and_then(|href| Url::parse(href).ok())
                    .map(|href| CodeDescription { href }),
                source: Some(format!("{tool_name} (Codacy)")),
                message,
                ..Diagnostic::default()
            });
        }
    }

    Ok(ParsedFiles {
        diagnostics,
        skipped_runs,
    })
}

/// Trivy puts bookkeeping lines (`Artifact: /file`, an empty `Type:`) before
/// the actual finding, so the first line, which editors show, says nothing.
/// Drops those, keeping the rest in order.
fn tidy_message(message: &str) -> String {
    message
        .lines()
        .filter(|line| {
            let line = line.trim();
            !(line.starts_with("Artifact:") || line == "Type:")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Opengrep names rules after the path of the config file they came from,
/// which for codacy-cli is always `.codacy/tools-configs/`.
fn display_rule_id(id: &str) -> &str {
    id.strip_prefix("codacy.tools-configs.").unwrap_or(id)
}

/// Resolves a location's URI against its `uriBaseId`'s base when it has one,
/// and against the directory codacy-cli ran in otherwise.
fn resolve_uri(uri: &str, base: Option<&str>, working_directory: &Path) -> Option<PathBuf> {
    if uri.starts_with("file:") {
        return Url::parse(uri).ok()?.to_file_path().ok();
    }
    if let Some(base) = base.and_then(|base| Url::parse(base).ok()) {
        // Trivy scanning one file names the file itself as the base, with a
        // trailing slash, and the result as `/<file name>`.
        let base_path = Url::parse(base.as_str().trim_end_matches('/'))
            .ok()?
            .to_file_path()
            .ok()?;
        if base_path.is_file() {
            return Some(base_path);
        }
        let mut base = base;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        return base
            .join(uri.trim_start_matches('/'))
            .ok()?
            .to_file_path()
            .ok();
    }
    // Relative SARIF URIs are percent-encoded like any URI reference, so join
    // them as URLs instead of as paths to decode them.
    let base = Url::from_directory_path(working_directory).ok()?;
    base.join(uri).ok()?.to_file_path().ok()
}

fn normalize(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn severity(level: Option<&str>) -> DiagnosticSeverity {
    match level {
        Some("error") => DiagnosticSeverity::ERROR,
        Some("note") => DiagnosticSeverity::INFORMATION,
        Some("none") => DiagnosticSeverity::HINT,
        // SARIF's default level is "warning".
        _ => DiagnosticSeverity::WARNING,
    }
}

/// SARIF lines and columns are 1-based and columns count UTF-16 code units by
/// default, which matches LSP's default encoding once shifted to 0-based. A
/// missing end column means the end of the line.
fn region_to_range(region: Option<&Region>, line_lengths: &[u32]) -> Range {
    let last_line = line_lengths.len().saturating_sub(1) as u32;
    let line_length = |line: u32| line_lengths.get(line as usize).copied().unwrap_or(0);

    let start_line = region
        .and_then(|region| region.start_line)
        .unwrap_or(1)
        .saturating_sub(1)
        .min(last_line);
    let start_character = region
        .and_then(|region| region.start_column)
        .unwrap_or(1)
        .saturating_sub(1)
        .min(line_length(start_line));
    let end_line = region
        .and_then(|region| region.end_line)
        .map(|line| line.saturating_sub(1))
        .unwrap_or(start_line)
        .clamp(start_line, last_line);
    let end_character = match region.and_then(|region| region.end_column) {
        Some(column) => column.saturating_sub(1).min(line_length(end_line)),
        None => line_length(end_line),
    };
    let end_character = if end_line == start_line {
        end_character.max(start_character)
    } else {
        end_character
    };
    // A zero-width range (Trivy reports secrets as column 1 to 1) has nothing
    // for the editor to underline; mark the rest of the line instead.
    let end_character = if end_line == start_line && end_character == start_character {
        line_length(start_line).max(start_character)
    } else {
        end_character
    };

    Range {
        start: Position::new(start_line, start_character),
        end: Position::new(end_line, end_character),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Parsed {
        diagnostics: Vec<Diagnostic>,
        skipped_runs: Vec<String>,
    }

    fn diagnostics_for_file(
        sarif: &[u8],
        working_directory: &Path,
        target: &Path,
        text: &str,
    ) -> Result<Parsed> {
        let mut parsed =
            diagnostics_for_files(sarif, working_directory, &[Target { path: target, text }])?;
        Ok(Parsed {
            diagnostics: parsed.diagnostics.pop().unwrap_or_default(),
            skipped_runs: parsed.skipped_runs,
        })
    }

    fn report(runs: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "version": "2.1.0", "runs": runs }))
            .expect("serializing test report")
    }

    #[test]
    fn keeps_only_results_for_the_target_file() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("creating src");
        fs::write(root.join("src/app.js"), "let a = 1;\nlet b = 2;\n").expect("writing file");
        fs::write(root.join("src/other.js"), "x\n").expect("writing file");
        let absolute = Url::from_file_path(root.join("src/app.js")).expect("file url");

        let sarif = report(serde_json::json!([
            {
                "tool": { "driver": { "name": "eslint", "rules": [
                    { "id": "no-unused-vars", "helpUri": "https://eslint.org/docs/rules/no-unused-vars" }
                ] } },
                "results": [
                    {
                        "ruleId": "no-unused-vars",
                        "level": "error",
                        "message": { "text": "'a' is assigned a value but never used." },
                        "locations": [{ "physicalLocation": {
                            "artifactLocation": { "uri": absolute.as_str() },
                            "region": { "startLine": 1, "startColumn": 5, "endLine": 1, "endColumn": 6 }
                        } }]
                    },
                    {
                        "ruleId": "no-unused-vars",
                        "message": { "text": "other file" },
                        "locations": [{ "physicalLocation": {
                            "artifactLocation": { "uri": "src/other.js" },
                            "region": { "startLine": 1 }
                        } }]
                    }
                ]
            },
            {
                "tool": { "driver": { "name": "Pylint" } },
                "results": [{
                    "ruleId": "C0114",
                    "level": "note",
                    "message": { "text": "relative uri" },
                    "locations": [{ "physicalLocation": {
                        "artifactLocation": { "uri": "./src/app.js" },
                        "region": { "startLine": 2 }
                    } }]
                }]
            }
        ]));

        let parsed = diagnostics_for_file(
            &sarif,
            root,
            &root.join("src/app.js"),
            "let a = 1;\nlet b = 2;\n",
        )
        .expect("parsing report");
        assert!(parsed.skipped_runs.is_empty());
        assert_eq!(parsed.diagnostics.len(), 2);

        let first = &parsed.diagnostics[0];
        assert_eq!(
            first.range,
            Range::new(Position::new(0, 4), Position::new(0, 5))
        );
        assert_eq!(first.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(first.source.as_deref(), Some("eslint (Codacy)"));
        assert_eq!(
            first
                .code_description
                .as_ref()
                .map(|description| description.href.as_str()),
            Some("https://eslint.org/docs/rules/no-unused-vars")
        );

        let second = &parsed.diagnostics[1];
        assert_eq!(
            second.range,
            Range::new(Position::new(1, 0), Position::new(1, 10))
        );
        assert_eq!(second.severity, Some(DiagnosticSeverity::INFORMATION));
    }

    #[test]
    fn accepts_null_lists_from_codacy_cli() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path();
        fs::write(root.join("app.js"), "function f(a) {}\n").expect("writing file");
        let absolute = Url::from_file_path(root.join("app.js")).expect("file url");
        let sarif = report(serde_json::json!([
            { "tool": { "driver": { "name": "Lizard", "rules": null } }, "results": null },
            {
                "tool": { "driver": { "name": "ESLint", "rules": null } },
                "results": [{
                    "level": "error",
                    "ruleId": "no-unused-vars",
                    "ruleIndex": 0,
                    "message": { "text": "'f' is defined but never used." },
                    "locations": [{ "physicalLocation": {
                        "artifactLocation": { "index": 0, "uri": absolute.as_str() },
                        "region": { "endColumn": 11, "endLine": 1, "startColumn": 10, "startLine": 1 }
                    } }]
                }]
            }
        ]));
        let parsed = diagnostics_for_file(&sarif, root, &root.join("app.js"), "function f(a) {}\n")
            .expect("parsing report");
        assert!(parsed.skipped_runs.is_empty(), "{:?}", parsed.skipped_runs);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].range,
            Range::new(Position::new(0, 9), Position::new(0, 10))
        );
    }

    #[test]
    fn trims_the_opengrep_config_path_from_rule_ids() {
        assert_eq!(
            display_rule_id("codacy.tools-configs.rust.lang.security.unsafe-usage.unsafe-usage"),
            "rust.lang.security.unsafe-usage.unsafe-usage"
        );
        assert_eq!(display_rule_id("no-unused-vars"), "no-unused-vars");
    }

    #[test]
    fn splits_one_report_across_several_files() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path();
        fs::write(root.join("a.js"), "let a;\n").expect("writing file");
        fs::write(root.join("b.js"), "let b;\nlet c;\n").expect("writing file");
        fs::write(root.join("clean.js"), "ok\n").expect("writing file");
        let result = |uri: &str, line: u32| {
            serde_json::json!({
                "ruleId": "no-unused-vars",
                "message": { "text": format!("{uri}:{line}") },
                "locations": [{ "physicalLocation": {
                    "artifactLocation": { "uri": uri },
                    "region": { "startLine": line }
                } }]
            })
        };
        let sarif = report(serde_json::json!([{
            "tool": { "driver": { "name": "ESLint", "rules": null } },
            "results": [result("a.js", 1), result("b.js", 2), result("b.js", 1), result("gone.js", 1)]
        }]));
        let a = root.join("a.js");
        let b = root.join("b.js");
        let clean = root.join("clean.js");
        let parsed = diagnostics_for_files(
            &sarif,
            root,
            &[
                Target {
                    path: &a,
                    text: "let a;\n",
                },
                Target {
                    path: &b,
                    text: "let b;\nlet c;\n",
                },
                Target {
                    path: &clean,
                    text: "ok\n",
                },
            ],
        )
        .expect("parsing report");
        let messages = parsed
            .diagnostics
            .iter()
            .map(|diagnostics| {
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.message.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                vec!["a.js:1".to_string()],
                vec!["b.js:2".to_string(), "b.js:1".to_string()],
                Vec::new(),
            ]
        );
    }

    #[test]
    fn resolves_uris_against_their_base_ids() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("creating src");
        fs::write(root.join("secret.js"), "let token;\n").expect("writing file");
        fs::write(root.join("src/deep.js"), "let token;\n").expect("writing file");
        let file_base = format!(
            "{}/",
            Url::from_file_path(root.join("secret.js")).expect("file url")
        );
        let directory_base = Url::from_directory_path(root).expect("directory url");
        let trivy_run = |base: &str, uri: &str| {
            serde_json::json!({
                "tool": { "driver": { "name": "Trivy", "rules": null } },
                "originalUriBaseIds": { "ROOTPATH": { "uri": base } },
                "results": [{
                    "ruleId": "github-pat",
                    "level": "error",
                    "message": { "text": "GitHub Personal Access Token" },
                    "locations": [{ "physicalLocation": {
                        "artifactLocation": { "uri": uri, "uriBaseId": "ROOTPATH" },
                        "region": { "startLine": 1, "startColumn": 5, "endLine": 1, "endColumn": 10 }
                    } }]
                }]
            })
        };
        let sarif = report(serde_json::json!([
            // What Trivy writes when scanning one file.
            trivy_run(&file_base, "/secret.js"),
            // And when scanning a directory.
            trivy_run(directory_base.as_str(), "/src/deep.js"),
        ]));
        let secret = root.join("secret.js");
        let deep = root.join("src/deep.js");
        let parsed = diagnostics_for_files(
            &sarif,
            &root.join("elsewhere"),
            &[
                Target {
                    path: &secret,
                    text: "let token;\n",
                },
                Target {
                    path: &deep,
                    text: "let token;\n",
                },
            ],
        )
        .expect("parsing report");
        assert_eq!(parsed.diagnostics[0].len(), 1);
        assert_eq!(parsed.diagnostics[1].len(), 1);
        assert_eq!(
            parsed.diagnostics[0][0].source.as_deref(),
            Some("Trivy (Codacy)")
        );
    }

    #[test]
    fn tidies_trivy_messages_and_widens_empty_ranges() {
        assert_eq!(
            tidy_message(
                "Artifact: /secret.js\nType: \nSecret GitHub Personal Access Token\nSeverity: CRITICAL\nMatch: const token = \"****\";"
            ),
            "Secret GitHub Personal Access Token\nSeverity: CRITICAL\nMatch: const token = \"****\";"
        );
        assert_eq!(tidy_message("Unused import os"), "Unused import os");

        let lengths = [20, 5];
        let zero_width = Region {
            start_line: Some(1),
            start_column: Some(1),
            end_line: Some(1),
            end_column: Some(1),
        };
        assert_eq!(
            region_to_range(Some(&zero_width), &lengths),
            Range::new(Position::new(0, 0), Position::new(0, 20))
        );
    }

    #[test]
    fn clamps_regions_past_the_end_of_the_file() {
        let lengths = [3, 5];
        let region = Region {
            start_line: Some(9),
            start_column: Some(40),
            end_line: None,
            end_column: None,
        };
        assert_eq!(
            region_to_range(Some(&region), &lengths),
            Range::new(Position::new(1, 5), Position::new(1, 5))
        );
    }

    #[test]
    fn skips_malformed_runs_but_keeps_the_rest() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path();
        fs::write(root.join("a.py"), "import os\n").expect("writing file");
        let sarif = report(serde_json::json!([
            { "tool": "not an object", "results": [] },
            {
                "tool": { "driver": { "name": "Pylint" } },
                "results": [{
                    "message": { "text": "unused import" },
                    "locations": [{ "physicalLocation": { "artifactLocation": { "uri": "a.py" } } }]
                }]
            }
        ]));
        let parsed = diagnostics_for_file(&sarif, root, &root.join("a.py"), "import os\n")
            .expect("parsing report");
        assert_eq!(parsed.skipped_runs.len(), 1);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].severity,
            Some(DiagnosticSeverity::WARNING)
        );
    }
}
