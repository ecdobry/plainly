//! Rules that need judgment, answered by Liquid's decision model.
//!
//! One request carries one paragraph as the state and asks every question about it. Each
//! answer is a choice between `clear` and `violation`, with a probability for each.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use lsp_types::DiagnosticSeverity;
use serde::Deserialize;
use serde_json::{Value, json};

const MODEL: &str = "d1-ultra";
const SYSTEM_ONE_PATH: &str = "/decisions/v1/systemone";
const DEFAULT_BASE_URL: &str = "https://api.liquid.ai";
const TIMEOUT: Duration = Duration::from_secs(30);
const CLEAR: &str = "clear";
const VIOLATION: &str = "violation";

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
    Transport(String),
    Status(u16),
    Unreadable,
    Undecided(&'static str),
}

impl fmt::Display for JudgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(kind) => {
                write!(f, "Liquid request failed ({kind}); check LIQUID_BASE_URL")
            }
            Self::Status(401 | 403) => {
                f.write_str("Liquid refused LIQUID_API_KEY; replace the key")
            }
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

/// A client for Liquid's System One decision endpoint.
pub struct Liquid {
    agent: ureq::Agent,
    url: String,
    key: String,
}

impl Liquid {
    /// Reads `LIQUID_API_KEY` and `LIQUID_BASE_URL`. Returns `None` when the key is unset or
    /// empty, which turns the judgment rules off.
    pub fn from_env() -> Option<Self> {
        let key = std::env::var("LIQUID_API_KEY").ok().filter(|k| !k.is_empty())?;
        let base = std::env::var("LIQUID_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        Some(Self::new(&base, key))
    }

    pub(crate) fn new(base: &str, key: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A followed redirect would post the paragraph again, to a host nobody configured.
            .max_redirects(0)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        let url = format!("{}{SYSTEM_ONE_PATH}", base.trim_end_matches('/'));
        Self { agent, url, key }
    }

    /// Asks every question in [`QUESTIONS`] about one paragraph.
    pub fn judge(&self, paragraph: &str) -> Result<Vec<Verdict>, JudgeError> {
        let mut response = self
            .agent
            .post(&self.url)
            .header("Authorization", format!("Bearer {}", self.key))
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
    use crate::testing::{answering, refusing, serve_once};

    #[test]
    fn a_judgment_posts_every_question_and_reads_the_violation_probability() {
        let (base, server) = serve_once(200, answering(0.9));
        let verdicts = Liquid::new(&base, "key".into()).judge("It was decided.").unwrap();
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
    fn a_trailing_slash_on_the_base_url_does_not_double_the_path() {
        let (base, server) = serve_once(200, answering(0.1));
        Liquid::new(&format!("{base}/"), "key".into()).judge("Text.").unwrap();
        assert!(server.join().unwrap().0.starts_with("POST /decisions/v1/systemone "));
    }

    #[test]
    fn an_error_status_is_reported_without_the_body() {
        let marker = "PARAGRAPH-TEXT-MARKER";
        let (base, server) = serve_once(401, json!({ "error": { "message": marker } }).to_string());
        let error = Liquid::new(&base, "bad".into()).judge(marker).unwrap_err();
        server.join().unwrap();
        assert_eq!(error, JudgeError::Status(401));
        assert!(!error.to_string().contains(marker));
        assert!(error.to_string().contains("LIQUID_API_KEY"));
    }

    #[test]
    fn a_reply_that_is_not_json_is_unreadable() {
        let (base, server) = serve_once(200, "not json".into());
        assert_eq!(Liquid::new(&base, "key".into()).judge("Text."), Err(JudgeError::Unreadable));
        server.join().unwrap();
    }

    #[test]
    fn a_missing_answer_or_unknown_choice_is_undecided() {
        let missing = Reply { answers: HashMap::new() };
        assert_eq!(verdicts(&missing), Err(JudgeError::Undecided("passive-voice")));
        let reply: Reply = serde_json::from_value(json!({ "answers": {
            "passive-voice": { "choice": "maybe" }
        }}))
        .unwrap();
        assert_eq!(verdicts(&reply), Err(JudgeError::Undecided("passive-voice")));
    }

    #[test]
    fn without_probabilities_the_choice_sets_the_probability() {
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
    fn a_refused_connection_is_a_transport_error() {
        let error = Liquid::new(&refusing(), "key".into()).judge("Text.").unwrap_err();
        assert!(matches!(error, JudgeError::Transport(_)), "{error:?}");
    }

    #[test]
    fn severity_follows_the_thresholds() {
        assert_eq!(severity(0.95), Some(DiagnosticSeverity::WARNING));
        assert_eq!(severity(WARNING_AT), Some(DiagnosticSeverity::WARNING));
        assert_eq!(severity(0.6), Some(DiagnosticSeverity::HINT));
        assert_eq!(severity(HINT_AT), Some(DiagnosticSeverity::HINT));
        assert_eq!(severity(0.49), None);
    }
}
