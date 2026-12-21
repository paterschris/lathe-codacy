//! What the panel's Setup checklist knows about each project folder: where
//! the language server and Codacy CLI came from, whether the folder has a
//! Codacy configuration, and whether Codacy Cloud answers for it.
//!
//! The extension only sees a folder while Lathe starts Codacy's language
//! server for it, so the server and CLI steps are recorded then. The
//! configuration is checked again whenever the checklist asks.

use std::cell::RefCell;
use std::collections::BTreeMap;
use zed_extension_api as zed;

/// One step's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Done; the text says how, such as where a binary came from.
    Done(String),
    /// Needs the user; the text says what's wrong.
    Needed(String),
    /// Not known yet.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub root: String,
    pub server: Step,
    pub cli: Step,
    pub configured: Step,
    pub cloud_access: Step,
    /// The user's shell PATH, for running `test`.
    path: Option<String>,
}

impl Folder {
    fn new(root: &str) -> Self {
        Self {
            root: root.to_string(),
            server: Step::Unknown,
            cli: Step::Unknown,
            configured: Step::Unknown,
            cloud_access: Step::Unknown,
            path: None,
        }
    }

    pub fn name(&self) -> &str {
        self.root
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&self.root)
    }

    /// Whether local analysis works here: the steps Codacy Cloud doesn't
    /// need.
    pub fn local_ready(&self) -> bool {
        [&self.server, &self.cli, &self.configured]
            .iter()
            .all(|step| matches!(step, Step::Done(_)))
    }
}

thread_local! {
    static FOLDERS: RefCell<BTreeMap<String, Folder>> = const { RefCell::new(BTreeMap::new()) };
    /// The folders open in the Lathe window the user is working in. The
    /// panel is shared by every window, so it shows only these.
    static WINDOW: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Records the folders open in the active Lathe window. Empty means Lathe
/// didn't say, such as for a remote project, and then every folder shows.
pub fn set_window_folders(folders: Vec<String>) {
    WINDOW.with(|window| {
        *window.borrow_mut() = folders
            .into_iter()
            .map(|folder| folder.trim_end_matches('/').to_string())
            .collect();
    });
}

/// Whether `path` is in, or is, one of the active window's folders.
pub fn in_window(path: &str) -> bool {
    WINDOW.with(|window| {
        let window = window.borrow();
        window.is_empty()
            || window.iter().any(|folder| {
                path.strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    })
}

/// The active window's folders, in its order, including ones Codacy's
/// language server hasn't started in yet. Every recorded folder when the
/// window's aren't known.
pub fn window_folders() -> Vec<Folder> {
    let window = WINDOW.with(|window| window.borrow().clone());
    if window.is_empty() {
        return folders();
    }
    FOLDERS.with(|folders| {
        let folders = folders.borrow();
        window
            .iter()
            .map(|root| {
                folders
                    .values()
                    .find(|folder| folder.root.trim_end_matches('/') == root)
                    .cloned()
                    .unwrap_or_else(|| Folder::new(root))
            })
            .collect()
    })
}

fn update(root: &str, change: impl FnOnce(&mut Folder)) {
    FOLDERS.with(|folders| {
        let mut folders = folders.borrow_mut();
        change(
            folders
                .entry(root.to_string())
                .or_insert_with(|| Folder::new(root)),
        );
    });
}

/// Replaces what's recorded, for tests elsewhere in the crate.
#[cfg(test)]
pub fn set_for_test(folders: Vec<Folder>) {
    FOLDERS.with(|recorded| {
        *recorded.borrow_mut() = folders
            .into_iter()
            .map(|folder| (folder.root.clone(), folder))
            .collect();
    });
}

#[cfg(test)]
pub fn folder_for_test(root: &str, server: Step, cli: Step, configured: Step) -> Folder {
    Folder {
        server,
        cli,
        configured,
        ..Folder::new(root)
    }
}

pub fn folders() -> Vec<Folder> {
    FOLDERS.with(|folders| folders.borrow().values().cloned().collect())
}

/// Records where the language server for `worktree` comes from, or why it
/// couldn't start, and remembers the shell PATH for later checks.
pub fn note_server(worktree: &zed::Worktree, server: &Result<String, String>) {
    let root = worktree.root_path();
    let path = worktree
        .shell_env()
        .into_iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value);
    update(&root, |folder| {
        folder.path = path;
        folder.server = match server {
            Ok(binary) => Step::Done(describe_binary(binary)),
            Err(error) => Step::Needed(error.clone()),
        };
    });
    check_configured(&root);
}

pub fn note_cli(root: &str, cli: &Result<String, String>) {
    update(root, |folder| {
        folder.cli = match cli {
            Ok(binary) => Step::Done(describe_binary(binary)),
            Err(error) => Step::Needed(error.clone()),
        };
    });
}

pub fn note_cloud_access(root: &str, access: Result<(), String>) {
    update(root, |folder| {
        folder.cloud_access = match access {
            Ok(()) => Step::Done(
                "Codacy Cloud has this repository and your token can read it".to_string(),
            ),
            Err(error) => Step::Needed(error),
        };
    });
}

/// Whether the folder has `.codacy/codacy.yaml`, asked with `test -f`:
/// extensions can't read files in a project outside a language server
/// request, and `.codacy` is usually git-ignored, which keeps it out of the
/// files Lathe shows extensions anyway.
pub fn check_configured(root: &str) {
    let path = shell_path(root);
    let config = config_path(root);
    let mut command = zed::process::Command::new("test").args(test_arguments(&config));
    if let Some(path) = path {
        command = command.env("PATH", path);
    }
    let configured = match command.output() {
        Ok(output) if output.status == Some(0) => {
            Step::Done(".codacy/codacy.yaml is set up".to_string())
        }
        Ok(_) => Step::Needed("Codacy isn't set up in this folder yet".to_string()),
        Err(error) => Step::Needed(format!("Couldn't check for .codacy/codacy.yaml: {error}")),
    };
    update(root, |folder| folder.configured = configured);
}

/// The user's shell PATH, for running programs in folder `root`. A folder
/// the language server hasn't started in has none recorded yet; any
/// folder's finds the same programs.
pub fn shell_path(root: &str) -> Option<String> {
    FOLDERS.with(|folders| {
        let folders = folders.borrow();
        folders
            .get(root)
            .and_then(|folder| folder.path.clone())
            .or_else(|| folders.values().find_map(|folder| folder.path.clone()))
    })
}

fn config_path(root: &str) -> String {
    format!("{}/.codacy/codacy.yaml", root.trim_end_matches('/'))
}

/// The arguments `check_configured` runs `test` with. They must match the
/// `process:exec` capability in `extension.toml`.
fn test_arguments(path: &str) -> [&str; 2] {
    ["-f", path]
}

/// "on your PATH (/opt/homebrew/bin/codacy-cli)" or "downloaded (v0.1.1)".
fn describe_binary(binary: &str) -> String {
    if binary.starts_with('/') && !binary.contains("/extensions/work/") {
        format!("found at {binary}")
    } else {
        // Downloads unpack into `<binary name>-<version>/`.
        let directory = binary.rsplit('/').nth(1).unwrap_or_default();
        let version = ["codacy-lsp-", "codacy-cli-v2-"]
            .iter()
            .find_map(|prefix| directory.strip_prefix(prefix));
        match version {
            Some(version) if !version.is_empty() => format!("downloaded ({version})"),
            _ => "downloaded".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_where_binaries_came_from() {
        assert_eq!(
            describe_binary("/opt/homebrew/bin/codacy-cli"),
            "found at /opt/homebrew/bin/codacy-cli"
        );
        assert_eq!(
            describe_binary("codacy-lsp-v0.1.2/codacy-lsp"),
            "downloaded (v0.1.2)"
        );
        assert_eq!(
            describe_binary(
                "/Users/me/Library/Application Support/Lathe/extensions/work/codacy-lathe/codacy-cli-v2-1.0.0-main.389/codacy-cli-v2"
            ),
            "downloaded (1.0.0-main.389)"
        );
    }

    #[test]
    fn local_ready_needs_server_cli_and_configuration() {
        let mut folder = Folder::new("/work/lathe");
        assert_eq!(folder.name(), "lathe");
        assert!(!folder.local_ready());
        folder.server = Step::Done("x".to_string());
        folder.cli = Step::Done("x".to_string());
        folder.configured = Step::Needed("x".to_string());
        assert!(!folder.local_ready());
        folder.configured = Step::Done("x".to_string());
        assert!(folder.local_ready(), "Cloud steps are optional");
    }

    #[test]
    fn test_arguments_match_the_manifest_capability() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../extension.toml")).expect("extension.toml parses");
        let test = manifest["capabilities"]
            .as_array()
            .expect("capabilities")
            .iter()
            .find(|capability| capability["command"].as_str() == Some("test"))
            .expect("a process:exec capability for test");
        let allowed = test["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("string arg"))
            .collect::<Vec<_>>();
        let config = config_path("/Users/me/my project");
        let used = test_arguments(&config);
        assert_eq!(allowed.len(), used.len());
        for (allowed, used) in allowed.iter().zip(used) {
            assert!(*allowed == "*" || *allowed == used, "{allowed} vs {used}");
        }
    }
}
