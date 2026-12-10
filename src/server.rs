//! The language server: tracks open documents and publishes findings and verdicts as
//! diagnostics.
//!
//! Code rules run on every change. Judgment rules run on open and on save, one paragraph per
//! request, on a worker thread. Verdicts are cached by the paragraph's text, so a paragraph is
//! judged again only after it changes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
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

use crate::judge::{self, Endpoint, JudgeError, Verdict};
use crate::position::{Encoding, LineIndex};
use crate::rules;
use crate::text::{self, Language};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const SOURCE: &str = "plainly";

struct Document {
    text: String,
    language: Language,
    version: i32,
    /// The fingerprint of every prose block in `text`.
    paragraphs: HashSet<u64>,
}

impl Document {
    fn new(text: String, language: Language, version: i32) -> Self {
        let paragraphs = fingerprints(&text, language);
        Self { text, language, version, paragraphs }
    }

    fn replace(&mut self, text: String, version: i32) {
        self.paragraphs = fingerprints(&text, self.language);
        self.text = text;
        self.version = version;
    }
}

fn fingerprints(text: &str, language: Language) -> HashSet<u64> {
    let prose = text::prose(text, language);
    prose.blocks.into_iter().map(|block| fingerprint(&text[block])).collect()
}

type Job = (u64, String);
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
        documents: HashMap::new(),
        verdicts: HashMap::new(),
        pending: HashSet::new(),
        queue,
        last_error: None,
    };
    if let Some(reason) = disabled {
        server.log(MessageType::WARNING, &format!("plainly: {reason}"));
    }
    server.serve(&done)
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
        for (hash, paragraph) in queue {
            if finished.send((hash, endpoint.judge(&paragraph))).is_err() {
                break;
            }
        }
    });
    (jobs, done)
}

fn fingerprint(paragraph: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    paragraph.hash(&mut hasher);
    hasher.finish()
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
                let document = Document::new(item.text, language, item.version);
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
                    self.prune();
                    self.judge(&params.text_document.uri)?;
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

    /// Queues every paragraph of a document that has no verdict yet.
    fn judge(&mut self, uri: &Uri) -> Result<(), Error> {
        let (Some(queue), Some(document)) = (&mut self.queue, self.documents.get(uri)) else {
            return Ok(());
        };
        let prose = text::prose(&document.text, document.language);
        for block in prose.blocks {
            if text::words(&prose.masked, block.clone()).len() < judge::MIN_WORDS {
                continue;
            }
            let paragraph = &document.text[block];
            let hash = fingerprint(paragraph);
            if !self.verdicts.contains_key(&hash) && self.pending.insert(hash) {
                queue.waiting.push_back((hash, paragraph.to_string()));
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
        while let Some((hash, paragraph)) = queue.waiting.pop_front() {
            if self.documents.values().any(|d| d.paragraphs.contains(&hash)) {
                queue.worker.send((hash, paragraph))?;
                queue.busy = true;
                break;
            }
            self.pending.remove(&hash);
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
                for (hash, _) in queue.waiting.drain(..) {
                    self.pending.remove(&hash);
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
        let mut diagnostics: Vec<Diagnostic> = rules::check(&document.text, &prose)
            .into_iter()
            .map(|f| diagnostic(index.range(f.range), f.severity, f.rule, f.message))
            .collect();
        for block in &prose.blocks {
            let Some(verdicts) = self.verdicts.get(&fingerprint(&document.text[block.clone()]))
            else {
                continue;
            };
            for verdict in verdicts {
                if let Some(severity) = judge::severity(verdict.probability) {
                    let percent = (verdict.probability * 100.0).round();
                    let message = format!("{} ({percent}% likely)", verdict.message);
                    diagnostics.push(diagnostic(
                        index.range(block.clone()),
                        severity,
                        verdict.rule,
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
        rules::check(&document.text, &prose)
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
    use crate::judge::Key;
    use crate::testing::{STUB_MODEL, answering, refusing, serve, serve_once, stub_client};
    use lsp_types::{
        ClientCapabilities, DidOpenTextDocumentParams, GeneralClientCapabilities,
        PositionEncodingKind, TextDocumentIdentifier, TextDocumentItem,
    };
    use serde_json::{Value, json};
    use std::time::Duration;

    const OFF: &str = "judgment rules are off for this test";

    struct Client {
        connection: Connection,
        server: thread::JoinHandle<Result<(), Error>>,
        next_id: i32,
    }

    impl Client {
        fn start(endpoint: Result<Endpoint, String>) -> Self {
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
            let params = InitializeParams { capabilities, ..Default::default() };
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
            let uri: Uri = "file:///draft.md".parse().unwrap();
            let item = TextDocumentItem::new(uri, "markdown".into(), 1, text.into());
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
        let rules: Vec<&str> = judge::QUESTIONS.iter().map(|q| q.rule).collect();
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
        let saved = json!({ "textDocument": { "uri": "file:///draft.md" } });
        client.notify(DidSaveTextDocument::METHOD, saved);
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
        assert_eq!(codes(&client.next(PublishDiagnostics::METHOD)).len(), judge::QUESTIONS.len());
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
