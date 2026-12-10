//! Rules that need judgment, answered by Liquid's decision model.
//!
//! One request carries one paragraph as the state and asks every question about it. Each
//! answer is a choice between `clear` and `violation`, with a probability for each.

use std::collections::HashMap;
use std::fmt;
use std::process::{Command, Stdio};
use std::time::Duration;

use lsp_types::DiagnosticSeverity;
use serde::Deserialize;
use serde_json::{Value, json};

const MODEL: &str = "d1-ultra";
const DEFAULT_URL: &str = "https://api.liquid.ai/decisions/v1/systemone";
const TIMEOUT: Duration = Duration::from_secs(30);
const CLEAR: &str = "clear";
const VIOLATION: &str = "violation";
/// Enough of a failed key command's stderr to name the problem, and no more.
const REASON_CHARS: usize = 200;

/// A paragraph needs this many words before it is worth a request.
pub const MIN_WORDS: usize = 4;
const WARNING_AT: f64 = 0.8;
const HINT_AT: f64 = 0.5;

/// One judgment rule, asked as a choice between `clear` and `violation`.
pub struct Question {
    pub rule: &'static str,
    pub message: &'static str,
    instructions: &'static str,
    clear: &'static str,
    violation: &'static str,
}

pub const QUESTIONS: [Question; 4] = [
    Question {
        rule: "passive-voice",
        message: "Passive voice hides who acts. Name the actor.",
        instructions: "Does this paragraph use passive voice where active voice would name who acts?",
        clear: "Every clause names its actor in active voice, or passive is the only natural phrasing.",
        violation: "At least one clause uses passive voice and hides or delays who acts.",
    },
    Question {
        rule: "one-idea",
        message: "A sentence carries more than one idea. Split it.",
        instructions: "Does each sentence in this paragraph carry exactly one idea?",
        clear: "Each sentence makes one point.",
        violation: "At least one sentence joins two or more separate points.",
    },
    Question {
        rule: "mechanism-first",
        message: "A consequence comes before its mechanism. State the cause first.",
        instructions: "Does each sentence state the mechanism before the consequence it causes?",
        clear: "Causes come before effects, or the paragraph states no cause and effect.",
        violation: "A sentence states an effect first and explains its cause after.",
    },
    Question {
        rule: "hedging",
        message: "Hedging adds words but no information. Cut it.",
        instructions: "Does this paragraph hedge with qualifiers that change nothing for the reader?",
        clear: "Every qualifier changes what the reader should believe or do.",
        violation: "The paragraph has hedges or boilerplate caveats that the reader can ignore.",
    },
];

/// How likely one paragraph breaks one rule.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub rule: &'static str,
    pub message: &'static str,
    pub probability: f64,
}

/// The diagnostic severity for a violation probability, or `None` below the hint threshold.
pub fn severity(probability: f64) -> Option<DiagnosticSeverity> {
    if probability >= WARNING_AT {
        Some(DiagnosticSeverity::WARNING)
    } else if probability >= HINT_AT {
        Some(DiagnosticSeverity::HINT)
    } else {
        None
    }
}

/// Why a request to Liquid failed. No variant holds request or response text, because both
/// can echo the paragraph.
#[derive(Debug, PartialEq)]
pub enum JudgeError {
    KeyCommand(String),
    Transport(String),
    Status(u16),
    Unreadable,
    Undecided(&'static str),
}

impl JudgeError {
    /// Whether every other request would fail the same way: the key, the network or the rate
    /// limit is at fault, not this paragraph.
    pub fn fails_every_request(&self) -> bool {
        matches!(self, Self::KeyCommand(_) | Self::Transport(_) | Self::Status(401 | 403 | 429))
    }
}

impl fmt::Display for JudgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyCommand(detail) => {
                write!(f, "LIQUID_API_KEY_COMMAND failed ({detail}); run it in a shell to fix it")
            }
            Self::Transport(kind) => {
                write!(f, "Liquid request failed ({kind}); check LIQUID_DECISIONS_URL")
            }
            Self::Status(401 | 403) => f.write_str(
                "Liquid refused the key; check LIQUID_API_KEY or LIQUID_API_KEY_COMMAND",
            ),
            Self::Status(429) => f.write_str("Liquid rate-limited the request; save again later"),
            Self::Status(status) => write!(f, "Liquid answered HTTP {status}"),
            Self::Unreadable => f.write_str("Liquid sent a reply plainly cannot read"),
            Self::Undecided(rule) => write!(f, "Liquid gave no valid choice for {rule}"),
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    answers: HashMap<String, Answer>,
}

#[derive(Deserialize)]
struct Answer {
    choice: String,
    #[serde(default)]
    probabilities: HashMap<String, f64>,
}

/// Where the bearer token for each request comes from.
pub(crate) enum Key {
    Fixed(String),
    /// A shell command that prints the token. It runs before every request, so a short-lived
    /// token never goes stale.
    Command(String),
}

impl Key {
    fn token(&self) -> Result<String, JudgeError> {
        match self {
            Self::Fixed(key) => Ok(key.clone()),
            Self::Command(command) => run_key_command(command),
        }
    }
}

fn run_key_command(command: &str) -> Result<String, JudgeError> {
    let output = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| JudgeError::KeyCommand(format!("cannot start sh: {e}")))?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !token.is_empty() {
        return Ok(token);
    }
    let reason: String = String::from_utf8_lossy(&output.stderr)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("no message")
        .chars()
        .take(REASON_CHARS)
        .collect();
    let outcome = match output.status.code() {
        Some(0) => "printed no token".to_string(),
        Some(code) => format!("exited with status {code}"),
        None => "stopped by a signal".to_string(),
    };
    Err(JudgeError::KeyCommand(format!("{outcome}: {reason}")))
}

/// A client for Liquid's System One decision endpoint.
pub struct Liquid {
    agent: ureq::Agent,
    url: String,
    key: Key,
}

impl Liquid {
    /// Builds a client from `LIQUID_DECISIONS_URL` and one of `LIQUID_API_KEY` or
    /// `LIQUID_API_KEY_COMMAND`. An empty variable counts as unset. The error says why the
    /// judgment rules are off and how to turn them on.
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let key = match (var("LIQUID_API_KEY"), var("LIQUID_API_KEY_COMMAND")) {
            (Some(key), None) => Key::Fixed(key),
            (None, Some(command)) => Key::Command(command),
            (Some(_), Some(_)) => {
                return Err("LIQUID_API_KEY and LIQUID_API_KEY_COMMAND are both set, so \
                            judgment rules are off. Unset one and restart the server."
                    .into());
            }
            (None, None) => {
                return Err("Neither LIQUID_API_KEY nor LIQUID_API_KEY_COMMAND is set, so \
                            judgment rules are off. Set one and restart the server."
                    .into());
            }
        };
        let url = var("LIQUID_DECISIONS_URL").unwrap_or_else(|| DEFAULT_URL.into());
        check_url(&url).map_err(|problem| {
            format!(
                "LIQUID_DECISIONS_URL is {url:?}. {problem} Judgment rules are off. Fix it and \
                 restart the server."
            )
        })?;
        Ok(Self::new(url, key))
    }

    pub(crate) fn new(url: String, key: Key) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A followed redirect would post the paragraph again, to a host nobody configured.
            .max_redirects(0)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        Self { agent, url, key }
    }

    /// Asks every question in [`QUESTIONS`] about one paragraph.
    pub fn judge(&self, paragraph: &str) -> Result<Vec<Verdict>, JudgeError> {
        let token = self.key.token()?;
        let mut response = self
            .agent
            .post(&self.url)
            .header("Authorization", format!("Bearer {token}"))
            .send_json(request(paragraph))
            .map_err(|e| JudgeError::Transport(transport_kind(&e)))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(JudgeError::Status(status));
        }
        let reply: Reply = response.body_mut().read_json().map_err(|_| JudgeError::Unreadable)?;
        verdicts(&reply)
    }
}

/// Accepts any https URL, and an http URL only for a loopback host. Plain http elsewhere
/// would send the bearer token in cleartext.
fn check_url(url: &str) -> Result<(), &'static str> {
    let uri: ureq::http::Uri = url.parse().map_err(|_| "It is not a valid URL.")?;
    let host = uri.host().unwrap_or_default();
    match uri.scheme_str() {
        Some("https") if !host.is_empty() => Ok(()),
        Some("http") if is_loopback(host) => Ok(()),
        Some("http") if !host.is_empty() => Err("Plain http would send the key unencrypted. \
                                                 Use https, or use http only for 127.0.0.1, \
                                                 ::1 or localhost."),
        _ => Err("It is not an http or https URL."),
    }
}

fn is_loopback(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A short name for a transport failure. ureq's own messages can quote a body.
fn transport_kind(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Timeout(_) => "timeout".into(),
        ureq::Error::Io(e) => format!("{:?}", e.kind()),
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => "redirect".into(),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "tls".into(),
        _ => "connection".into(),
    }
}

fn request(paragraph: &str) -> Value {
    let questions: serde_json::Map<String, Value> = QUESTIONS
        .iter()
        .map(|q| {
            let criteria = json!({ CLEAR: q.clear, VIOLATION: q.violation });
            let question =
                json!({ "type": "choice", "instructions": q.instructions, "criteria": criteria });
            (q.rule.to_string(), question)
        })
        .collect();
    json!({ "model": MODEL, "state": paragraph, "questions": questions })
}

fn verdicts(reply: &Reply) -> Result<Vec<Verdict>, JudgeError> {
    QUESTIONS
        .iter()
        .map(|q| {
            let answer = reply.answers.get(q.rule).ok_or(JudgeError::Undecided(q.rule))?;
            if answer.choice != CLEAR && answer.choice != VIOLATION {
                return Err(JudgeError::Undecided(q.rule));
            }
            let chosen = if answer.choice == VIOLATION { 1.0 } else { 0.0 };
            let probability = answer.probabilities.get(VIOLATION).copied().unwrap_or(chosen);
            Ok(Verdict { rule: q.rule, message: q.message, probability })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{answering, refusing, serve_once, stub_client};

    #[test]
    fn test_a_judgment_posts_every_question_and_reads_the_violation_probability() {
        let (base, server) = serve_once(200, answering(0.9));
        let verdicts = stub_client(&base, "key").judge("It was decided.").unwrap();
        let (head, sent) = server.join().unwrap();

        assert!(head.starts_with("POST /decisions/v1/systemone HTTP/1.1\r\n"));
        assert!(head.to_lowercase().contains("authorization: bearer key\r\n"));
        assert_eq!(sent["model"], MODEL);
        assert_eq!(sent["state"], "It was decided.");
        assert_eq!(sent["questions"]["passive-voice"]["type"], "choice");
        assert_eq!(sent["questions"].as_object().unwrap().len(), QUESTIONS.len());
        assert_eq!(verdicts.len(), QUESTIONS.len());
        assert!(verdicts.iter().all(|v| (v.probability - 0.9).abs() < f64::EPSILON));
    }

    #[test]
    fn test_the_decisions_url_is_used_as_given() {
        let (base, server) = serve_once(200, answering(0.1));
        let url = format!("{base}/gateway/liquid/decide");
        Liquid::new(url, Key::Fixed("key".into())).judge("Text.").unwrap();
        assert!(server.join().unwrap().0.starts_with("POST /gateway/liquid/decide HTTP/1.1"));
    }

    #[test]
    fn test_a_key_command_runs_for_each_request_and_its_output_is_the_token() {
        let (base, server) = serve_once(200, answering(0.1));
        let key = Key::Command("printf ' fresh-token\\n'".into());
        Liquid::new(format!("{base}/d"), key).judge("Text.").unwrap();
        let head = server.join().unwrap().0.to_lowercase();
        assert!(head.contains("authorization: bearer fresh-token\r\n"), "{head}");
    }

    #[test]
    fn test_a_failing_key_command_stops_the_request_and_reports_its_stderr() {
        let key = Key::Command("echo; echo 'not signed in; run login' >&2; exit 3".into());
        let error = Liquid::new(refusing(), key).judge("Text.").unwrap_err();
        let expected = "exited with status 3: not signed in; run login";
        assert_eq!(error, JudgeError::KeyCommand(expected.into()));
        assert!(error.to_string().contains("run it in a shell"));
    }

    #[test]
    fn test_a_key_command_that_prints_nothing_fails() {
        let error = Liquid::new(refusing(), Key::Command("true".into())).judge("Text.");
        assert_eq!(error, Err(JudgeError::KeyCommand("printed no token: no message".into())));
    }

    fn config_error(vars: &[(&str, &str)]) -> String {
        let lookup = |name: &str| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string());
        Liquid::from_vars(lookup).err().expect("a configuration error")
    }

    #[test]
    fn test_configuration_needs_exactly_one_key_source_and_an_http_url() {
        assert!(config_error(&[]).starts_with("Neither LIQUID_API_KEY nor"));
        let both = [("LIQUID_API_KEY", "k"), ("LIQUID_API_KEY_COMMAND", "c")];
        assert!(config_error(&both).contains("both set"));
        let bad_url = [("LIQUID_API_KEY", "k"), ("LIQUID_DECISIONS_URL", "llm.example/decide")];
        assert!(config_error(&bad_url).starts_with("LIQUID_DECISIONS_URL is \"llm.example"));
    }

    #[test]
    fn test_plain_http_is_refused_for_a_remote_host() {
        for url in
            ["http://llm.example/decide", "http://10.0.0.1:8080/d", "http://127.evil.example/d"]
        {
            let error = config_error(&[("LIQUID_API_KEY", "k"), ("LIQUID_DECISIONS_URL", url)]);
            assert!(error.contains("unencrypted"), "{url}: {error}");
            assert!(error.contains("Use https"), "{url}: {error}");
        }
    }

    #[test]
    fn test_plain_http_is_allowed_for_a_loopback_host() {
        for url in [
            "http://127.0.0.1:8080/d",
            "http://localhost/d",
            "http://LOCALHOST:9/d",
            "http://[::1]:8080/d",
            "https://llm.example/d",
        ] {
            assert_eq!(check_url(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn test_a_key_command_and_a_url_configure_the_client() {
        let vars = |name: &str| match name {
            "LIQUID_API_KEY_COMMAND" => Some("token-helper print".to_string()),
            "LIQUID_DECISIONS_URL" => Some("https://llm.example/decisions/v1/systemone".into()),
            _ => None,
        };
        let client = Liquid::from_vars(vars).expect("a client");
        assert_eq!(client.url, "https://llm.example/decisions/v1/systemone");
        assert!(matches!(client.key, Key::Command(ref c) if c == "token-helper print"));
        let default = Liquid::from_vars(|n| (n == "LIQUID_API_KEY").then(|| "k".into()));
        assert_eq!(default.expect("a client").url, DEFAULT_URL);
    }

    #[test]
    fn test_an_error_status_is_reported_without_the_body() {
        let marker = "PARAGRAPH-TEXT-MARKER";
        let (base, server) = serve_once(401, json!({ "error": { "message": marker } }).to_string());
        let error = stub_client(&base, "bad").judge(marker).unwrap_err();
        server.join().unwrap();
        assert_eq!(error, JudgeError::Status(401));
        assert!(!error.to_string().contains(marker));
        assert!(error.to_string().contains("LIQUID_API_KEY"));
    }

    #[test]
    fn test_a_reply_that_is_not_json_is_unreadable() {
        let (base, server) = serve_once(200, "not json".into());
        assert_eq!(stub_client(&base, "key").judge("Text."), Err(JudgeError::Unreadable));
        server.join().unwrap();
    }

    #[test]
    fn test_a_missing_answer_or_unknown_choice_is_undecided() {
        let missing = Reply { answers: HashMap::new() };
        assert_eq!(verdicts(&missing), Err(JudgeError::Undecided("passive-voice")));
        let reply: Reply = serde_json::from_value(json!({ "answers": {
            "passive-voice": { "choice": "maybe" }
        }}))
        .unwrap();
        assert_eq!(verdicts(&reply), Err(JudgeError::Undecided("passive-voice")));
    }

    #[test]
    fn test_without_probabilities_the_choice_sets_the_probability() {
        let answers: serde_json::Map<String, Value> = QUESTIONS
            .iter()
            .map(|q| (q.rule.to_string(), json!({ "choice": VIOLATION })))
            .collect();
        let reply: Reply = serde_json::from_value(json!({ "answers": answers })).unwrap();
        assert!(
            verdicts(&reply).unwrap().iter().all(|v| (v.probability - 1.0).abs() < f64::EPSILON)
        );
    }

    #[test]
    fn test_a_refused_connection_is_a_transport_error() {
        let error = stub_client(&refusing(), "key").judge("Text.").unwrap_err();
        assert!(matches!(error, JudgeError::Transport(_)), "{error:?}");
    }

    #[test]
    fn test_only_key_network_and_rate_limit_failures_fail_every_request() {
        let shared = [
            JudgeError::KeyCommand(String::new()),
            JudgeError::Transport(String::new()),
            JudgeError::Status(401),
            JudgeError::Status(403),
            JudgeError::Status(429),
        ];
        assert!(shared.iter().all(JudgeError::fails_every_request));
        let own = [JudgeError::Status(500), JudgeError::Unreadable, JudgeError::Undecided("x")];
        assert!(!own.iter().any(JudgeError::fails_every_request));
    }

    #[test]
    fn test_severity_follows_the_thresholds() {
        assert_eq!(severity(0.95), Some(DiagnosticSeverity::WARNING));
        assert_eq!(severity(WARNING_AT), Some(DiagnosticSeverity::WARNING));
        assert_eq!(severity(0.6), Some(DiagnosticSeverity::HINT));
        assert_eq!(severity(HINT_AT), Some(DiagnosticSeverity::HINT));
        assert_eq!(severity(0.49), None);
    }
}
