mod panel;

use std::fs;
use zed_extension_api::{self as zed, LanguageServerId, Result, settings::LspSettings};

const SERVER_NAME: &str = "codacy";
const SERVER_BINARY: &str = "codacy-lsp";
const SERVER_REPOSITORY: &str = "paterschris/lathe-codacy";
const CLI_COMMAND: &str = "codacy-cli";
const CLI_BINARY: &str = "codacy-cli-v2";
const CLI_REPOSITORY: &str = "codacy/codacy-cli-v2";

struct CodacyExtension {
    server_binary: Option<String>,
    cli_binary: Option<String>,
}

/// The `codacy-lsp` release this build of the extension is made for. A newer
/// server can change what the extension relies on, such as its commands or
/// settings, so the extension never picks up a server built for another
/// version of it.
const SERVER_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Which release of a repository to download from.
enum Release {
    Latest,
    Tag(&'static str),
}

/// A binary published as a `.tar.gz` asset on GitHub releases, unpacked into
/// `<prefix>-<version>/` in the extension's work directory.
struct ReleaseBinary {
    repository: &'static str,
    release: Release,
    binary: &'static str,
    prefix: &'static str,
    asset_name: fn(version: &str, os: zed::Os, architecture: zed::Architecture) -> Result<String>,
}

const SERVER_RELEASE: ReleaseBinary = ReleaseBinary {
    repository: SERVER_REPOSITORY,
    release: Release::Tag(SERVER_TAG),
    binary: SERVER_BINARY,
    prefix: SERVER_BINARY,
    asset_name: |_, os, architecture| {
        let os = match os {
            zed::Os::Mac => "apple-darwin",
            zed::Os::Linux => "unknown-linux-gnu",
            zed::Os::Windows => return Err(windows_unsupported()),
        };
        let architecture = match architecture {
            zed::Architecture::Aarch64 => "aarch64",
            zed::Architecture::X8664 => "x86_64",
            _ => return Err("Codacy: unsupported CPU architecture".into()),
        };
        Ok(format!("{SERVER_BINARY}-{architecture}-{os}.tar.gz"))
    },
};

const CLI_RELEASE: ReleaseBinary = ReleaseBinary {
    repository: CLI_REPOSITORY,
    // Codacy's own codacy-cli wrapper always runs the latest release too.
    release: Release::Latest,
    binary: CLI_BINARY,
    prefix: CLI_BINARY,
    // Matches the names codacy-cli's own install script downloads.
    asset_name: |version, os, architecture| {
        let os = match os {
            zed::Os::Mac => "darwin",
            zed::Os::Linux => "linux",
            zed::Os::Windows => return Err(windows_unsupported()),
        };
        let architecture = match architecture {
            zed::Architecture::Aarch64 => "arm64",
            zed::Architecture::X8664 => "amd64",
            _ => return Err("Codacy: unsupported CPU architecture".into()),
        };
        Ok(format!("{CLI_BINARY}_{version}_{os}_{architecture}.tar.gz"))
    },
};

fn windows_unsupported() -> String {
    "Codacy CLI's analysis tools don't run on Windows. Open the project through WSL instead."
        .to_string()
}

impl ReleaseBinary {
    /// Returns the path of the binary relative to the extension's work
    /// directory, downloading its release when it isn't there yet.
    fn install(&self, language_server_id: &LanguageServerId) -> Result<String> {
        let release = match self.release {
            Release::Tag(tag) => {
                // A tagged release never changes, so a copy on disk is
                // current and needs no network.
                let binary_path = format!("{}-{tag}/{}", self.prefix, self.binary);
                if is_file(&binary_path) {
                    return Ok(binary_path);
                }
                zed::set_language_server_installation_status(
                    language_server_id,
                    &zed::LanguageServerInstallationStatus::CheckingForUpdate,
                );
                zed::github_release_by_tag_name(self.repository, tag).map_err(|error| {
                    format!("finding release {tag} of {}: {error}", self.repository)
                })?
            }
            Release::Latest => {
                zed::set_language_server_installation_status(
                    language_server_id,
                    &zed::LanguageServerInstallationStatus::CheckingForUpdate,
                );
                match zed::latest_github_release(
                    self.repository,
                    zed::GithubReleaseOptions {
                        require_assets: true,
                        pre_release: false,
                    },
                ) {
                    Ok(release) => release,
                    // Offline or rate limited: keep using whatever was
                    // downloaded before rather than failing to start.
                    Err(error) => {
                        return self.existing_install().ok_or_else(|| {
                            format!("checking {} for a release: {error}", self.repository)
                        });
                    }
                }
            }
        };

        let (os, architecture) = zed::current_platform();
        let asset_name = (self.asset_name)(&release.version, os, architecture)?;
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| {
                format!(
                    "{} release {} has no asset named {asset_name}",
                    self.repository, release.version
                )
            })?;

        let version_directory = format!("{}-{}", self.prefix, release.version);
        let binary_path = format!("{version_directory}/{}", self.binary);
        if !is_file(&binary_path) {
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );
            zed::download_file(
                &asset.download_url,
                &version_directory,
                zed::DownloadedFileType::GzipTar,
            )
            .map_err(|error| format!("downloading {asset_name}: {error}"))?;
            zed::make_file_executable(&binary_path)?;
            self.remove_other_versions(&version_directory);
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::None,
        );
        Ok(binary_path)
    }

    fn existing_install(&self) -> Option<String> {
        let prefix = format!("{}-", self.prefix);
        fs::read_dir(".")
            .ok()?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix))
            .map(|name| format!("{name}/{}", self.binary))
            .find(|path| is_file(path))
    }

    fn remove_other_versions(&self, keep: &str) {
        let prefix = format!("{}-", self.prefix);
        let Ok(entries) = fs::read_dir(".") else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(&prefix) && name != keep {
                // Old versions are only cleanup; failing to remove one must
                // not stop the server from starting.
                fs::remove_dir_all(entry.path()).ok();
            }
        }
    }
}

fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// The language server runs outside the extension's sandbox, so paths it is
/// given must be absolute. Lathe and Zed set `PWD` to the extension's work
/// directory.
fn absolute_path(relative: &str) -> Result<String> {
    let work_directory = std::env::var("PWD")
        .or_else(|_| std::env::current_dir().map(|path| path.to_string_lossy().into_owned()))
        .map_err(|error| format!("finding the extension's work directory: {error}"))?;
    Ok(format!(
        "{}/{relative}",
        work_directory.trim_end_matches('/')
    ))
}

impl CodacyExtension {
    fn server_binary(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Some(path) = worktree.which(SERVER_BINARY) {
            return Ok(path);
        }
        if let Some(path) = &self.server_binary
            && is_file(path)
        {
            return Ok(path.clone());
        }
        let path = SERVER_RELEASE.install(language_server_id)?;
        self.server_binary = Some(path.clone());
        Ok(path)
    }

    /// Prefers a `codacy-cli` the user installed, so its version and cache
    /// stay theirs; otherwise downloads Codacy's release binary directly,
    /// which is what codacy-cli's own wrapper script runs.
    fn cli_binary(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Some(path) = worktree.which(CLI_COMMAND) {
            return Ok(path);
        }
        if let Some(path) = &self.cli_binary
            && is_file(path)
        {
            return absolute_path(path);
        }
        let path = CLI_RELEASE.install(language_server_id)?;
        self.cli_binary = Some(path.clone());
        absolute_path(&path)
    }
}

impl zed::Extension for CodacyExtension {
    fn new() -> Self {
        if let Err(error) = panel::register() {
            eprintln!("Codacy: registering the panel failed: {error}");
        }
        if let Err(error) = lathe_extension_api::register_command(
            "analyze-modified",
            "Analyze Modified Files",
            || panel::analyze_modified().map(|_| ()),
        ) {
            eprintln!("Codacy: registering the analyze command failed: {error}");
        }
        Self {
            server_binary: None,
            cli_binary: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let binary_settings = LspSettings::for_worktree(SERVER_NAME, worktree)
            .ok()
            .and_then(|settings| settings.binary);
        let configured_path = binary_settings
            .as_ref()
            .and_then(|binary| binary.path.clone());
        let arguments = binary_settings
            .as_ref()
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_default();

        let command = match configured_path {
            Some(path) => path,
            None => self.server_binary(language_server_id, worktree)?,
        };

        Ok(zed::Command {
            command,
            args: arguments,
            // The server finds codacy-cli, git and CODACY_ACCOUNT_TOKEN in the
            // user's shell environment, which apps launched from the Dock or
            // Spotlight don't inherit.
            env: worktree.shell_env(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        let mut options = LspSettings::for_worktree(SERVER_NAME, worktree)
            .ok()
            .and_then(|settings| settings.initialization_options)
            .unwrap_or_else(|| zed::serde_json::json!({}));
        let Some(fields) = options.as_object_mut() else {
            return Err("lsp.codacy.initialization_options must be an object".into());
        };
        if !fields.contains_key("cliPath") {
            let cli = self.cli_binary(language_server_id, worktree)?;
            fields.insert("cliPath".into(), zed::serde_json::Value::String(cli));
        }
        Ok(Some(options))
    }
}

zed::register_extension!(CodacyExtension);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_tag_follows_the_extension_version() {
        // SERVER_TAG comes from Cargo.toml; extension.toml's version is the
        // one users see. A mismatch would download a server built for
        // another version of the extension.
        let manifest = include_str!("../extension.toml");
        let version = manifest
            .lines()
            .find_map(|line| line.strip_prefix("version = "))
            .map(|value| value.trim().trim_matches('"'))
            .expect("extension.toml has a version");
        assert_eq!(SERVER_TAG, format!("v{version}"));
    }
}
