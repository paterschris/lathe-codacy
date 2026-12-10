mod sarif;

use anyhow::{Context as _, Result, bail};
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    DidOpenTextDocument, DidSaveTextDocument, LogMessage, Notification as _, Progress,
    PublishDiagnostics, ShowMessage,
};
use lsp_types::request::{
    ExecuteCommand, Request as _, ShowMessageRequest, WorkDoneProgressCreate,
};
use lsp_types::{
    ExecuteCommandOptions, ExecuteCommandParams, InitializeParams, LogMessageParams,
    MessageActionItem, MessageType, NumberOrString, ProgressParams, ProgressParamsValue,
    PublishDiagnosticsParams, SaveOptions, ServerCapabilities, ShowMessageParams,
    ShowMessageRequestParams, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncOptions, TextDocumentSyncSaveOptions, Url, WorkDoneProgress,
    WorkDoneProgressBegin, WorkDoneProgressCreateParams, WorkDoneProgressEnd,
    WorkDoneProgressReport,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CONFIG_DIRECTORY: &str = ".codacy";
const CONFIG_FILE: &str = "codacy.yaml";
const SET_UP_ACTION: &str = "Set Up Codacy";
const NOT_NOW_ACTION: &str = "Not Now";
/// `workspace/executeCommand`: analyze every file git reports as changed.
const ANALYZE_MODIFIED_COMMAND: &str = "codacy.analyzeModifiedFiles";
/// `workspace/executeCommand`: set up Codacy in the workspace folder given
/// as the one argument, as the "Set Up Codacy" prompt does.
const SET_UP_COMMAND: &str = "codacy.setUpProject";
/// Most files passed to one codacy-cli run.
const BATCH_SIZE: usize = 50;
/// The one configured tool that accepts only a single path per run.
const SINGLE_PATH_TOOL: &str = "trivy";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Options {
    /// codacy-cli to run. Looked up on PATH when unset.
    cli_path: Option<PathBuf>,
    analyze_on_open: bool,
    /// Generous because the first run in a project downloads and installs
    /// every configured tool.
    timeout_seconds: u64,
    /// Offer to run `codacy-cli init` in projects that have no config yet.
    offer_setup: bool,
    /// Codacy repository API token. Lets setup copy the repository's tool
    /// settings from Codacy Cloud. `CODACY_PROJECT_TOKEN` is used when unset.
    project_token: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cli_path: None,
            analyze_on_open: true,
            timeout_seconds: 600,
            offer_setup: true,
            project_token: None,
        }
    }
}

/// Setup prompts waiting for an answer, by request id.
type PendingPrompts = Arc<Mutex<HashMap<RequestId, PathBuf>>>;

fn main() -> Result<()> {
    let (connection, io_threads) = Connection::stdio();
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::NONE),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                    include_text: Some(false),
                })),
                ..TextDocumentSyncOptions::default()
            },
        )),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![
                ANALYZE_MODIFIED_COMMAND.to_string(),
                SET_UP_COMMAND.to_string(),
            ],
            ..ExecuteCommandOptions::default()
        }),
        ..ServerCapabilities::default()
    };
    let initialize_params = connection.initialize(serde_json::to_value(capabilities)?)?;
    let initialize_params: InitializeParams = serde_json::from_value(initialize_params)?;

    let roots = workspace_roots(&initialize_params);
    let options = match initialize_params.initialization_options {
        Some(value) if !value.is_null() => {
            serde_json::from_value(value).context("reading initialization options")?
        }
        _ => Options::default(),
    };

    let supports_progress = initialize_params
        .capabilities
        .window
        .as_ref()
        .and_then(|window| window.work_done_progress)
        .unwrap_or(false);

    let queue = Arc::new(Queue::default());
    let prompts = PendingPrompts::default();
    let worker = thread::spawn({
        let queue = queue.clone();
        let analyzer = Analyzer {
            cli: options
                .cli_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("codacy-cli")),
            timeout: Duration::from_secs(options.timeout_seconds),
            offer_setup: options.offer_setup,
            project_token: options
                .project_token
                .clone()
                .or_else(|| std::env::var(PROJECT_TOKEN_VARIABLE).ok())
                .filter(|token| !token.trim().is_empty()),
            supports_progress,
            sender: connection.sender.clone(),
            prompts: prompts.clone(),
            roots: roots.clone(),
            reported_errors: HashSet::new(),
            logged_missing_config: HashSet::new(),
            prompted_roots: HashSet::new(),
            waiting_for_setup: HashMap::new(),
            next_request: 0,
        };
        move || analyzer.run(&queue)
    });

    let result = main_loop(&connection, &options, &roots, &queue, &prompts);
    queue.close();
    if worker.join().is_err() {
        eprintln!("codacy-lsp: analysis thread panicked");
    }
    drop(connection);
    io_threads.join()?;
    result
}

fn main_loop(
    connection: &Connection,
    options: &Options,
    roots: &[PathBuf],
    queue: &Queue,
    prompts: &PendingPrompts,
) -> Result<()> {
    for message in &connection.receiver {
        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    return Ok(());
                }
                if request.method == ExecuteCommand::METHOD {
                    let params: ExecuteCommandParams = serde_json::from_value(request.params)?;
                    let response = if params.command == ANALYZE_MODIFIED_COMMAND {
                        // Answer at once: analyzing can take minutes, and the
                        // results arrive as diagnostics.
                        queue.push(Task::AnalyzeModified);
                        Response::new_ok(request.id, serde_json::Value::Null)
                    } else if params.command == SET_UP_COMMAND {
                        match set_up_request(&params.arguments, roots) {
                            Ok(Some(root)) => {
                                queue.push(Task::SetUp(root));
                                Response::new_ok(request.id, serde_json::Value::Null)
                            }
                            // Another instance of the server has that folder.
                            Ok(None) => Response::new_ok(request.id, serde_json::Value::Null),
                            Err(error) => Response::new_err(
                                request.id,
                                lsp_server::ErrorCode::InvalidParams as i32,
                                error,
                            ),
                        }
                    } else {
                        Response::new_err(
                            request.id,
                            lsp_server::ErrorCode::InvalidParams as i32,
                            format!("unknown command {}", params.command),
                        )
                    };
                    connection.sender.send(Message::Response(response))?;
                    continue;
                }
                connection.sender.send(Message::Response(Response::new_err(
                    request.id,
                    lsp_server::ErrorCode::MethodNotFound as i32,
                    format!("unsupported request {}", request.method),
                )))?;
            }
            Message::Notification(notification) => {
                let uri = match notification.method.as_str() {
                    DidOpenTextDocument::METHOD if options.analyze_on_open => {
                        let params: lsp_types::DidOpenTextDocumentParams =
                            serde_json::from_value(notification.params)?;
                        params.text_document.uri
                    }
                    DidSaveTextDocument::METHOD => {
                        let params: lsp_types::DidSaveTextDocumentParams =
                            serde_json::from_value(notification.params)?;
                        params.text_document.uri
                    }
                    _ => continue,
                };
                if let Some(job) = Job::for_uri(uri, roots) {
                    queue.push(Task::Analyze(job));
                }
            }
            Message::Response(response) => {
                let root = prompts
                    .lock()
                    .ok()
                    .and_then(|mut prompts| prompts.remove(&response.id));
                let Some(root) = root else {
                    continue;
                };
                let chosen: Option<MessageActionItem> = response
                    .result
                    .and_then(|result| serde_json::from_value(result).ok());
                if chosen.is_some_and(|action| action.title == SET_UP_ACTION) {
                    queue.push(Task::SetUp(root));
                }
            }
        }
    }
    Ok(())
}

fn workspace_roots(params: &InitializeParams) -> Vec<PathBuf> {
    let folders = params
        .workspace_folders
        .iter()
        .flatten()
        .map(|folder| &folder.uri);
    #[allow(deprecated)]
    let root_uri = params.root_uri.iter();
    let mut roots: Vec<PathBuf> = folders
        .chain(root_uri)
        .filter_map(|uri| uri.to_file_path().ok())
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Job {
    uri: Url,
    path: PathBuf,
    /// The workspace root the file is in. The search for `.codacy/` stops
    /// here so a config above the project can't be picked up by accident.
    root: PathBuf,
}

impl Job {
    fn for_uri(uri: Url, roots: &[PathBuf]) -> Option<Self> {
        let path = uri.to_file_path().ok()?;
        let root = roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())?
            .clone();
        let in_config_directory = path
            .strip_prefix(&root)
            .ok()?
            .components()
            .any(|component| component.as_os_str() == CONFIG_DIRECTORY);
        if in_config_directory {
            return None;
        }
        Some(Self { uri, path, root })
    }

    fn config_directory(&self) -> Option<&Path> {
        self.path
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(&self.root))
            .find(|directory| directory.join(CONFIG_DIRECTORY).join(CONFIG_FILE).is_file())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Task {
    Analyze(Job),
    /// Run `codacy-cli init` and `install` in this workspace root.
    SetUp(PathBuf),
    /// Analyze every file git reports as changed in the workspace roots.
    AnalyzeModified,
}

/// Work waiting for the worker. A file saved again while it is still waiting
/// is analyzed once; a file saved while it is being analyzed is queued again
/// so the result reflects the latest save.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<Task>,
    queued: HashSet<Task>,
    closed: bool,
}

impl Queue {
    fn push(&self, task: Task) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.queued.insert(task.clone()) {
            state.pending.push_back(task);
            self.ready.notify_one();
        }
    }

    fn pop(&self) -> Option<Task> {
        let mut state = self.state.lock().ok()?;
        loop {
            if state.closed {
                return None;
            }
            if let Some(task) = state.pending.pop_front() {
                state.queued.remove(&task);
                return Some(task);
            }
            state = self.ready.wait(state).ok()?;
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
        }
        self.ready.notify_all();
    }
}

/// Runs codacy-cli one file at a time. Runs are kept sequential because the
/// first run installs tools into `.codacy/`, and parallel installs of the
/// same tool would race.
struct Analyzer {
    cli: PathBuf,
    timeout: Duration,
    offer_setup: bool,
    project_token: Option<String>,
    supports_progress: bool,
    sender: crossbeam_channel::Sender<Message>,
    prompts: PendingPrompts,
    roots: Vec<PathBuf>,
    reported_errors: HashSet<String>,
    logged_missing_config: HashSet<PathBuf>,
    prompted_roots: HashSet<PathBuf>,
    /// Files opened or saved in a root while its setup prompt was open, so
    /// they can be analyzed as soon as setup finishes.
    waiting_for_setup: HashMap<PathBuf, Vec<Job>>,
    next_request: u64,
}

impl Analyzer {
    fn run(mut self, queue: &Queue) {
        while let Some(task) = queue.pop() {
            let result = match &task {
                Task::Analyze(job) => self.analyze(job),
                Task::SetUp(root) => self.set_up(root).map(|ready| {
                    for job in ready {
                        queue.push(Task::Analyze(job));
                    }
                }),
                Task::AnalyzeModified => self.analyze_modified(),
            };
            if let Err(error) = result {
                self.report_error(&format!("{error:#}"));
            }
        }
    }

    fn handle_missing_config(&mut self, job: &Job) {
        if self.offer_setup {
            if self.prompted_roots.insert(job.root.clone()) {
                self.offer_to_set_up(&job.root);
            }
            let waiting = self.waiting_for_setup.entry(job.root.clone()).or_default();
            if !waiting.contains(job) {
                waiting.push(job.clone());
            }
            return;
        }
        if self.logged_missing_config.insert(job.root.clone()) {
            self.log(
                MessageType::INFO,
                format!(
                    "No {CONFIG_DIRECTORY}/{CONFIG_FILE} in {}; run `codacy-cli init` there to enable Codacy analysis",
                    job.root.display()
                ),
            );
        }
    }

    fn offer_to_set_up(&mut self, root: &Path) {
        let project = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        let source = match (&self.project_token, git_repository(root)) {
            (Some(_), Some(repository)) => format!(
                "with the tool settings {} uses on Codacy Cloud",
                repository.display_name()
            ),
            _ => "with Codacy's default rules".to_string(),
        };
        let id = self.next_request_id();
        if let Ok(mut prompts) = self.prompts.lock() {
            prompts.insert(id.clone(), root.to_path_buf());
        }
        self.send(Message::Request(Request::new(
            id,
            ShowMessageRequest::METHOD.to_string(),
            ShowMessageRequestParams {
                typ: MessageType::INFO,
                message: format!(
                    "Codacy isn't set up in {project}. Set it up {source}? This adds a .codacy folder to the project."
                ),
                actions: Some(vec![
                    MessageActionItem {
                        title: SET_UP_ACTION.to_string(),
                        properties: HashMap::new(),
                    },
                    MessageActionItem {
                        title: NOT_NOW_ACTION.to_string(),
                        properties: HashMap::new(),
                    },
                ]),
            },
        )));
    }

    /// Returns the files that were waiting for this root to be set up.
    fn set_up(&mut self, root: &Path) -> Result<Vec<Job>> {
        // Set up now, so the prompt has nothing left to offer.
        self.prompted_roots.insert(root.to_path_buf());
        let waiting = self.waiting_for_setup.remove(root).unwrap_or_default();
        let progress = self.begin_progress("Setting up Codacy", "Creating configuration");

        let mut warning = None;
        let cloud = self.project_token.clone().zip(git_repository(root));
        let initialized_from_cloud = match cloud {
            Some((token, repository)) => {
                let mut command = cloud_init_command(&self.cli, &repository, &token);
                let outcome = self.run_cli(command.current_dir(root))?;
                if !outcome.success {
                    warning = Some(format!(
                        "Couldn't load {}'s settings from Codacy Cloud ({}), so Codacy's default rules are used instead.",
                        repository.display_name(),
                        last_line(&outcome.combined()).unwrap_or("no output")
                    ));
                }
                outcome.success
            }
            None => false,
        };
        if !initialized_from_cloud {
            let outcome = self.run_cli(Command::new(&self.cli).arg("init").current_dir(root))?;
            if !outcome.success {
                self.end_progress(progress, "Failed");
                bail!(
                    "`codacy-cli init` failed in {}: {}",
                    root.display(),
                    last_line(&outcome.combined()).unwrap_or("no output")
                );
            }
        }

        self.report_progress(
            &progress,
            "Installing analysis tools (this can take a few minutes)",
        );
        let outcome = self.run_cli(Command::new(&self.cli).arg("install").current_dir(root))?;
        if !outcome.success {
            // Analysis installs any missing tool itself, so this is not fatal.
            self.log(
                MessageType::WARNING,
                format!(
                    "`codacy-cli install` failed in {}; tools will be installed on first analysis instead: {}",
                    root.display(),
                    last_line(&outcome.combined()).unwrap_or("no output")
                ),
            );
        }
        self.end_progress(progress, "Done");

        if let Some(warning) = warning {
            self.show_message(MessageType::WARNING, warning);
        }
        Ok(waiting)
    }

    fn run_cli(&self, command: &mut Command) -> Result<CliOutcome> {
        let description = command
            .get_args()
            .next()
            .map(|argument| argument.to_string_lossy().into_owned())
            .unwrap_or_default();
        match run_with_timeout(command, self.timeout) {
            Ok(outcome) => {
                let output = outcome.combined();
                if !output.is_empty() {
                    self.log(
                        MessageType::LOG,
                        format!("codacy-cli {description}:\n{output}"),
                    );
                }
                Ok(outcome)
            }
            Err(error) if is_not_found(&error) => bail!(
                "codacy-cli was not found at `{}`. Install it with `brew install codacy/codacy-cli-v2/codacy-cli-v2`, or set `lsp.codacy.initialization_options.cliPath`",
                self.cli.display()
            ),
            Err(error) => Err(error),
        }
    }

    fn analyze(&mut self, job: &Job) -> Result<()> {
        let Some(config_directory) = job.config_directory().map(Path::to_path_buf) else {
            self.handle_missing_config(job);
            return Ok(());
        };
        let file_name = job
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let progress = self.begin_progress("Codacy", &format!("Analyzing {file_name}"));
        let result = self.analyze_batch(&config_directory, std::slice::from_ref(job));
        self.end_progress(progress, "");
        result
    }

    fn analyze_modified(&mut self) -> Result<()> {
        let mut jobs = Vec::new();
        for root in self.roots.clone() {
            match modified_files(&root) {
                Ok(paths) => {
                    jobs.extend(paths.into_iter().filter_map(|path| {
                        Job::for_uri(Url::from_file_path(path).ok()?, &self.roots)
                    }))
                }
                Err(error) => self.log(
                    MessageType::WARNING,
                    format!("listing modified files in {}: {error:#}", root.display()),
                ),
            }
        }
        jobs.sort_by(|a, b| a.path.cmp(&b.path));
        jobs.dedup();
        if jobs.is_empty() {
            self.show_message(
                MessageType::INFO,
                "No modified files to analyze.".to_string(),
            );
            return Ok(());
        }

        let (batches, unconfigured) = batches(jobs);
        for job in &unconfigured {
            self.handle_missing_config(job);
        }
        let total = batches.iter().map(|(_, jobs)| jobs.len()).sum::<usize>();
        if total == 0 {
            return Ok(());
        }
        let progress = self.begin_progress(
            "Codacy",
            &format!("Analyzing {total} modified {}", plural_files(total)),
        );
        let mut done = 0;
        for (config_directory, jobs) in &batches {
            self.report_progress(&progress, &format!("{done} of {total} files"));
            if let Err(error) = self.analyze_batch(config_directory, jobs) {
                self.report_error(&format!("{error:#}"));
            }
            done += jobs.len();
        }
        self.end_progress(progress, "Done");
        Ok(())
    }

    /// Runs codacy-cli on `jobs`, which all belong to `config_directory`, and
    /// publishes each file's diagnostics, clearing those of files that came
    /// back clean.
    fn analyze_batch(&mut self, config_directory: &Path, jobs: &[Job]) -> Result<()> {
        let relative_paths = jobs
            .iter()
            .map(|job| {
                job.path
                    .strip_prefix(config_directory)
                    .map(Path::to_path_buf)
                    .context("file is outside its Codacy project")
            })
            .collect::<Result<Vec<_>>>()?;
        let report = self.run_analysis(config_directory, None, &relative_paths)?;
        let texts = jobs
            .iter()
            .map(|job| std::fs::read_to_string(&job.path).unwrap_or_default())
            .collect::<Vec<_>>();
        let targets = jobs
            .iter()
            .zip(&texts)
            .map(|(job, text)| sarif::Target {
                path: &job.path,
                text,
            })
            .collect::<Vec<_>>();
        let mut diagnostics = match report {
            Some(report) => self.parse_report(&report, config_directory, &targets)?,
            None => vec![Vec::new(); jobs.len()],
        };

        // Trivy takes a single path, so in a run over several files it fails
        // and reports nothing. Run it on its own for each file instead.
        if jobs.len() > 1 && uses_tool(config_directory, SINGLE_PATH_TOOL) {
            for (index, relative_path) in relative_paths.iter().enumerate() {
                let report = match self.run_analysis(
                    config_directory,
                    Some(SINGLE_PATH_TOOL),
                    std::slice::from_ref(relative_path),
                ) {
                    Ok(Some(report)) => report,
                    Ok(None) => continue,
                    Err(error) => {
                        self.log(MessageType::WARNING, format!("{error:#}"));
                        continue;
                    }
                };
                match self.parse_report(&report, config_directory, &targets[index..=index]) {
                    Ok(mut parsed) => diagnostics[index].append(&mut parsed[0]),
                    Err(error) => self.log(MessageType::WARNING, format!("{error:#}")),
                }
            }
        }

        for (job, diagnostics) in jobs.iter().zip(diagnostics) {
            self.send(Message::Notification(Notification::new(
                PublishDiagnostics::METHOD.to_string(),
                PublishDiagnosticsParams {
                    uri: job.uri.clone(),
                    diagnostics,
                    version: None,
                },
            )));
        }
        Ok(())
    }

    fn parse_report(
        &self,
        report: &[u8],
        config_directory: &Path,
        targets: &[sarif::Target],
    ) -> Result<Vec<Vec<lsp_types::Diagnostic>>> {
        let parsed = sarif::diagnostics_for_files(report, config_directory, targets)?;
        for skipped in &parsed.skipped_runs {
            self.log(MessageType::WARNING, format!("skipped SARIF {skipped}"));
        }
        Ok(parsed.diagnostics)
    }

    /// Runs `codacy-cli analyze` on `relative_paths` in `config_directory`,
    /// with every configured tool or only `tool`, and returns the SARIF report.
    /// `None` means no tool handles these files, so codacy-cli wrote nothing.
    fn run_analysis(
        &self,
        config_directory: &Path,
        tool: Option<&str>,
        relative_paths: &[PathBuf],
    ) -> Result<Option<Vec<u8>>> {
        let mut description = match relative_paths {
            [only] => only.display().to_string(),
            paths => format!("{} files", paths.len()),
        };
        if let Some(tool) = tool {
            description = format!("{description} ({tool})");
        }

        // A fresh directory only this user can open, so another local user
        // can't plant or redirect the report on a shared /tmp.
        let output_directory = tempfile::Builder::new()
            .prefix("codacy-lsp-")
            .tempdir()
            .context("creating a directory for the analysis report")?;
        let output_path = output_directory.path().join("report.sarif");
        let mut command = Command::new(&self.cli);
        command
            .arg("analyze")
            .arg("--format")
            .arg("sarif")
            .arg("--output")
            .arg(&output_path);
        if let Some(tool) = tool {
            command.arg("--tool").arg(tool);
        }
        command.args(relative_paths).current_dir(config_directory);
        let outcome = run_with_timeout(&mut command, self.timeout);
        let report = std::fs::read(&output_path);
        if let Err(error) = output_directory.close() {
            self.log(
                MessageType::WARNING,
                format!("removing the analysis report directory: {error}"),
            );
        }

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) if is_not_found(&error) => bail!(
                "codacy-cli was not found at `{}`. Install it with `brew install codacy/codacy-cli-v2/codacy-cli-v2`, or set `lsp.codacy.initialization_options.cliPath`",
                self.cli.display()
            ),
            Err(error) => return Err(error),
        };
        let log_output = outcome.combined();
        if !log_output.is_empty() {
            self.log(
                MessageType::LOG,
                format!("codacy-cli on {description}:\n{log_output}"),
            );
        }
        if !outcome.success {
            bail!(
                "codacy-cli failed on {description}: {}",
                last_line(&log_output).unwrap_or("no output")
            );
        }
        match report {
            Ok(report) => Ok(Some(report)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", output_path.display())),
        }
    }

    fn next_request_id(&mut self) -> RequestId {
        self.next_request += 1;
        RequestId::from(format!("codacy-{}", self.next_request))
    }

    fn begin_progress(&mut self, title: &str, message: &str) -> Option<NumberOrString> {
        if !self.supports_progress {
            return None;
        }
        let token = NumberOrString::String(format!("codacy-progress-{}", self.next_request + 1));
        let id = self.next_request_id();
        self.send(Message::Request(Request::new(
            id,
            WorkDoneProgressCreate::METHOD.to_string(),
            WorkDoneProgressCreateParams {
                token: token.clone(),
            },
        )));
        self.send_progress(
            &token,
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: title.to_string(),
                message: Some(message.to_string()),
                ..WorkDoneProgressBegin::default()
            }),
        );
        Some(token)
    }

    fn report_progress(&self, token: &Option<NumberOrString>, message: &str) {
        if let Some(token) = token {
            self.send_progress(
                token,
                WorkDoneProgress::Report(WorkDoneProgressReport {
                    message: Some(message.to_string()),
                    ..WorkDoneProgressReport::default()
                }),
            );
        }
    }

    fn end_progress(&self, token: Option<NumberOrString>, message: &str) {
        if let Some(token) = token {
            self.send_progress(
                &token,
                WorkDoneProgress::End(WorkDoneProgressEnd {
                    message: (!message.is_empty()).then(|| message.to_string()),
                }),
            );
        }
    }

    fn send_progress(&self, token: &NumberOrString, value: WorkDoneProgress) {
        self.send(Message::Notification(Notification::new(
            Progress::METHOD.to_string(),
            ProgressParams {
                token: token.clone(),
                value: ProgressParamsValue::WorkDone(value),
            },
        )));
    }

    fn show_message(&self, typ: MessageType, message: String) {
        self.send(Message::Notification(Notification::new(
            ShowMessage::METHOD.to_string(),
            ShowMessageParams {
                typ,
                message: format!("Codacy: {message}"),
            },
        )));
    }

    /// Shows each distinct error once per session so a broken setup doesn't
    /// pop a message on every save; every occurrence still goes to the log.
    fn report_error(&mut self, message: &str) {
        self.log(MessageType::ERROR, message.to_string());
        if self.reported_errors.insert(message.to_string()) {
            self.show_message(MessageType::ERROR, message.to_string());
        }
    }

    fn log(&self, typ: MessageType, message: String) {
        self.send(Message::Notification(Notification::new(
            LogMessage::METHOD.to_string(),
            LogMessageParams { typ, message },
        )));
    }

    fn send(&self, message: Message) {
        if self.sender.send(message).is_err() {
            eprintln!("codacy-lsp: client connection closed");
        }
    }
}

/// Whether `.codacy/codacy.yaml` in `config_directory` lists `tool` under
/// `tools:`, as `- trivy@0.69.3`. Naming a tool codacy-cli isn't configured
/// for would make it install that tool, so this is checked first.
fn uses_tool(config_directory: &Path, tool: &str) -> bool {
    let Ok(config) =
        std::fs::read_to_string(config_directory.join(CONFIG_DIRECTORY).join(CONFIG_FILE))
    else {
        return false;
    };
    config_lists_tool(&config, tool)
}

fn config_lists_tool(config: &str, tool: &str) -> bool {
    let mut in_tools = false;
    for line in config.lines() {
        if !line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
            in_tools = line.trim_end() == "tools:";
            continue;
        }
        if !in_tools {
            continue;
        }
        let entry = line.trim().trim_start_matches('-').trim();
        let name = entry.split('@').next().unwrap_or_default();
        if name == tool {
            return true;
        }
    }
    false
}

fn plural_files(count: usize) -> &'static str {
    if count == 1 { "file" } else { "files" }
}

/// Files git reports as changed in `root` compared with HEAD, staged or not,
/// plus untracked files that aren't ignored, as absolute paths. Deleted files
/// are left out.
fn modified_files(root: &Path) -> Result<Vec<PathBuf>> {
    let changed = match git_paths(
        root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--relative",
            "--diff-filter=d",
            "HEAD",
        ],
    ) {
        Ok(paths) => paths,
        // A repository with no commits has no HEAD; everything in it is new.
        Err(_) => git_paths(root, &["ls-files", "-z", "--cached"])?,
    };
    let untracked = git_paths(root, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut paths = changed
        .into_iter()
        .chain(untracked)
        .map(|path| root.join(path))
        .filter(|path| path.is_file() && has_a_known_kind(path))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Whether codacy-cli can tell what kind of file `path` is. It runs every
/// configured tool on files it can't place, so a file without an extension,
/// like a version or channel name, came back with Pylint and Go linter
/// errors about its one word. Files named for what they are still count.
fn has_a_known_kind(path: &Path) -> bool {
    const KNOWN_NAMES: [&str; 3] = ["Dockerfile", "Containerfile", "Jenkinsfile"];
    if path.extension().is_some() {
        return true;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            KNOWN_NAMES
                .iter()
                .any(|known| name == *known || name.starts_with(&format!("{known}.")))
        })
}

/// Runs git in `directory` and splits its NUL-separated output into paths,
/// which are relative to `directory`.
fn git_paths(directory: &Path, arguments: &[&str]) -> Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .context("running git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git {} failed: {}",
            arguments.first().copied().unwrap_or_default(),
            last_line(&stderr).unwrap_or("no output")
        );
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(String::from_utf8_lossy(path).into_owned()))
        .collect())
}

/// Reads a set-up request's folder. `Ok(None)` when the folder isn't one of
/// this server's, so a different instance handles it.
fn set_up_request(
    arguments: &[serde_json::Value],
    roots: &[PathBuf],
) -> std::result::Result<Option<PathBuf>, String> {
    let [serde_json::Value::String(folder)] = arguments else {
        return Err(format!("{SET_UP_COMMAND} takes the folder to set up"));
    };
    let folder = PathBuf::from(folder);
    if !roots.contains(&folder) {
        return Ok(None);
    }
    if folder.join(CONFIG_DIRECTORY).join(CONFIG_FILE).is_file() {
        return Err(format!("{} is already set up for Codacy", folder.display()));
    }
    Ok(Some(folder))
}

/// Splits jobs into codacy-cli runs: one config directory and one kind of
/// file per run, so each tool is only given files it handles, and at most
/// [`BATCH_SIZE`] files each. Jobs outside any Codacy project come back
/// separately.
fn batches(jobs: Vec<Job>) -> (Vec<(PathBuf, Vec<Job>)>, Vec<Job>) {
    let mut groups = std::collections::BTreeMap::<(PathBuf, String), Vec<Job>>::new();
    let mut unconfigured = Vec::new();
    for job in jobs {
        let Some(config_directory) = job.config_directory().map(Path::to_path_buf) else {
            unconfigured.push(job);
            continue;
        };
        let kind = job
            .path
            .extension()
            .map(|extension| extension.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| {
                job.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        groups
            .entry((config_directory, kind))
            .or_default()
            .push(job);
    }
    let batches = groups
        .into_iter()
        .flat_map(|((config_directory, _), jobs)| {
            jobs.chunks(BATCH_SIZE)
                .map(|chunk| (config_directory.clone(), chunk.to_vec()))
                .collect::<Vec<_>>()
        })
        .collect();
    (batches, unconfigured)
}

struct CliOutcome {
    success: bool,
    stdout: String,
    stderr: String,
}

impl CliOutcome {
    fn combined(&self) -> String {
        [self.stdout.trim(), self.stderr.trim()]
            .into_iter()
            .filter(|output| !output.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The variable codacy-cli reads a repository API token from.
const PROJECT_TOKEN_VARIABLE: &str = "CODACY_PROJECT_TOKEN";

/// `codacy-cli init` for a repository on Codacy Cloud. The token goes in the
/// environment rather than on the command line, where any process on the
/// machine could read it. codacy-cli only takes a repository token that way,
/// not an account token, which is also why the extension asks for the
/// narrower repository token.
fn cloud_init_command(cli: &Path, repository: &GitRepository, token: &str) -> Command {
    let mut command = Command::new(cli);
    command
        .arg("init")
        .arg("--provider")
        .arg(repository.provider)
        .arg("--organization")
        .arg(&repository.organization)
        .arg("--repository")
        .arg(&repository.name)
        .env(PROJECT_TOKEN_VARIABLE, token);
    command
}

#[derive(Debug, PartialEq, Eq)]
struct GitRepository {
    /// codacy-cli's provider code: `gh`, `gl` or `bb`.
    provider: &'static str,
    organization: String,
    name: String,
}

impl GitRepository {
    fn display_name(&self) -> String {
        format!("{}/{}", self.organization, self.name)
    }
}

fn git_repository(root: &Path) -> Option<GitRepository> {
    let output = Command::new("git")
        .arg("remote")
        .arg("get-url")
        .arg("origin")
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_remote_url(String::from_utf8_lossy(&output.stdout).trim())
}

/// Reads the provider, organization and repository from a GitHub, GitLab or
/// Bitbucket remote in https, ssh or scp-like form.
fn parse_remote_url(url: &str) -> Option<GitRepository> {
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
    Some(GitRepository {
        provider,
        organization: organization.to_string(),
        name: name.to_string(),
    })
}

fn run_with_timeout(command: &mut Command, timeout: Duration) -> Result<CliOutcome> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Drain both pipes while waiting; a tool that fills a pipe buffer would
    // otherwise block forever and look like a timeout.
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().context("stopping codacy-cli after timeout")?;
            child.wait()?;
            bail!(
                "codacy-cli took longer than {}s and was stopped",
                timeout.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(100));
    };

    Ok(CliOutcome {
        success: status.success(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn read_in_background<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe
            && let Err(error) = pipe.read_to_end(&mut bytes)
        {
            eprintln!("codacy-lsp: reading codacy-cli output: {error}");
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// The last non-empty line of codacy-cli's output, without the timestamp Go's
/// `log` package puts in front of it.
fn last_line(text: &str) -> Option<&str> {
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let is_timestamp = line.len() > 20
        && line.is_char_boundary(20)
        && line[..20]
            .bytes()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 => byte == b'/',
                10 | 19 => byte == b' ',
                13 | 16 => byte == b':',
                _ => byte.is_ascii_digit(),
            });
    Some(if is_timestamp { &line[20..] } else { line })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_the_nearest_config_without_leaving_the_root() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let outside = directory.path();
        let root = outside.join("project");
        let nested = root.join("packages/web/src");
        fs::create_dir_all(&nested).expect("creating dirs");
        fs::create_dir_all(outside.join(CONFIG_DIRECTORY)).expect("creating outer config dir");
        fs::write(outside.join(CONFIG_DIRECTORY).join(CONFIG_FILE), "").expect("writing config");

        let uri = Url::from_file_path(nested.join("app.js")).expect("file url");
        let job = Job::for_uri(uri.clone(), std::slice::from_ref(&root)).expect("job");
        assert_eq!(job.config_directory(), None);

        fs::create_dir_all(root.join(CONFIG_DIRECTORY)).expect("creating root config dir");
        fs::write(root.join(CONFIG_DIRECTORY).join(CONFIG_FILE), "").expect("writing config");
        assert_eq!(job.config_directory(), Some(root.as_path()));

        let package = root.join("packages/web");
        fs::create_dir_all(package.join(CONFIG_DIRECTORY)).expect("creating package config dir");
        fs::write(package.join(CONFIG_DIRECTORY).join(CONFIG_FILE), "").expect("writing config");
        assert_eq!(job.config_directory(), Some(package.as_path()));
    }

    #[test]
    fn ignores_files_outside_roots_and_inside_the_config_directory() {
        let root = PathBuf::from("/work/project");
        let roots = [root.clone(), root.join("packages/web")];
        let outside = Url::parse("file:///elsewhere/a.js").expect("url");
        assert!(Job::for_uri(outside, &roots).is_none());

        let config = Url::parse("file:///work/project/.codacy/codacy.yaml").expect("url");
        assert!(Job::for_uri(config, &roots).is_none());

        let nested = Url::parse("file:///work/project/packages/web/a.js").expect("url");
        let job = Job::for_uri(nested, &roots).expect("job");
        assert_eq!(job.root, root.join("packages/web"));
    }

    #[test]
    fn queue_deduplicates_waiting_jobs_but_requeues_after_pop() {
        let queue = Queue::default();
        let job = Job {
            uri: Url::parse("file:///work/a.js").expect("url"),
            path: PathBuf::from("/work/a.js"),
            root: PathBuf::from("/work"),
        };
        queue.push(Task::Analyze(job.clone()));
        queue.push(Task::Analyze(job.clone()));
        assert!(queue.pop().is_some());
        queue.push(Task::Analyze(job.clone()));
        queue.close();
        assert!(queue.pop().is_none());
    }

    #[test]
    fn last_line_drops_go_log_timestamps() {
        assert_eq!(
            last_line("noise\n2026/12/08 14:10:53 failed to get repository tools\n\n"),
            Some("failed to get repository tools")
        );
        assert_eq!(last_line("plain error"), Some("plain error"));
        assert_eq!(last_line("  \n"), None);
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(arguments)
            .current_dir(directory)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("running git");
        assert!(status.success(), "git {arguments:?} failed");
    }

    #[test]
    fn modified_files_lists_changes_and_untracked_files_but_not_deletions_or_ignored() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let repository = directory.path();
        let write = |path: &str, text: &str| {
            let path = repository.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("creating dirs");
            fs::write(path, text).expect("writing file");
        };
        git(repository, &["init", "-q"]);
        write("unchanged.js", "a\n");
        write("edited.js", "a\n");
        write("staged.js", "a\n");
        write("deleted.js", "a\n");
        write(".gitignore", "ignored.js\n");
        git(repository, &["add", "."]);
        git(repository, &["commit", "-q", "-m", "initial"]);

        write("edited.js", "b\n");
        write("staged.js", "b\n");
        git(repository, &["add", "staged.js"]);
        fs::remove_file(repository.join("deleted.js")).expect("deleting file");
        write("src/new.py", "x = 1\n");
        write("ignored.js", "a\n");
        // No extension: codacy-cli can't tell what it is, so it's skipped.
        write("RELEASE_CHANNEL", "beta\n");
        write("Dockerfile", "FROM scratch\n");

        let names = |root: &Path| {
            modified_files(root)
                .expect("listing modified files")
                .into_iter()
                .map(|path| {
                    path.strip_prefix(repository)
                        .expect("inside the repository")
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(repository),
            vec!["Dockerfile", "edited.js", "src/new.py", "staged.js"]
        );
        // From a subfolder, only what's inside it.
        assert_eq!(names(&repository.join("src")), vec!["src/new.py"]);
    }

    #[test]
    fn modified_files_works_before_the_first_commit() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let repository = directory.path();
        git(repository, &["init", "-q"]);
        fs::write(repository.join("added.js"), "a\n").expect("writing file");
        git(repository, &["add", "added.js"]);
        fs::write(repository.join("loose.js"), "a\n").expect("writing file");
        let names = modified_files(repository)
            .expect("listing modified files")
            .into_iter()
            .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["added.js", "loose.js"]);
    }

    #[test]
    fn batches_group_by_project_and_file_kind() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let root = directory.path().to_path_buf();
        let package = root.join("packages/web");
        for config in [&root, &package] {
            fs::create_dir_all(config.join(CONFIG_DIRECTORY)).expect("creating config dir");
            fs::write(config.join(CONFIG_DIRECTORY).join(CONFIG_FILE), "").expect("writing config");
        }
        let job = |path: PathBuf| Job {
            uri: Url::from_file_path(&path).expect("file url"),
            path,
            root: root.clone(),
        };
        let mut jobs = (0..BATCH_SIZE + 1)
            .map(|index| job(root.join(format!("src/{index}.js"))))
            .collect::<Vec<_>>();
        jobs.push(job(root.join("src/tool.PY")));
        jobs.push(job(package.join("app.js")));

        let (batches, unconfigured) = batches(jobs);
        assert!(unconfigured.is_empty());
        let shape = batches
            .iter()
            .map(|(config, jobs)| (config.clone(), jobs.len()))
            .collect::<Vec<_>>();
        assert_eq!(
            shape,
            vec![
                (root.clone(), BATCH_SIZE),
                (root.clone(), 1),
                (root.clone(), 1),
                (package.clone(), 1),
            ]
        );
    }

    #[test]
    fn reads_tools_from_codacy_yaml() {
        let config = "runtimes:\n    - node@22.23.4\n    - trivy-fake@1\ntools:\n    - eslint@8.57.0\n    - trivy@0.69.3\n";
        assert!(config_lists_tool(config, "trivy"));
        assert!(config_lists_tool(config, "eslint"));
        assert!(!config_lists_tool(config, "node"));
        assert!(!config_lists_tool(config, "trivy-fake"));
        assert!(!config_lists_tool("tools:\n    - eslint@8.57.0\n", "trivy"));
    }

    #[test]
    fn cloud_init_passes_the_token_only_in_the_environment() {
        let repository = GitRepository {
            provider: "gh",
            organization: "team".to_string(),
            name: "service".to_string(),
        };
        let command = cloud_init_command(Path::new("codacy-cli"), &repository, "s3cret");
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            !arguments.iter().any(|argument| argument.contains("s3cret")),
            "{arguments:?}"
        );
        assert!(!arguments.iter().any(|argument| argument.contains("token")));
        let token = command
            .get_envs()
            .find(|(name, _)| *name == PROJECT_TOKEN_VARIABLE)
            .and_then(|(_, value)| value);
        assert_eq!(
            token.map(|value| value.to_string_lossy().into_owned()),
            Some("s3cret".to_string())
        );
    }

    #[test]
    fn set_up_requests_name_one_of_this_servers_folders() {
        let directory = tempfile::tempdir().expect("creating temp dir");
        let mine = directory.path().join("mine");
        let configured = directory.path().join("configured");
        fs::create_dir_all(configured.join(CONFIG_DIRECTORY)).expect("creating config dir");
        fs::write(configured.join(CONFIG_DIRECTORY).join(CONFIG_FILE), "").expect("writing");
        let roots = [mine.clone(), configured.clone()];
        let argument = |path: &Path| vec![serde_json::json!(path.to_string_lossy())];

        assert_eq!(
            set_up_request(&argument(&mine), &roots),
            Ok(Some(mine.clone()))
        );
        assert_eq!(
            set_up_request(&argument(&directory.path().join("other")), &roots),
            Ok(None),
            "another server's folder"
        );
        assert!(
            set_up_request(&argument(&configured), &roots)
                .unwrap_err()
                .contains("already set up")
        );
        assert!(set_up_request(&[], &roots).is_err());
    }

    #[test]
    fn parses_hosted_git_remotes() {
        let expected = |provider, organization: &str, name: &str| {
            Some(GitRepository {
                provider,
                organization: organization.to_string(),
                name: name.to_string(),
            })
        };
        assert_eq!(
            parse_remote_url("git@github.com:paterschris/lathe.git"),
            expected("gh", "paterschris", "lathe")
        );
        assert_eq!(
            parse_remote_url("https://github.com/paterschris/lathe"),
            expected("gh", "paterschris", "lathe")
        );
        assert_eq!(
            parse_remote_url("https://user@bitbucket.org/team/service.git"),
            expected("bb", "team", "service")
        );
        assert_eq!(
            parse_remote_url("ssh://git@gitlab.com:22/group/sub/project.git"),
            expected("gl", "group/sub", "project")
        );
        assert_eq!(parse_remote_url("git@example.com:team/repo.git"), None);
        assert_eq!(parse_remote_url("https://github.com/only-owner"), None);
    }
}
