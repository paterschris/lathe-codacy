# Codacy for Lathe

Runs [Codacy CLI](https://github.com/codacy/codacy-cli-v2) on files when you
open and save them, and shows what it finds as diagnostics: inline, in the
gutter, and in the project diagnostics panel. Lathe only: the Codacy panel and the Analyze Modified command use Lathe's extension API.

Not affiliated with Codacy.

## Setup

Install the extension and open a project. That's it on macOS and Linux (on
Windows, open the project through WSL).

The first time you open a file in a project with no `.codacy/` folder, it
asks whether to set Codacy up there. Saying yes runs `codacy-cli init` and
`codacy-cli install` in the project, with progress in the status bar, then
analyzes the files you have open. From then on, every file is analyzed when
you open or save it.

- **Codacy CLI.** A `codacy-cli` on your `PATH` (for example from
  `brew install codacy/codacy-cli-v2/codacy-cli-v2`) is used if there is one.
  Otherwise the extension downloads Codacy's CLI from
  [its releases](https://github.com/codacy/codacy-cli-v2/releases) and
  checks it against the `checksums.txt` published with it.
- **Codacy Cloud settings.** If `CODACY_PROJECT_TOKEN` is set in your shell,
  or `projectToken` is set below, and the project's `origin` remote is on
  GitHub, GitLab or Bitbucket, setup copies the tools and rules the
  repository uses on Codacy Cloud. Otherwise, or if that fails, it uses
  Codacy's defaults. This is a [repository API
  token](https://docs.codacy.com/codacy-api/api-tokens/#repository-api-tokens),
  from the repository's settings on Codacy, not an account token: it only
  reaches that one repository, and it's handed to Codacy CLI through its
  environment, where other processes can't see it. Exporting it from your
  shell profile keeps it out of your settings file.
- **Monorepos.** The nearest `.codacy/` above a file wins, so you can run
  `codacy-cli init` in individual packages yourself.
- `.codacy/` has its own `.gitignore`; commit `.codacy/codacy.yaml` if you
  want your team to share the setup.

## Analyzing every changed file

Opening and saving analyzes one file at a time. To check everything you've
changed at once, click **Analyze Modified** in the Codacy panel, or run
*Codacy for Lathe: Analyze Modified Files* from the command palette. It
analyzes every file git reports as changed (staged or not) and every
untracked file that isn't ignored, in batches of up to 50 files of one kind,
with progress in the status bar. Deleted files are skipped.

The first analysis of each language can take a while because Codacy installs
the tools and runtimes it needs. Files are analyzed one at a time.

## Settings

All optional:

```json
{
  "lsp": {
    "codacy": {
      "initialization_options": {
        "offerSetup": true,
        "analyzeOnOpen": true,
        "timeoutSeconds": 600,
        "cliPath": "/path/to/codacy-cli",
        "projectToken": "<Codacy repository API token>"
      },
      "binary": { "path": "/path/to/codacy-lsp" }
    }
  }
}
```

To turn it off for one language, add `"!codacy"` to that language's
`language_servers`.

## Layout

- `extension/`: the extension (WebAssembly). It finds or downloads the server.
- `server/`: `codacy-lsp`, a small language server that runs
  `codacy-cli analyze --format sarif` per file and converts the SARIF report
  into diagnostics.

## Development

```sh
cargo test --manifest-path server/Cargo.toml
cargo install --path server        # puts codacy-lsp on PATH
```

Then run "install dev extension" from the command palette and pick `extension/`.

## Releasing

The extension downloads the `codacy-lsp` release tagged `v<its own version>`
and refuses any archive whose SHA-256 isn't the one built into it. So a new
version goes out in this order:

1. Bump `version` in `server/Cargo.toml`, `extension/Cargo.toml` and
   `extension/extension.toml` (a test checks the last two match).
2. Push a `v<version>` tag. `.github/workflows/release.yml` builds
   `codacy-lsp` for macOS and Linux (arm64 and x86_64) and attaches the
   archives to a GitHub release.
3. Copy each archive's digest into `SERVER_ARCHIVE_SHA256` in
   `extension/src/codacy.rs`:
   `gh api repos/paterschris/lathe-codacy/releases/tags/v<version> --jq '.assets[] | .name + " " + .digest'`
4. Then point the registry at that commit.
