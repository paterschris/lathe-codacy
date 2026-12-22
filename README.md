# Codacy for Lathe

Runs [Codacy CLI](https://github.com/codacy/codacy-cli-v2) on files when you
open and save them, and shows what it finds as diagnostics: inline, in the
gutter, and in the project diagnostics panel. Its Codacy panel lists them,
and can also list the repository's open issues on Codacy Cloud as a backlog,
and its pull requests with their quality gates.
Lathe only: the panel and the Analyze Modified command use Lathe's extension
API.

Not affiliated with Codacy.

## Setup

Install the extension and open a project. That's it on macOS and Linux (on
Windows, open the project through WSL).

The Codacy panel opens with a **Setup** checklist that shows where each
project folder stands: the language server, Codacy CLI, whether the folder
is set up (with a **Set Up Codacy** button when it isn't), and, for Codacy
Cloud, the repository, your token and whether Codacy answers for it. Each
step that needs you says how. Once everything local works, it folds into one
line.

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

## Codacy Cloud issues

Switch the panel to **Codacy Cloud** to see the open issues Codacy Cloud has
recorded for the repository: a backlog to work through, including files you
haven't touched.

- It needs an account API token, from Codacy under *My Account > Access
  management*, in `CODACY_ACCOUNT_TOKEN` in your shell profile. Lathe reads
  your shell environment when it opens a project, so quit and reopen it after
  setting the token. The token only goes to Codacy's API, in a request header.
- The project shows up once Codacy's language server has started for it,
  which happens when you open a file Codacy analyzes. Its `origin` remote
  tells the extension which repository it is.
- The level and category filters show Codacy's counts and ask Codacy for just
  those issues. The text filter narrows what's loaded. Up to 5,000 issues
  load at once; past that, the panel says how many there are and the filters
  narrow them down.
- The issues describe the last commit Codacy analyzed, shown at the top, so
  in files you've changed since, lines may have moved. Click an issue to open
  its file at that line, or **Open in Codacy** to go to the repository there.
- It loads when you switch to Codacy Cloud and when you click Refresh, never
  in the background.

## Pull requests

Switch the panel to **Pull Requests** to see the repository's open (or
merged) pull requests as Codacy sees them. It uses the same
`CODACY_ACCOUNT_TOKEN` as the Cloud view.

Codacy lists every closed pull request as merged, including ones closed
without merging. For public GitHub repositories the panel asks GitHub which
were merged (no token needed) and leaves the others out. Elsewhere it shows
Codacy's list as is, with a note saying so.

- Each row shows whether the pull request is up to standards, failing,
  being analyzed or not analyzed, and how many issues it adds. The pull
  request for the branch you have checked out comes first and starts
  selected.
- Click a pull request for its details: the quality gates it fails, its
  issue, complexity and duplication changes, links to it on Codacy and on
  GitHub, GitLab or Bitbucket, and **Reanalyze**, which has Codacy analyze its
  latest commit again. Right-clicking it offers the same. Click Refresh a
  minute or two later for the result.
- Expand a pull request to load the issues it adds. Right-click one for what
  Codacy's pull request page offers: **Ignore Issue on Codacy…** (with a
  reason), **Disable Pattern on Codacy…**, **View File** and **Ignore File on
  Codacy…**, plus **Resolve with Agent…**. Disabling a pattern that a coding
  standard turns on isn't possible per repository; the panel names the
  standard to change instead. A repository with a Codacy configuration file
  (such as `.codacy.yml`) takes ignored files only from that file, under
  `exclude_paths`.
- Clicking an issue opens its file at that line. If the pull request's branch
  isn't checked out, your copy of the file may differ from the pull request's,
  so the panel says so; **Resolve with Agent…** asks you to check the branch
  out first, since the agent edits the files on disk.

## Resolving issues with an agent

Right-click an issue in the Codacy panel and choose **Resolve with Agent…**.
Lathe asks which agent to use, its own or one of your external agents, then
opens a new thread with it.

The Cloud view groups the backlog by **rule** by default (or by category or
file), biggest first and collapsed, so thousands of issues read as a few dozen
lines. Right-click a rule and choose **Resolve All with Agent…** to hand every
issue of that rule to one thread: the rule is described once and its
locations listed compactly, and the agent is asked to settle on one fix and
apply it consistently. A group too big for one thread goes out in batches of
whole files; the group then offers **Resolve the Remaining … with Agent…** for
the next batch, and marks what was sent. **Forget Which Were Sent** clears
that if you dismissed the agent picker. Filters apply: filter the text to
`crates/git` and a rule's batch only covers those files.

Every thread starts with what the agent needs: file and line, message,
severity, tool and rule, and for Cloud issues the code on that line and the
commit Codacy analyzed, so it can find code that has moved since. It asks the
agent to fix the cause rather than suppress the issue, to leave false
positives alone and say why, to build and test what it changes, to stop at a
file boundary if the batch is too much, and not to commit or push.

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

The extension downloads one `codacy-lsp` release, `SERVER_TAG` in
`extension/src/codacy.rs`, and refuses any archive whose SHA-256 isn't the one
built into it (`SERVER_ARCHIVE_SHA256`). Extension and server versions move
separately.

When only the extension changes, bump `version` in `extension/Cargo.toml` and
`extension/extension.toml`, then point the registry at the new commit.

When the server changes, release it first:

1. Bump `version` in `server/Cargo.toml`.
2. Push a `v<server version>` tag. `.github/workflows/release.yml` builds
   `codacy-lsp` for macOS and Linux (arm64 and x86_64) and attaches the
   archives to a GitHub release.
3. Set `SERVER_TAG` to that tag and copy each archive's digest into
   `SERVER_ARCHIVE_SHA256`:
   `gh api repos/paterschris/lathe-codacy/releases/tags/v<version> --jq '.assets[] | .name + " " + .digest'`
4. Bump the extension's version too, then point the registry at that commit.
