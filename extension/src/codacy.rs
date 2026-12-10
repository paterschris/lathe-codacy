mod panel;

use std::fs;
use std::io::Read as _;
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

/// SHA-256 of each `codacy-lsp` archive in the [`SERVER_TAG`] release, as
/// GitHub recorded them when the release was built. Checked against every
/// download, so a replaced release asset is refused instead of run. Update
/// these whenever the extension's version changes; see "Releasing" in the
/// README.
const SERVER_ARCHIVE_SHA256: &[(&str, &str)] = &[
    (
        "codacy-lsp-aarch64-apple-darwin.tar.gz",
        "41645570811f8387ec158bcd1555d4fb14927f69320049d5d129afaf55206ab6",
    ),
    (
        "codacy-lsp-x86_64-apple-darwin.tar.gz",
        "af31c8345e150230f8ea81cbac01f0a379ae9e6d46430d5d1fe7e4c2152f748d",
    ),
    (
        "codacy-lsp-aarch64-unknown-linux-gnu.tar.gz",
        "5a4851f982274ff228795d6755ede43506220f68669b71455a4466a84dfec8e5",
    ),
    (
        "codacy-lsp-x86_64-unknown-linux-gnu.tar.gz",
        "e7d33940842f8c4ce8d5497fe30fbb3d35ef62938b0703153cce126b07b5bcdb",
    ),
];

/// Which release of a repository to download from.
enum Release {
    Latest,
    Tag(&'static str),
}

/// Where the expected SHA-256 of a downloaded archive comes from.
enum Checksums {
    /// Built into the extension: `(asset name, sha256)`.
    Pinned(&'static [(&'static str, &'static str)]),
    /// A `sha256  name` list published in the same release, named from the
    /// release version.
    ReleaseAsset(fn(version: &str) -> String),
}

/// A binary published as a `.tar.gz` asset on GitHub releases, unpacked into
/// `<prefix>-<version>/` in the extension's work directory.
struct ReleaseBinary {
    repository: &'static str,
    release: Release,
    checksums: Checksums,
    binary: &'static str,
    prefix: &'static str,
    asset_name: fn(version: &str, os: zed::Os, architecture: zed::Architecture) -> Result<String>,
}

const SERVER_RELEASE: ReleaseBinary = ReleaseBinary {
    repository: SERVER_REPOSITORY,
    release: Release::Tag(SERVER_TAG),
    checksums: Checksums::Pinned(SERVER_ARCHIVE_SHA256),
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
    // What Codacy's releases publish alongside the archives.
    checksums: Checksums::ReleaseAsset(|version| format!("{CLI_BINARY}_{version}_checksums.txt")),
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
            if let Err(error) =
                self.download_verified(&release, asset, &version_directory, &binary_path)
            {
                // Leave nothing half-installed for the next start to trust.
                fs::remove_dir_all(&version_directory).ok();
                return Err(error);
            }
            self.remove_other_versions(&version_directory);
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::None,
        );
        Ok(binary_path)
    }

    /// Downloads `asset`, checks its SHA-256, and only then unpacks the
    /// binary to `binary_path`.
    fn download_verified(
        &self,
        release: &zed::GithubRelease,
        asset: &zed::GithubReleaseAsset,
        version_directory: &str,
        binary_path: &str,
    ) -> Result<()> {
        fs::create_dir_all(version_directory)
            .map_err(|error| format!("creating {version_directory}: {error}"))?;
        let archive_path = format!("{version_directory}/{}", asset.name);
        zed::download_file(
            &asset.download_url,
            &archive_path,
            zed::DownloadedFileType::Uncompressed,
        )
        .map_err(|error| format!("downloading {}: {error}", asset.name))?;
        let archive =
            fs::read(&archive_path).map_err(|error| format!("reading {}: {error}", asset.name))?;
        fs::remove_file(&archive_path).ok();

        let expected = self.expected_sha256(release, &asset.name, version_directory)?;
        let actual = sha256_hex(&archive);
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "{} from {} doesn't match its checksum (expected {expected}, got {actual}), so it wasn't installed",
                asset.name, self.repository
            ));
        }

        let binary = extract_file(&archive, self.binary)?;
        // Written under another name first, so an interrupted install never
        // leaves a partial binary where the next start would use it.
        let partial_path = format!("{binary_path}.partial");
        fs::write(&partial_path, binary)
            .map_err(|error| format!("writing {partial_path}: {error}"))?;
        fs::rename(&partial_path, binary_path)
            .map_err(|error| format!("installing {binary_path}: {error}"))?;
        zed::make_file_executable(binary_path)
    }

    fn expected_sha256(
        &self,
        release: &zed::GithubRelease,
        asset_name: &str,
        version_directory: &str,
    ) -> Result<String> {
        match self.checksums {
            Checksums::Pinned(table) => table
                .iter()
                .find(|(name, _)| *name == asset_name)
                .map(|(_, sha256)| sha256.to_string())
                .ok_or_else(|| {
                    format!("this version of the extension has no checksum for {asset_name}")
                }),
            Checksums::ReleaseAsset(checksums_name) => {
                let checksums_name = checksums_name(&release.version);
                let checksums_asset = release
                    .assets
                    .iter()
                    .find(|asset| asset.name == checksums_name)
                    .ok_or_else(|| {
                        format!(
                            "{} release {} has no {checksums_name}, so its download can't be checked",
                            self.repository, release.version
                        )
                    })?;
                let checksums_path = format!("{version_directory}/{checksums_name}");
                zed::download_file(
                    &checksums_asset.download_url,
                    &checksums_path,
                    zed::DownloadedFileType::Uncompressed,
                )
                .map_err(|error| format!("downloading {checksums_name}: {error}"))?;
                let checksums = fs::read_to_string(&checksums_path)
                    .map_err(|error| format!("reading {checksums_name}: {error}"))?;
                fs::remove_file(&checksums_path).ok();
                checksum_for(&checksums, asset_name)
                    .ok_or_else(|| format!("{checksums_name} doesn't list {asset_name}"))
            }
        }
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

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The hash for `asset_name` in a `sha256  name` list.
fn checksum_for(checksums: &str, asset_name: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let sha256 = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        (name == asset_name && fields.next().is_none()).then(|| sha256.to_string())
    })
}

/// Reads the regular file named `name` at the top of a `.tar.gz`. Nothing
/// else in the archive is written anywhere, so its paths can't reach outside
/// the extension's directory.
fn extract_file(archive: &[u8], name: &str) -> Result<Vec<u8>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let entries = archive
        .entries()
        .map_err(|error| format!("reading the archive: {error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("reading the archive: {error}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|error| format!("reading the archive: {error}"))?
            .into_owned();
        let path = path.strip_prefix(".").unwrap_or(&path);
        if path != std::path::Path::new(name) {
            continue;
        }
        let mut contents = Vec::new();
        entry
            .read_to_end(&mut contents)
            .map_err(|error| format!("unpacking {name}: {error}"))?;
        return Ok(contents);
    }
    Err(format!("the archive has no {name}"))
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

    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, path, *contents)
                .expect("adding a file");
        }
        builder
            .into_inner()
            .expect("finishing the archive")
            .finish()
            .expect("compressing")
    }

    #[test]
    fn extracts_only_the_named_top_level_file() {
        let archive = tar_gz(&[
            ("LICENSE", b"license"),
            ("nested/codacy-lsp", b"wrong one"),
            ("./codacy-lsp", b"server"),
        ]);
        assert_eq!(extract_file(&archive, "codacy-lsp").unwrap(), b"server");
        assert!(extract_file(&archive, "missing").is_err());
        assert!(extract_file(b"not an archive", "codacy-lsp").is_err());
    }

    #[test]
    fn finds_checksums_in_a_release_list() {
        let checksums = "\
150d6f68f7aa4112fa528819ad8fc7ff3e065961f9cab82e0f518949106fba93  codacy-cli-v2_1.0.0_darwin_arm64.tar.gz
aa9a495f3163241199bc5d4ef59d2c5ce1da15bf2c1f2a7b14e07a8ffe08fc17 *codacy-cli-v2_1.0.0_linux_arm64.tar.gz
";
        assert_eq!(
            checksum_for(checksums, "codacy-cli-v2_1.0.0_darwin_arm64.tar.gz").as_deref(),
            Some("150d6f68f7aa4112fa528819ad8fc7ff3e065961f9cab82e0f518949106fba93")
        );
        assert_eq!(
            checksum_for(checksums, "codacy-cli-v2_1.0.0_linux_arm64.tar.gz").as_deref(),
            Some("aa9a495f3163241199bc5d4ef59d2c5ce1da15bf2c1f2a7b14e07a8ffe08fc17")
        );
        assert_eq!(
            checksum_for(checksums, "codacy-cli-v2_1.0.0_linux_amd64.tar.gz"),
            None
        );
        // A name that only starts the same way doesn't count.
        assert_eq!(checksum_for(checksums, "codacy-cli-v2_1.0.0_darwin"), None);
    }

    #[test]
    fn hashes_like_sha256sum() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn every_server_archive_has_a_pinned_checksum() {
        let platforms = [zed::Os::Mac, zed::Os::Linux];
        let architectures = [zed::Architecture::Aarch64, zed::Architecture::X8664];
        for os in platforms {
            for architecture in architectures {
                let name = (SERVER_RELEASE.asset_name)(SERVER_TAG, os, architecture)
                    .expect("supported platform");
                let sha256 = SERVER_ARCHIVE_SHA256
                    .iter()
                    .find(|(asset, _)| *asset == name)
                    .map(|(_, sha256)| *sha256)
                    .unwrap_or_else(|| panic!("no checksum for {name}"));
                assert_eq!(sha256.len(), 64, "{name}");
                assert!(
                    sha256
                        .chars()
                        .all(|character| character.is_ascii_hexdigit()),
                    "{name}"
                );
            }
        }
    }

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
