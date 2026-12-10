//! The language server: tracks open documents and publishes findings and verdicts as
//! diagnostics.
//!
//! Code rules run on every change. Judgment rules run on open and on save, one paragraph per
//! request, on a worker thread. Verdicts are cached by the paragraph's text and the questions
//! asked, so a paragraph is judged again only after it or its questions change.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, Sender, never, select, unbounded};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    LogMessage, Notification as _, PublishDiagnostics,
};
use lsp_types::request::{CodeActionRequest, Request as _};
use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, Diagnostic, DiagnosticSeverity, InitializeParams,
    InitializeResult, LogMessageParams, MessageType, NumberOrString, Position,
    PublishDiagnosticsParams, ServerCapabilities, ServerInfo, TextDocumentSyncCapability,
    TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions, TextEdit, Uri,
    WorkspaceEdit,
};
use serde::de::DeserializeOwned;

use crate::config::{self, Config, Settings};
use crate::judge::{Endpoint, JudgeError, Question, Verdict};
use crate::position::{Encoding, LineIndex};
use crate::rules;
use crate::text::{self, Language};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const SOURCE: &str = "plainly";

struct Document {
    text: String,
    language: Language,
    version: i32,
    config: Arc<Config>,
    /// The verdict key of every prose block in `text`.
    paragraphs: HashSet<u64>,
}

impl Document {
    fn new(text: String, language: Language, version: i32, config: Arc<Config>) -> Self {
        let mut document = Self { text, language, version, config, paragraphs: HashSet::new() };
        document.index();
        document
    }

    fn replace(&mut self, text: String, version: i32) {
        self.text = text;
        self.version = version;
        self.index();
    }

    fn configure(&mut self, config: Arc<Config>) {
        self.config = config;
        self.index();
    }

    fn index(&mut self) {
        let prose = text::prose(&self.text, self.language);
        self.paragraphs = prose.blocks.into_iter().map(|block| self.key(block)).collect();
    }

    /// The verdict key of the block at `range`: its text and the questions asked about it.
    fn key(&self, range: std::ops::Range<usize>) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.config.questions_key().hash(&mut hasher);
        self.text[range].hash(&mut hasher);
        hasher.finish()
    }
}

struct Job {
    key: u64,
    paragraph: String,
    questions: Arc<[Question]>,
}

type Judged = (u64, Result<Vec<Verdict>, JudgeError>);

/// The paragraphs waiting for judgment. The server sends the worker one job at a time, so it
/// can drop a job whose paragraph has gone, or every job after a failure they would all share.
struct Queue {
    worker: Sender<Job>,
    waiting: VecDeque<Job>,
    busy: bool,
}

struct Server {
    connection: Connection,
    encoding: Encoding,
    settings: Settings,
    documents: HashMap<Uri, Document>,
    verdicts: HashMap<u64, Vec<Verdict>>,
    /// Paragraphs that are waiting or in flight, so none is queued twice.
    pending: HashSet<u64>,
    queue: Option<Queue>,
    last_error: Option<String>,
}

/// Runs the server over `connection` until the client shuts it down. When `endpoint` is an
/// error, only the code rules run, and the server logs the error once.
pub fn run(connection: Connection, endpoint: Result<Endpoint, String>) -> Result<(), Error> {
    let (id, params) = connection.initialize_start()?;
    let params: InitializeParams = serde_json::from_value(params)?;
    let encoding = Encoding::negotiate(&params);
    connection.initialize_finish(id, serde_json::to_value(initialize_result(encoding))?)?;
    let (base, bad_options) =
        match config::from_editor(params.initialization_options.clone(), &Config::default()) {
            Ok(base) => (base, None),
            Err(error) => (Config::default(), Some(error)),
        };
    let (queue, done, disabled) = match endpoint {
        Ok(endpoint) => {
            let (worker, done) = spawn_judge(endpoint);
            (Some(Queue { worker, waiting: VecDeque::new(), busy: false }), done, None)
        }
        Err(reason) => (None, never(), Some(reason)),
    };
    let mut server = Server {
        connection,
        encoding,
        settings: Settings::new(base, workspace_roots(&params)),
        documents: HashMap::new(),
        verdicts: HashMap::new(),
        pending: HashSet::new(),
        queue,
        last_error: None,
    };
    if let Some(reason) = disabled {
        server.log(MessageType::WARNING, &format!("plainly: {reason}"));
    }
    if let Some(error) = bad_options {
        server.log_config_error(&error, "the built-in settings");
    }
    server.serve(&done)
}

/// The workspace folders, or the root URI when the client sends no folders.
fn workspace_roots(params: &InitializeParams) -> Vec<PathBuf> {
    // Clients that predate workspace folders send only `rootUri`.
    #[allow(deprecated)]
    let root = params.root_uri.as_ref();
    match &params.workspace_folders {
        Some(folders) if !folders.is_empty() => {
            folders.iter().filter_map(|folder| file_path(&folder.uri)).collect()
        }
        _ => root.and_then(file_path).into_iter().collect(),
    }
}

/// The local path of a `file:` URI.
fn file_path(uri: &Uri) -> Option<PathBuf> {
    if !uri.scheme().is_some_and(|scheme| scheme.as_str().eq_ignore_ascii_case("file")) {
        return None;
    }
    let path = uri.path().as_estr().decode().into_string().ok()?;
    Some(PathBuf::from(path.as_ref()))
}

fn initialize_result(encoding: Encoding) -> InitializeResult {
    let sync = TextDocumentSyncOptions {
        open_close: Some(true),
        change: Some(TextDocumentSyncKind::FULL),
        save: Some(TextDocumentSyncSaveOptions::Supported(true)),
        ..Default::default()
    };
    InitializeResult {
        capabilities: ServerCapabilities {
            position_encoding: Some(encoding.kind()),
            text_document_sync: Some(TextDocumentSyncCapability::Options(sync)),
            code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
            ..Default::default()
        },
        server_info: Some(ServerInfo {
            name: SOURCE.into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
    }
}

/// Starts the thread that sends paragraphs to the decisions endpoint.
fn spawn_judge(endpoint: Endpoint) -> (Sender<Job>, Receiver<Judged>) {
    let (jobs, queue) = unbounded::<Job>();
    let (finished, done) = unbounded();
    thread::spawn(move || {
        for job in queue {
            let result = endpoint.judge(&job.paragraph, &job.questions);
            if finished.send((job.key, result)).is_err() {
                break;
            }
        }
    });
    (jobs, done)
}

impl Server {
    fn serve(&mut self, done: &Receiver<Judged>) -> Result<(), Error> {
        let messages = self.connection.receiver.clone();
        loop {
            select! {
                recv(messages) -> message => {
                    let Ok(message) = message else { return Ok(()) };
                    if self.handle(message)? {
                        return Ok(());
                    }
                }
                recv(done) -> judged => {
                    let (hash, result) = judged.map_err(|_| "the judgment thread stopped")?;
                    self.record(hash, result)?;
                }
            }
        }
    }

    /// Handles one message. Returns `true` once the client has shut the server down.
    fn handle(&mut self, message: Message) -> Result<bool, Error> {
        match message {
            Message::Request(request) => {
                if self.connection.handle_shutdown(&request)? {
                    return Ok(true);
                }
                self.request(request)?;
            }
            Message::Notification(notification) => self.notification(notification)?,
            Message::Response(_) => {}
        }
        Ok(false)
    }

    fn request(&self, request: Request) -> Result<(), Error> {
        let response = if request.method == CodeActionRequest::METHOD {
            match serde_json::from_value::<CodeActionParams>(request.params) {
                Ok(params) => Response::new_ok(request.id, self.code_actions(&params)),
                Err(e) => {
                    Response::new_err(request.id, ErrorCode::InvalidParams as i32, e.to_string())
                }
            }
        } else {
            let message = format!("plainly does not handle {}", request.method);
            Response::new_err(request.id, ErrorCode::MethodNotFound as i32, message)
        };
        self.connection.sender.send(response.into())?;
        Ok(())
    }

    fn notification(&mut self, notification: Notification) -> Result<(), Error> {
        match notification.method.as_str() {
            DidOpenTextDocument::METHOD => {
                let Some(params) =
                    self.params::<lsp_types::DidOpenTextDocumentParams>(notification)
                else {
                    return Ok(());
                };
                let item = params.text_document;
                let language = Language::from_id(&item.language_id);
                let config = self.settings_for(&item.uri);
                let document = Document::new(item.text, language, item.version, config);
                self.documents.insert(item.uri.clone(), document);
                self.publish(&item.uri)?;
                self.judge(&item.uri)?;
            }
            DidChangeTextDocument::METHOD => {
                let Some(mut params) =
                    self.params::<lsp_types::DidChangeTextDocumentParams>(notification)
                else {
                    return Ok(());
                };
                let uri = params.text_document.uri;
                if let (Some(document), Some(change)) =
                    (self.documents.get_mut(&uri), params.content_changes.pop())
                {
                    document.replace(change.text, params.text_document.version);
                }
                self.publish(&uri)?;
            }
            DidSaveTextDocument::METHOD => {
                if let Some(params) =
                    self.params::<lsp_types::DidSaveTextDocumentParams>(notification)
                {
                    let uri = params.text_document.uri;
                    let config = self.settings_for(&uri);
                    if let Some(document) = self.documents.get_mut(&uri) {
                        document.configure(config);
                    }
                    self.prune();
                    self.publish(&uri)?;
                    self.judge(&uri)?;
                }
            }
            DidCloseTextDocument::METHOD => {
                if let Some(params) =
                    self.params::<lsp_types::DidCloseTextDocumentParams>(notification)
                {
                    self.documents.remove(&params.text_document.uri);
                    self.prune();
                    self.publish(&params.text_document.uri)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Reads a notification's params, or logs why it cannot and returns `None`.
    fn params<T: DeserializeOwned>(&self, notification: Notification) -> Option<T> {
        serde_json::from_value(notification.params)
            .inspect_err(|e| {
                let message = format!("plainly: cannot read {} params: {e}", notification.method);
                self.log(MessageType::ERROR, &message);
            })
            .ok()
    }

    /// The settings for the document at `uri`. A broken settings file is logged the first time
    /// plainly reads it.
    fn settings_for(&mut self, uri: &Uri) -> Arc<Config> {
        let (config, error) = self.settings.for_document(file_path(uri).as_deref());
        if let Some(error) = error {
            self.log_config_error(&error, "the settings without this file");
        }
        config
    }

    fn log_config_error(&self, error: &config::ConfigError, fallback: &str) {
        self.log(MessageType::ERROR, &format!("plainly: {error}. Using {fallback}."));
    }

    /// Queues every paragraph of a document that has no verdict yet.
    fn judge(&mut self, uri: &Uri) -> Result<(), Error> {
        let (Some(queue), Some(document)) = (&mut self.queue, self.documents.get(uri)) else {
            return Ok(());
        };
        let questions = document.config.questions();
        if questions.is_empty() {
            return Ok(());
        }
        let prose = text::prose(&document.text, document.language);
        for block in prose.blocks {
            if text::words(&prose.masked, block.clone()).len() < document.config.min_words {
                continue;
            }
            let key = document.key(block.clone());
            if !self.verdicts.contains_key(&key) && self.pending.insert(key) {
                let paragraph = document.text[block].to_string();
                queue.waiting.push_back(Job { key, paragraph, questions: Arc::clone(questions) });
            }
        }
        self.dispatch()
    }

    /// Sends the worker the next waiting paragraph that an open document still holds, unless a
    /// request is already in flight.
    fn dispatch(&mut self) -> Result<(), Error> {
        let Some(queue) = &mut self.queue else {
            return Ok(());
        };
        if queue.busy {
            return Ok(());
        }
        while let Some(job) = queue.waiting.pop_front() {
            if self.documents.values().any(|d| d.paragraphs.contains(&job.key)) {
                queue.worker.send(job)?;
                queue.busy = true;
                break;
            }
            self.pending.remove(&job.key);
        }
        Ok(())
    }

    /// Forgets the verdicts for paragraphs that no open document holds.
    fn prune(&mut self) {
        let held: HashSet<u64> =
            self.documents.values().flat_map(|d| d.paragraphs.iter().copied()).collect();
        self.verdicts.retain(|hash, _| held.contains(hash));
    }

    fn record(&mut self, hash: u64, result: Result<Vec<Verdict>, JudgeError>) -> Result<(), Error> {
        self.pending.remove(&hash);
        if let Some(queue) = &mut self.queue {
            queue.busy = false;
            // The next request would fail the same way, so the rest wait for the next save.
            if result.as_ref().is_err_and(JudgeError::fails_every_request) {
                for job in queue.waiting.drain(..) {
                    self.pending.remove(&job.key);
                }
            }
        }
        match result {
            Ok(verdicts) => {
                self.last_error = None;
                self.verdicts.insert(hash, verdicts);
                let uris: Vec<Uri> = self.documents.keys().cloned().collect();
                for uri in &uris {
                    self.publish(uri)?;
                }
            }
            // One bad key fails every paragraph, so each distinct error is logged once in a row.
            Err(error) => {
                let message = error.to_string();
                if self.last_error.as_ref() != Some(&message) {
                    self.log(MessageType::ERROR, &format!("plainly: {message}"));
                    self.last_error = Some(message);
                }
            }
        }
        self.dispatch()
    }

    fn publish(&self, uri: &Uri) -> Result<(), Error> {
        let document = self.documents.get(uri);
        let params = PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: document.map_or_else(Vec::new, |d| self.diagnostics(d)),
            version: document.map(|d| d.version),
        };
        let notification = Notification::new(PublishDiagnostics::METHOD.into(), params);
        self.connection.sender.send(notification.into())?;
        Ok(())
    }

    fn diagnostics(&self, document: &Document) -> Vec<Diagnostic> {
        let prose = text::prose(&document.text, document.language);
        let index = LineIndex::new(&document.text, self.encoding);
        let mut diagnostics: Vec<Diagnostic> =
            rules::check(&document.text, &prose, &document.config)
                .into_iter()
                .map(|f| diagnostic(index.range(f.range), f.severity, f.rule, f.message))
                .collect();
        for block in &prose.blocks {
            let Some(verdicts) = self.verdicts.get(&document.key(block.clone())) else {
                continue;
            };
            for verdict in verdicts {
                if let Some(severity) = document.config.severity(verdict.probability) {
                    let percent = (verdict.probability * 100.0).round();
                    let message = format!("{} ({percent}% likely)", verdict.message);
                    diagnostics.push(diagnostic(
                        index.range(block.clone()),
                        severity,
                        &verdict.rule,
                        message,
                    ));
                }
            }
        }
        diagnostics
    }

    /// Offers the fix of every code finding whose range overlaps the requested range. The
    /// findings are computed again from the current text, so a client need not send back
    /// diagnostic data.
    fn code_actions(&self, params: &CodeActionParams) -> Vec<CodeActionOrCommand> {
        let uri = &params.text_document.uri;
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let index = LineIndex::new(&document.text, self.encoding);
        let prose = text::prose(&document.text, document.language);
        rules::check(&document.text, &prose, &document.config)
            .into_iter()
            .filter(|finding| overlaps(index.range(finding.range.clone()), params.range))
            .filter_map(|finding| {
                let fix = finding.fix?;
                let preferred = fix.preferred;
                let edit = TextEdit::new(index.range(fix.range), fix.text);
                let found = diagnostic(
                    index.range(finding.range),
                    finding.severity,
                    finding.rule,
                    finding.message,
                );
                Some(CodeActionOrCommand::CodeAction(CodeAction {
                    title: fix.title,
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![found]),
                    edit: Some(WorkspaceEdit {
                        changes: Some(HashMap::from([(uri.clone(), vec![edit])])),
                        ..Default::default()
                    }),
                    is_preferred: Some(preferred),
                    ..Default::default()
                }))
            })
            .collect()
    }

    fn log(&self, typ: MessageType, message: &str) {
        let params = LogMessageParams { typ, message: message.into() };
        // A closed channel means the client has gone, and the receive loop ends on its next turn.
        let _ = self
            .connection
            .sender
            .send(Notification::new(LogMessage::METHOD.into(), params).into());
    }
}

fn diagnostic(
    range: lsp_types::Range,
    severity: DiagnosticSeverity,
    rule: &str,
    message: String,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(severity),
        code: Some(NumberOrString::String(rule.into())),
        source: Some(SOURCE.into()),
        message,
        ..Default::default()
    }
}

fn overlaps(a: lsp_types::Range, b: lsp_types::Range) -> bool {
    let key = |p: Position| (p.line, p.character);
    key(a.start) <= key(b.end) && key(b.start) <= key(a.end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{Key, builtin_questions};
    use crate::testing::{
        STUB_MODEL, answering, answering_for, refusing, serve, serve_once, stub_client,
    };
    use lsp_types::{
        ClientCapabilities, DidOpenTextDocumentParams, GeneralClientCapabilities,
        PositionEncodingKind, TextDocumentIdentifier, TextDocumentItem, WorkspaceFolder,
    };
    use serde_json::{Value, json};
    use std::path::Path;
    use std::time::Duration;

    const OFF: &str = "judgment rules are off for this test";

    struct Client {
        connection: Connection,
        server: thread::JoinHandle<Result<(), Error>>,
        next_id: i32,
    }

    impl Client {
        fn start(endpoint: Result<Endpoint, String>) -> Self {
            Self::start_with(endpoint, InitializeParams::default())
        }

        /// Starts a server and initializes it with `params`, which may set initialization
        /// options and workspace roots.
        fn start_with(endpoint: Result<Endpoint, String>, params: InitializeParams) -> Self {
            let (server, connection) = Connection::memory();
            let server = thread::spawn(move || run(server, endpoint));
            let mut client = Self { connection, server, next_id: 0 };
            let capabilities = ClientCapabilities {
                general: Some(GeneralClientCapabilities {
                    position_encodings: Some(vec![PositionEncodingKind::UTF8]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let params = InitializeParams { capabilities, ..params };
            let result = client.request("initialize", params);
            assert_eq!(result["capabilities"]["positionEncoding"], "utf-8");
            client.notify("initialized", json!({}));
            client
        }

        fn request(&mut self, method: &str, params: impl serde::Serialize) -> Value {
            self.next_id += 1;
            let request = Request::new(self.next_id.into(), method.into(), params);
            self.connection.sender.send(request.into()).unwrap();
            loop {
                if let Message::Response(response) = self.receive() {
                    return response.response_result.unwrap();
                }
            }
        }

        fn notify(&self, method: &str, params: impl serde::Serialize) {
            let notification = Notification::new(method.into(), params);
            self.connection.sender.send(notification.into()).unwrap();
        }

        fn receive(&self) -> Message {
            self.connection
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("a message from the server")
        }

        /// The next notification with `method`, skipping others.
        fn next(&self, method: &str) -> Value {
            loop {
                if let Message::Notification(n) = self.receive()
                    && n.method == method
                {
                    return n.params;
                }
            }
        }

        fn open(&self, text: &str) {
            self.open_at(&"file:///draft.md".parse().unwrap(), text);
        }

        fn open_at(&self, uri: &Uri, text: &str) {
            let item = TextDocumentItem::new(uri.clone(), "markdown".into(), 1, text.into());
            self.notify(
                DidOpenTextDocument::METHOD,
                DidOpenTextDocumentParams { text_document: item },
            );
        }

        fn stop(mut self) {
            self.request("shutdown", ());
            self.notify("exit", ());
            self.server.join().unwrap().unwrap();
        }
    }

    fn codes(published: &Value) -> Vec<String> {
        let diagnostics = published["diagnostics"].as_array().unwrap();
        diagnostics.iter().map(|d| d["code"].as_str().unwrap().to_string()).collect()
    }

    /// An empty directory for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("plainly-server-{name}-{}", std::process::id()));
        // A directory left by an earlier, failed run may or may not exist.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn uri_of(path: &Path) -> Uri {
        format!("file://{}", path.display()).parse().unwrap()
    }

    fn with_options(options: Value) -> InitializeParams {
        InitializeParams { initialization_options: Some(options), ..Default::default() }
    }

    fn save(client: &Client, uri: &Uri) {
        let saved = json!({ "textDocument": { "uri": uri } });
        client.notify(DidSaveTextDocument::METHOD, saved);
    }

    const DATE_AND_FILLER: &str = "Ship on 10-09. It is really fast today.";

    #[test]
    fn test_editor_settings_disable_a_rule() {
        let options = with_options(json!({ "disable": ["filler-word"] }));
        let client = Client::start_with(Err(OFF.into()), options);
        client.open(DATE_AND_FILLER);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["numeric-date"]);
        client.stop();
    }

    #[test]
    fn test_bad_editor_settings_are_logged_and_the_defaults_apply() {
        let options = with_options(json!({ "hint_at": 2 }));
        let client = Client::start_with(Err(OFF.into()), options);
        client.next(LogMessage::METHOD);
        let log = client.next(LogMessage::METHOD);
        let message = log["message"].as_str().unwrap();
        assert!(message.starts_with("plainly: initializationOptions: `hint_at`: "), "{message}");
        assert!(message.ends_with("Using the built-in settings."), "{message}");
        client.open(DATE_AND_FILLER);
        let published = client.next(PublishDiagnostics::METHOD);
        assert_eq!(codes(&published), ["numeric-date", "filler-word"]);
        client.stop();
    }

    #[test]
    fn test_a_project_file_overrides_the_editor_field_by_field() {
        let dir = temp_dir("precedence");
        let settings = "max_sentence_words = 3\ndisable = [\"numeric-date\"]\n";
        std::fs::write(dir.join(config::FILE_NAME), settings).unwrap();
        let options = json!({ "max_sentence_words": 100, "disable": ["filler-word"] });
        let client = Client::start_with(Err(OFF.into()), with_options(options));
        client.open_at(&uri_of(&dir.join("notes.md")), DATE_AND_FILLER);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["long-sentence"]);
        client.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_broken_project_file_is_logged_once_and_the_editor_settings_still_apply() {
        let dir = temp_dir("broken");
        let file = dir.join(config::FILE_NAME);
        std::fs::write(&file, "min_words = 3\nmax_words = 1\n").unwrap();
        let options = with_options(json!({ "disable": ["filler-word"] }));
        let client = Client::start_with(Err(OFF.into()), options);
        client.next(LogMessage::METHOD);
        let uri = uri_of(&dir.join("notes.md"));
        client.open_at(&uri, DATE_AND_FILLER);
        let log = client.next(LogMessage::METHOD);
        let expected = format!("plainly: {}:2: `max_words`: unknown field", file.display());
        assert!(log["message"].as_str().unwrap().starts_with(&expected), "{log}");
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["numeric-date"]);
        save(&client, &uri);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["numeric-date"]);
        assert!(client.connection.receiver.recv_timeout(Duration::from_millis(300)).is_err());
        client.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_save_reads_a_changed_project_file() {
        let dir = temp_dir("reload");
        let file = dir.join(config::FILE_NAME);
        std::fs::write(&file, "disable = [\"filler-word\"]\n").unwrap();
        let client = Client::start(Err(OFF.into()));
        let uri = uri_of(&dir.join("notes.md"));
        client.open_at(&uri, DATE_AND_FILLER);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["numeric-date"]);
        std::fs::write(&file, "").unwrap();
        save(&client, &uri);
        let published = client.next(PublishDiagnostics::METHOD);
        assert_eq!(codes(&published), ["numeric-date", "filler-word"]);
        client.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_without_a_file_near_the_document_the_workspace_file_applies() {
        let workspace = temp_dir("workspace");
        std::fs::write(workspace.join(config::FILE_NAME), "disable = [\"filler-word\"]\n").unwrap();
        let elsewhere = temp_dir("elsewhere");
        let folders = vec![WorkspaceFolder { uri: uri_of(&workspace), name: "w".into() }];
        #[allow(deprecated)]
        let by_root_uri =
            InitializeParams { root_uri: Some(uri_of(&workspace)), ..Default::default() };
        let by_folders =
            InitializeParams { workspace_folders: Some(folders), ..Default::default() };
        for params in [by_folders, by_root_uri] {
            let client = Client::start_with(Err(OFF.into()), params);
            client.open_at(&uri_of(&elsewhere.join("COMMIT_EDITMSG")), DATE_AND_FILLER);
            assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["numeric-date"]);
            client.stop();
        }
        std::fs::remove_dir_all(workspace).unwrap();
        std::fs::remove_dir_all(elsewhere).unwrap();
    }

    const JARGON: &str = "[[question]]\nrule = \"jargon\"\nmessage = \"Define it.\"\n\
                          instructions = \"Any jargon?\"\nclear = \"No.\"\nviolation = \"Yes.\"\n";

    #[test]
    fn test_a_request_asks_only_the_enabled_questions() {
        let dir = temp_dir("questions");
        let settings = format!("disable = [\"hedging\"]\n{JARGON}");
        std::fs::write(dir.join(config::FILE_NAME), settings).unwrap();
        let asked: Vec<String> =
            ["passive-voice", "one-idea", "mechanism-first", "jargon"].map(String::from).into();
        let (base, stub) = serve_once(200, answering_for(0.9, &asked));
        let client = Client::start(Ok(stub_client(&base, "key")));
        client.open_at(&uri_of(&dir.join("notes.md")), "The release was delayed by the team.");
        client.next(PublishDiagnostics::METHOD);
        let published = client.next(PublishDiagnostics::METHOD);
        let (_, sent) = stub.join().unwrap();
        let mut sent_rules: Vec<&String> = sent["questions"].as_object().unwrap().keys().collect();
        sent_rules.sort();
        let mut expected: Vec<&String> = asked.iter().collect();
        expected.sort();
        assert_eq!(sent_rules, expected);
        assert_eq!(codes(&published), asked);
        client.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_the_same_paragraph_under_other_questions_is_judged_again() {
        let narrow = temp_dir("narrow");
        std::fs::write(narrow.join(config::FILE_NAME), "disable = [\"hedging\"]\n").unwrap();
        let wide = temp_dir("wide");
        let fewer: Vec<String> =
            ["passive-voice", "one-idea", "mechanism-first"].map(String::from).into();
        let (base, stub) = serve(vec![(200, answering_for(0.9, &fewer)), (200, answering(0.9))]);
        let client = Client::start(Ok(stub_client(&base, "key")));
        let text = "The release was delayed by the team.";
        client.open_at(&uri_of(&narrow.join("a.md")), text);
        client.next(PublishDiagnostics::METHOD);
        client.next(PublishDiagnostics::METHOD);
        let wide_uri = uri_of(&wide.join("b.md"));
        client.open_at(&wide_uri, text);
        loop {
            let published = client.next(PublishDiagnostics::METHOD);
            if published["uri"] == json!(wide_uri) && codes(&published).contains(&"hedging".into())
            {
                break;
            }
        }
        assert_eq!(stub.join().unwrap().len(), 2);
        client.stop();
        std::fs::remove_dir_all(narrow).unwrap();
        std::fs::remove_dir_all(wide).unwrap();
    }

    #[test]
    fn test_without_an_endpoint_the_server_logs_why_and_publishes_code_findings() {
        let client = Client::start(Err(OFF.into()));
        let log = client.next(LogMessage::METHOD);
        assert_eq!(log["message"], format!("plainly: {OFF}"));
        client.open("Ship on 10-09. It is really fast.");
        let published = client.next(PublishDiagnostics::METHOD);
        assert_eq!(codes(&published), ["numeric-date", "filler-word"]);
        assert_eq!(
            published["diagnostics"][0]["range"]["start"],
            json!({ "line": 0, "character": 8 })
        );
        client.stop();
    }

    #[test]
    fn test_a_change_republishes_and_a_close_clears() {
        let client = Client::start(Err(OFF.into()));
        client.open("It is really fast.");
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), ["filler-word"]);
        let changed = json!({
            "textDocument": { "uri": "file:///draft.md", "version": 2 },
            "contentChanges": [{ "text": "It is fast." }],
        });
        client.notify(DidChangeTextDocument::METHOD, changed);
        let published = client.next(PublishDiagnostics::METHOD);
        assert_eq!(codes(&published), Vec::<String>::new());
        assert_eq!(published["version"], 2);
        let closed = json!({ "textDocument": { "uri": "file:///draft.md" } });
        client.notify(DidCloseTextDocument::METHOD, closed);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), Vec::<String>::new());
        client.stop();
    }

    #[test]
    fn test_a_code_action_applies_the_fix_for_the_finding_under_the_cursor() {
        let mut client = Client::start(Err(OFF.into()));
        client.open("Ship on 10-09.");
        client.next(PublishDiagnostics::METHOD);
        let params = json!({
            "textDocument": TextDocumentIdentifier::new("file:///draft.md".parse().unwrap()),
            "range": { "start": { "line": 0, "character": 10 }, "end": { "line": 0, "character": 10 } },
            "context": { "diagnostics": [] },
        });
        let actions = client.request(CodeActionRequest::METHOD, params);
        assert_eq!(actions[0]["title"], "Write \"Oct 9\"");
        let edit = &actions[0]["edit"]["changes"]["file:///draft.md"][0];
        assert_eq!(edit["newText"], "Oct 9");
        assert_eq!(edit["range"]["start"]["character"], 8);
        assert_eq!(edit["range"]["end"]["character"], 13);
        assert_eq!(actions[0]["isPreferred"], false);
        client.stop();
    }

    #[test]
    fn test_only_a_certain_fix_is_preferred() {
        let mut client = Client::start(Err(OFF.into()));
        client.open("Ship on 2026-10-09.");
        client.next(PublishDiagnostics::METHOD);
        let params = json!({
            "textDocument": TextDocumentIdentifier::new("file:///draft.md".parse().unwrap()),
            "range": { "start": { "line": 0, "character": 10 }, "end": { "line": 0, "character": 10 } },
            "context": { "diagnostics": [] },
        });
        let actions = client.request(CodeActionRequest::METHOD, params);
        assert_eq!(actions[0]["edit"]["changes"]["file:///draft.md"][0]["newText"], "Oct 9, 2026");
        assert_eq!(actions[0]["isPreferred"], true);
        client.stop();
    }

    #[test]
    fn test_verdicts_arrive_as_paragraph_diagnostics_after_the_code_findings() {
        let (base, stub) = serve_once(200, answering(0.9));
        let client = Client::start(Ok(stub_client(&base, "key")));
        let text = "The release was delayed by the team.";
        client.open(text);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), Vec::<String>::new());
        let published = client.next(PublishDiagnostics::METHOD);
        let (_, sent) = stub.join().unwrap();
        assert_eq!(sent["state"], text);
        let rules: Vec<String> = builtin_questions().into_iter().map(|q| q.rule).collect();
        assert_eq!(codes(&published), rules);
        let end = LineIndex::new(text, Encoding::Utf8).position(text.len());
        assert_eq!(published["diagnostics"][0]["range"]["end"], serde_json::to_value(end).unwrap());
        assert!(published["diagnostics"][0]["message"].as_str().unwrap().ends_with("(90% likely)"));
        client.stop();
    }

    #[test]
    fn test_a_short_paragraph_is_not_sent_for_judgment() {
        let (base, _stub) = serve_once(200, answering(0.9));
        let client = Client::start(Ok(stub_client(&base, "key")));
        client.open("Too short.");
        client.next(PublishDiagnostics::METHOD);
        assert!(client.connection.receiver.recv_timeout(Duration::from_millis(300)).is_err());
        client.stop();
    }

    #[test]
    fn test_a_saved_paragraph_that_has_a_verdict_is_not_judged_again() {
        let (base, stub) = serve_once(200, answering(0.9));
        let client = Client::start(Ok(stub_client(&base, "key")));
        client.open("The release was delayed by the team.");
        client.next(PublishDiagnostics::METHOD);
        client.next(PublishDiagnostics::METHOD);
        stub.join().unwrap();
        // The stub no longer listens, so a second request would fail and log an error.
        save(&client, &"file:///draft.md".parse().unwrap());
        let published = client.next(PublishDiagnostics::METHOD);
        assert_eq!(codes(&published).len(), builtin_questions().len());
        assert!(client.connection.receiver.recv_timeout(Duration::from_millis(300)).is_err());
        client.stop();
    }

    #[test]
    fn test_the_same_failure_for_many_paragraphs_is_logged_once() {
        let client = Client::start(Ok(stub_client(&refusing(), "key")));
        client.open("The first paragraph was written badly.\n\nThe second one was written badly.");
        client.next(PublishDiagnostics::METHOD);
        client.next(LogMessage::METHOD);
        assert!(client.connection.receiver.recv_timeout(Duration::from_millis(300)).is_err());
        client.stop();
    }

    #[test]
    fn test_a_failure_that_returns_after_a_success_is_logged_again() {
        let replies = vec![(500, "{}".into()), (200, answering(0.1)), (500, "{}".into())];
        let (base, stub) = serve(replies);
        let client = Client::start(Ok(stub_client(&base, "key")));
        client.open(THREE_PARAGRAPHS);
        let first = client.next(LogMessage::METHOD);
        let second = client.next(LogMessage::METHOD);
        stub.join().unwrap();
        assert_eq!(first["message"], second["message"]);
        client.stop();
    }

    fn change(client: &Client, version: i32, text: &str) {
        let changed = json!({
            "textDocument": { "uri": "file:///draft.md", "version": version },
            "contentChanges": [{ "text": text }],
        });
        client.notify(DidChangeTextDocument::METHOD, changed);
    }

    #[test]
    fn test_a_close_forgets_the_verdicts_of_its_paragraphs() {
        let (base, stub) = serve_once(200, answering(0.9));
        let client = Client::start(Ok(stub_client(&base, "key")));
        let text = "The release was delayed by the team.";
        client.open(text);
        client.next(PublishDiagnostics::METHOD);
        assert_eq!(
            codes(&client.next(PublishDiagnostics::METHOD)).len(),
            builtin_questions().len()
        );
        stub.join().unwrap();
        let closed = json!({ "textDocument": { "uri": "file:///draft.md" } });
        client.notify(DidCloseTextDocument::METHOD, closed);
        client.next(PublishDiagnostics::METHOD);
        client.open(text);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), Vec::<String>::new());
        client.stop();
    }

    #[test]
    fn test_a_save_forgets_the_verdicts_of_paragraphs_that_are_gone() {
        let (base, stub) = serve_once(200, answering(0.9));
        let client = Client::start(Ok(stub_client(&base, "key")));
        let text = "The release was delayed by the team.";
        client.open(text);
        client.next(PublishDiagnostics::METHOD);
        client.next(PublishDiagnostics::METHOD);
        stub.join().unwrap();
        change(&client, 2, "Something else was written here today.");
        client.next(PublishDiagnostics::METHOD);
        let saved = json!({ "textDocument": { "uri": "file:///draft.md" } });
        client.notify(DidSaveTextDocument::METHOD, saved);
        change(&client, 3, text);
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)), Vec::<String>::new());
        client.stop();
    }

    const THREE_PARAGRAPHS: &str = "The first paragraph was written.\n\n\
                                    The second paragraph was written.\n\n\
                                    The third paragraph was written.";

    #[test]
    fn test_a_failure_that_every_request_would_share_drops_the_waiting_paragraphs() {
        let (base, stub) = serve(vec![(401, "{}".into())]);
        let client = Client::start(Ok(stub_client(&base, "bad")));
        client.open(THREE_PARAGRAPHS);
        client.next(PublishDiagnostics::METHOD);
        client.next(LogMessage::METHOD);
        stub.join().unwrap();
        // The stub no longer listens, so a second request would fail and log a new error.
        assert!(client.connection.receiver.recv_timeout(Duration::from_millis(300)).is_err());
        client.stop();
    }

    #[test]
    fn test_a_waiting_paragraph_whose_document_closed_is_not_sent() {
        let (base, stub) = serve(vec![(200, answering(0.1))]);
        let slow_key = Key::Command("sleep 0.5; echo key".into());
        let client =
            Client::start(Ok(Endpoint::new(format!("{base}/d"), STUB_MODEL.into(), slow_key)));
        client.open(THREE_PARAGRAPHS);
        client.next(PublishDiagnostics::METHOD);
        let closed = json!({ "textDocument": { "uri": "file:///draft.md" } });
        client.notify(DidCloseTextDocument::METHOD, closed);
        client.next(PublishDiagnostics::METHOD);
        stub.join().unwrap();
        assert!(client.connection.receiver.recv_timeout(Duration::from_secs(1)).is_err());
        client.stop();
    }

    #[test]
    fn test_a_failed_judgment_is_logged_once_and_names_the_fix() {
        let (base, stub) = serve_once(401, "{}".into());
        let client = Client::start(Ok(stub_client(&base, "bad")));
        client.open("The release was delayed by the team.");
        let log = client.next(LogMessage::METHOD);
        stub.join().unwrap();
        assert_eq!(log["type"], 1);
        assert!(log["message"].as_str().unwrap().contains("check PLAINLY_API_KEY"));
        client.stop();
    }

    #[test]
    fn test_an_unknown_request_gets_method_not_found() {
        let mut client = Client::start(Err(OFF.into()));
        client.next_id += 1;
        let request = Request::new(client.next_id.into(), "textDocument/hover".into(), json!({}));
        client.connection.sender.send(request.into()).unwrap();
        let error = loop {
            if let Message::Response(response) = client.receive() {
                break response.response_result.unwrap_err();
            }
        };
        assert_eq!(error.code, ErrorCode::MethodNotFound as i32);
        client.stop();
    }
}
