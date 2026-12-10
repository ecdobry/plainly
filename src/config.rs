//! Settings for the rules: which ones run, their thresholds, the filler words and the judgment
//! questions.
//!
//! Settings come in layers. The built-in defaults come first. The editor's
//! `initializationOptions` override them, and the nearest `plainly.toml` overrides both. Each
//! layer overrides only the fields it sets. `disable` collects the rule ids of every layer.
//! Questions merge by rule id, and the later layer wins.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use lsp_types::DiagnosticSeverity;
use serde::Deserialize;
use toml::de::{DeTable, DeValue};

use crate::judge::{self, Question};

/// The name of the project file plainly looks for.
pub const FILE_NAME: &str = "plainly.toml";

const FILLERS: [&str; 10] = [
    "actually",
    "basically",
    "clearly",
    "essentially",
    "literally",
    "obviously",
    "quite",
    "really",
    "simply",
    "very",
];

/// One source of settings. Every field is optional, so a layer overrides only what it sets.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    #[serde(default)]
    disable: Vec<String>,
    fillers: Option<Vec<String>>,
    max_sentence_words: Option<usize>,
    warning_at: Option<f64>,
    hint_at: Option<f64>,
    min_words: Option<usize>,
    #[serde(default)]
    question: Vec<Question>,
}

/// The settings for one document, after every layer is applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    disabled: BTreeSet<String>,
    fillers: HashSet<String>,
    /// ASD-STE100 caps a procedural sentence at 20 words and a descriptive one at 25.
    pub max_sentence_words: usize,
    warning_at: f64,
    hint_at: f64,
    /// A paragraph needs this many words before it is worth a request.
    pub min_words: usize,
    questions: Vec<Question>,
    enabled: Arc<[Question]>,
    questions_key: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            disabled: BTreeSet::new(),
            fillers: FILLERS.iter().map(|f| (*f).to_string()).collect(),
            max_sentence_words: 25,
            warning_at: 0.8,
            hint_at: 0.5,
            min_words: 4,
            questions: judge::builtin_questions(),
            enabled: Arc::new([]),
            questions_key: 0,
        }
        .finish()
    }
}

impl Config {
    /// Whether the rule with this id runs.
    pub fn enabled(&self, rule: &str) -> bool {
        !self.disabled.contains(rule)
    }

    /// Whether `word`, in any case, is a filler word.
    pub fn is_filler(&self, word: &str) -> bool {
        self.fillers.contains(&word.to_lowercase())
    }

    /// The diagnostic severity for a violation probability, or `None` below the hint threshold.
    pub fn severity(&self, probability: f64) -> Option<DiagnosticSeverity> {
        if probability >= self.warning_at {
            Some(DiagnosticSeverity::WARNING)
        } else if probability >= self.hint_at {
            Some(DiagnosticSeverity::HINT)
        } else {
            None
        }
    }

    /// The judgment questions that are not disabled, in the order plainly asks them.
    pub fn questions(&self) -> &Arc<[Question]> {
        &self.enabled
    }

    /// A fingerprint of [`Config::questions`]. Two configs with the same key ask the same
    /// questions, so they can share verdicts.
    pub fn questions_key(&self) -> u64 {
        self.questions_key
    }

    /// Applies `layer` over this config. The error names the field that makes the result
    /// invalid.
    fn with(&self, layer: Layer) -> Result<Self, Invalid> {
        check_questions(&layer.question)?;
        let mut next = self.clone();
        next.disabled.extend(layer.disable);
        if let Some(fillers) = layer.fillers {
            next.fillers = fillers.iter().map(|f| f.to_lowercase()).collect();
        }
        next.max_sentence_words = layer.max_sentence_words.unwrap_or(next.max_sentence_words);
        next.warning_at = layer.warning_at.unwrap_or(next.warning_at);
        next.hint_at = layer.hint_at.unwrap_or(next.hint_at);
        next.min_words = layer.min_words.unwrap_or(next.min_words);
        for question in layer.question {
            match next.questions.iter_mut().find(|q| q.rule == question.rule) {
                Some(existing) => *existing = question,
                None => next.questions.push(question),
            }
        }
        next.check_numbers(layer.hint_at.is_some())?;
        Ok(next.finish())
    }

    fn check_numbers(&self, layer_set_hint: bool) -> Result<(), Invalid> {
        for (field, value) in [("warning_at", self.warning_at), ("hint_at", self.hint_at)] {
            if !(0.0..=1.0).contains(&value) {
                return Err(Invalid::new([field], format!("{value} is not between 0 and 1")));
            }
        }
        if self.hint_at > self.warning_at {
            let field = if layer_set_hint { "hint_at" } else { "warning_at" };
            let problem = format!(
                "hint_at ({}) is above warning_at ({}), so no paragraph could get a hint",
                self.hint_at, self.warning_at
            );
            return Err(Invalid::new([field], problem));
        }
        if self.max_sentence_words == 0 {
            return Err(Invalid::new(["max_sentence_words"], "must be at least 1".into()));
        }
        Ok(())
    }

    fn finish(mut self) -> Self {
        let enabled: Vec<Question> =
            self.questions.iter().filter(|q| self.enabled(&q.rule)).cloned().collect();
        let mut hasher = DefaultHasher::new();
        enabled.hash(&mut hasher);
        self.questions_key = hasher.finish();
        self.enabled = enabled.into();
        self
    }
}

fn check_questions(questions: &[Question]) -> Result<(), Invalid> {
    for (index, q) in questions.iter().enumerate() {
        let fields = [
            ("rule", &q.rule),
            ("message", &q.message),
            ("instructions", &q.instructions),
            ("clear", &q.clear),
            ("violation", &q.violation),
        ];
        if let Some((field, _)) = fields.iter().find(|(_, value)| value.trim().is_empty()) {
            let path = vec![Step::from("question"), Step::Index(index), Step::from(field)];
            return Err(Invalid { path, problem: "must not be empty".into() });
        }
    }
    Ok(())
}

/// One step of a path to a field, such as `question[1].clear`.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

impl From<&str> for Step {
    fn from(key: &str) -> Self {
        Self::Key(key.into())
    }
}

impl From<&&str> for Step {
    fn from(key: &&str) -> Self {
        Self::Key((*key).into())
    }
}

/// A layer that parses but breaks a rule about its values.
#[derive(Debug)]
struct Invalid {
    path: Vec<Step>,
    problem: String,
}

impl Invalid {
    fn new<const N: usize>(path: [&str; N], problem: String) -> Self {
        Self { path: path.iter().map(Step::from).collect(), problem }
    }
}

fn render(path: &[Step]) -> String {
    path.iter()
        .enumerate()
        .map(|(at, step)| match step {
            Step::Key(key) if at == 0 => key.clone(),
            Step::Key(key) => format!(".{key}"),
            Step::Index(index) => format!("[{index}]"),
        })
        .collect()
}

/// Why plainly ignored one source of settings.
#[derive(Debug, PartialEq)]
pub struct ConfigError {
    /// The file, or `initializationOptions` for the editor's settings.
    pub origin: String,
    pub line: Option<usize>,
    pub field: Option<String>,
    pub problem: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.origin)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        if let Some(field) = &self.field {
            write!(f, ": `{field}`")?;
        }
        write!(f, ": {}", self.problem)
    }
}

/// Applies the editor's `initializationOptions` over `base`. `None` and JSON `null` change
/// nothing.
pub fn from_editor(
    options: Option<serde_json::Value>,
    base: &Config,
) -> Result<Config, ConfigError> {
    let origin = "initializationOptions";
    let options = match options {
        None | Some(serde_json::Value::Null) => return Ok(base.clone()),
        Some(options) => options,
    };
    let error = |field, problem| ConfigError { origin: origin.into(), line: None, field, problem };
    let layer: Layer = serde_json::from_value(options).map_err(|e| error(None, e.to_string()))?;
    base.with(layer).map_err(|invalid| error(Some(render(&invalid.path)), invalid.problem))
}

/// Applies the TOML text of the file at `path` over `base`.
pub fn from_file(path: &Path, text: &str, base: &Config) -> Result<Config, ConfigError> {
    let error = |at: Option<Range<usize>>, field: Option<String>, problem: String| ConfigError {
        origin: path.display().to_string(),
        line: at.map(|span| line_of(text, span.start)),
        field,
        problem,
    };
    let layer: Layer = toml::from_str(text).map_err(|e| {
        let field = e.span().and_then(|span| field_at(text, span.start));
        error(e.span(), field.map(|path| render(&path)), e.message().to_string())
    })?;
    base.with(layer).map_err(|invalid| {
        let span = span_of(text, &invalid.path);
        error(span, Some(render(&invalid.path)), invalid.problem)
    })
}

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count() + 1
}

/// Every key in a TOML document, with the path to it and the span from its key to the end of
/// its value.
fn entries(text: &str) -> Vec<(Vec<Step>, Range<usize>)> {
    let mut out = Vec::new();
    if let Ok(document) = DeTable::parse(text) {
        collect_table(document.get_ref(), &[], &mut out);
    }
    out
}

fn collect_table(table: &DeTable<'_>, path: &[Step], out: &mut Vec<(Vec<Step>, Range<usize>)>) {
    for (key, value) in table {
        let mut here = path.to_vec();
        here.push(Step::Key(key.get_ref().to_string()));
        let span = key.span().start..value.span().end;
        collect_value(value.get_ref(), &here, out);
        out.push((here, span));
    }
}

fn collect_value(value: &DeValue<'_>, path: &[Step], out: &mut Vec<(Vec<Step>, Range<usize>)>) {
    match value {
        DeValue::Table(table) => collect_table(table, path, out),
        DeValue::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mut here = path.to_vec();
                here.push(Step::Index(index));
                collect_value(item.get_ref(), &here, out);
                out.push((here, item.span()));
            }
        }
        _ => {}
    }
}

/// The span of the field at `path`.
fn span_of(text: &str, path: &[Step]) -> Option<Range<usize>> {
    entries(text).into_iter().find(|(here, _)| here == path).map(|(_, span)| span)
}

/// The path to the innermost key whose span holds `offset`. Children come before their
/// parents in [`entries`], so the first match is the innermost.
fn field_at(text: &str, offset: usize) -> Option<Vec<Step>> {
    entries(text)
        .into_iter()
        .find(|(path, span)| span.contains(&offset) && matches!(path.last(), Some(Step::Key(_))))
        .map(|(path, _)| path)
}

/// The nearest `plainly.toml` at or above `dir`. When there is none, the first one directly
/// inside a workspace root.
pub fn find(dir: Option<&Path>, roots: &[PathBuf]) -> Option<PathBuf> {
    dir.into_iter()
        .flat_map(Path::ancestors)
        .chain(roots.iter().map(PathBuf::as_path))
        .map(|dir| dir.join(FILE_NAME))
        .find(|candidate| candidate.is_file())
}

/// Finds the settings for each document, and remembers each file until it changes.
pub struct Settings {
    base: Arc<Config>,
    roots: Vec<PathBuf>,
    /// Each file's stamp when plainly read it, and the settings it produced.
    files: HashMap<PathBuf, (Option<Stamp>, Arc<Config>)>,
}

/// A file's modification time and length. A change to either means plainly reads it again.
type Stamp = (SystemTime, u64);

impl Settings {
    /// `base` holds the defaults and the editor's settings. `roots` are the workspace folders,
    /// searched when no file sits above a document.
    pub fn new(base: Config, roots: Vec<PathBuf>) -> Self {
        Self { base: Arc::new(base), roots, files: HashMap::new() }
    }

    /// The settings for the document at `path`, or for a document with no path. The error is
    /// set only when plainly first reads a broken version of a file, so the caller logs it
    /// once. The settings then fall back to `base`.
    pub fn for_document(&mut self, path: Option<&Path>) -> (Arc<Config>, Option<ConfigError>) {
        let Some(file) = find(path.and_then(Path::parent), &self.roots) else {
            return (Arc::clone(&self.base), None);
        };
        let stamp = fs::metadata(&file).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        if let Some((seen, config)) = self.files.get(&file)
            && stamp.is_some()
            && *seen == stamp
        {
            return (Arc::clone(config), None);
        }
        let loaded = fs::read_to_string(&file)
            .map_err(|e| ConfigError {
                origin: file.display().to_string(),
                line: None,
                field: None,
                problem: format!("cannot read it: {e}"),
            })
            .and_then(|text| from_file(&file, &text, &self.base));
        let (config, error) = match loaded {
            Ok(config) => (Arc::new(config), None),
            Err(error) => (Arc::clone(&self.base), Some(error)),
        };
        self.files.insert(file, (stamp, Arc::clone(&config)));
        (config, error)
    }
}

/// Parses `text` as a `plainly.toml` over the defaults. For tests that need a config.
#[cfg(test)]
pub fn from_toml(text: &str) -> Config {
    from_file(Path::new(FILE_NAME), text, &Config::default()).expect("valid test settings")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(text: &str) -> Result<Config, ConfigError> {
        from_file(Path::new("/p/plainly.toml"), text, &Config::default())
    }

    fn question(rule: &str) -> String {
        format!(
            "[[question]]\nrule = \"{rule}\"\nmessage = \"m\"\ninstructions = \"i\"\n\
             clear = \"c\"\nviolation = \"v\"\n"
        )
    }

    fn rules(config: &Config) -> Vec<&str> {
        config.questions().iter().map(|q| q.rule.as_str()).collect()
    }

    #[test]
    fn test_the_defaults_match_the_built_in_rules() {
        let config = Config::default();
        assert_eq!(rules(&config), ["passive-voice", "one-idea", "mechanism-first", "hedging"]);
        assert!(config.is_filler("Really"));
        assert_eq!(config.max_sentence_words, 25);
        assert_eq!(config.min_words, 4);
    }

    #[test]
    fn test_severity_follows_the_thresholds() {
        let config = Config::default();
        assert_eq!(config.severity(0.95), Some(DiagnosticSeverity::WARNING));
        assert_eq!(config.severity(0.8), Some(DiagnosticSeverity::WARNING));
        assert_eq!(config.severity(0.6), Some(DiagnosticSeverity::HINT));
        assert_eq!(config.severity(0.5), Some(DiagnosticSeverity::HINT));
        assert_eq!(config.severity(0.49), None);
        let strict = file("warning_at = 0.6\nhint_at = 0.3\n").unwrap();
        assert_eq!(strict.severity(0.6), Some(DiagnosticSeverity::WARNING));
        assert_eq!(strict.severity(0.3), Some(DiagnosticSeverity::HINT));
    }

    #[test]
    fn test_a_file_overrides_only_the_fields_it_sets() {
        let config = file("max_sentence_words = 20\nfillers = [\"Just\"]\n").unwrap();
        assert_eq!(config.max_sentence_words, 20);
        assert!(config.is_filler("just"));
        assert!(!config.is_filler("really"));
        assert_eq!(config.min_words, 4);
        assert_eq!(config.severity(0.8), Some(DiagnosticSeverity::WARNING));
    }

    #[test]
    fn test_the_file_overrides_the_editor_field_by_field() {
        let options = json!({ "max_sentence_words": 30, "min_words": 6, "warning_at": 0.9 });
        let editor = from_editor(Some(options), &Config::default()).unwrap();
        let both = from_file(Path::new("/p/plainly.toml"), "max_sentence_words = 20\n", &editor);
        let both = both.unwrap();
        assert_eq!(both.max_sentence_words, 20);
        assert_eq!(both.min_words, 6);
        assert_eq!(both.severity(0.85), Some(DiagnosticSeverity::HINT));
    }

    #[test]
    fn test_disable_collects_the_rule_ids_of_every_layer() {
        let options = json!({ "disable": ["hedging"] });
        let editor = from_editor(Some(options), &Config::default()).unwrap();
        let both = from_file(Path::new("/p/plainly.toml"), "disable = [\"one-idea\"]\n", &editor);
        let both = both.unwrap();
        assert!(!both.enabled("hedging"));
        assert!(!both.enabled("one-idea"));
        assert!(both.enabled("filler-word"));
        assert_eq!(rules(&both), ["passive-voice", "mechanism-first"]);
    }

    #[test]
    fn test_questions_merge_by_rule_id_and_the_later_layer_wins() {
        let options = json!({ "question": [{
            "rule": "jargon", "message": "editor", "instructions": "i",
            "clear": "c", "violation": "v",
        }]});
        let editor = from_editor(Some(options), &Config::default()).unwrap();
        let text = format!("{}{}", question("jargon"), question("hedging"));
        let both = from_file(Path::new("/p/plainly.toml"), &text, &editor).unwrap();
        let rules = rules(&both);
        assert_eq!(rules, ["passive-voice", "one-idea", "mechanism-first", "hedging", "jargon"]);
        let jargon = both.questions().iter().find(|q| q.rule == "jargon").unwrap();
        assert_eq!(jargon.message, "m");
        let hedging = both.questions().iter().find(|q| q.rule == "hedging").unwrap();
        assert_eq!(hedging.instructions, "i");
    }

    #[test]
    fn test_the_questions_key_changes_with_the_questions_asked() {
        let default = Config::default();
        assert_ne!(
            file("disable = [\"hedging\"]\n").unwrap().questions_key(),
            default.questions_key()
        );
        assert_ne!(file(&question("jargon")).unwrap().questions_key(), default.questions_key());
        let code_only = file("disable = [\"filler-word\"]\n").unwrap();
        assert_eq!(code_only.questions_key(), default.questions_key());
    }

    #[test]
    fn test_an_unknown_key_names_the_file_line_and_field() {
        let error = file("min_words = 3\nmax_words = 9\n").unwrap_err();
        assert_eq!(error.origin, "/p/plainly.toml");
        assert_eq!(error.line, Some(2));
        assert_eq!(error.field.as_deref(), Some("max_words"));
        assert!(error.problem.contains("unknown field `max_words`"), "{}", error.problem);
    }

    #[test]
    fn test_an_unknown_key_in_a_question_names_its_path() {
        let text = format!("{}hint = \"h\"\n", question("jargon"));
        let error = file(&text).unwrap_err();
        assert_eq!(error.line, Some(7));
        assert_eq!(error.field.as_deref(), Some("question[0].hint"));
    }

    #[test]
    fn test_a_value_of_the_wrong_type_names_its_field() {
        let error = file("\nmax_sentence_words = \"twenty\"\n").unwrap_err();
        assert_eq!(error.line, Some(2));
        assert_eq!(error.field.as_deref(), Some("max_sentence_words"));
    }

    #[test]
    fn test_a_syntax_error_names_the_line() {
        let error = file("min_words = 3\nfillers = [\n").unwrap_err();
        assert_eq!(error.origin, "/p/plainly.toml");
        assert!(error.line.is_some());
    }

    #[test]
    fn test_hint_at_above_warning_at_is_rejected_at_the_field_that_broke_it() {
        let error = file("warning_at = 0.9\nhint_at = 0.95\n").unwrap_err();
        assert_eq!((error.line, error.field.as_deref()), (Some(2), Some("hint_at")));
        assert!(error.problem.contains("above warning_at"));
        let error = file("warning_at = 0.4\n").unwrap_err();
        assert_eq!((error.line, error.field.as_deref()), (Some(1), Some("warning_at")));
    }

    #[test]
    fn test_a_threshold_outside_zero_to_one_is_rejected() {
        let error = file("hint_at = -0.1\n").unwrap_err();
        assert_eq!(error.field.as_deref(), Some("hint_at"));
        let error = file("warning_at = nan\n").unwrap_err();
        assert_eq!(error.field.as_deref(), Some("warning_at"));
    }

    #[test]
    fn test_a_zero_sentence_limit_is_rejected() {
        let error = file("max_sentence_words = 0\n").unwrap_err();
        assert_eq!(error.field.as_deref(), Some("max_sentence_words"));
    }

    #[test]
    fn test_an_empty_question_field_is_rejected_with_its_path_and_line() {
        let text = format!(
            "{}{}",
            question("jargon"),
            question("x").replace("clear = \"c\"", "clear = \" \"")
        );
        let error = file(&text).unwrap_err();
        assert_eq!(error.field.as_deref(), Some("question[1].clear"));
        assert_eq!(error.line, Some(11));
        assert_eq!(error.problem, "must not be empty");
    }

    #[test]
    fn test_a_question_missing_a_field_is_rejected() {
        let text = question("jargon").replace("violation = \"v\"\n", "");
        let error = file(&text).unwrap_err();
        assert!(error.problem.contains("missing field `violation`"), "{}", error.problem);
        assert_eq!(error.line, Some(1));
    }

    #[test]
    fn test_bad_editor_options_name_the_field_without_a_line() {
        let error = from_editor(Some(json!({ "hint_at": 0.9 })), &Config::default()).unwrap_err();
        assert_eq!(error.origin, "initializationOptions");
        assert_eq!(error.line, None);
        assert_eq!(error.field.as_deref(), Some("hint_at"));
        let error = from_editor(Some(json!({ "colour": 1 })), &Config::default()).unwrap_err();
        assert!(error.problem.contains("unknown field `colour`"));
        assert_eq!(error.to_string(), format!("initializationOptions: {}", error.problem));
    }

    #[test]
    fn test_missing_editor_options_change_nothing() {
        let base = Config::default();
        assert_eq!(from_editor(None, &base), Ok(base.clone()));
        assert_eq!(from_editor(Some(serde_json::Value::Null), &base), Ok(base));
    }

    #[test]
    fn test_an_error_renders_as_file_line_field_problem() {
        let error = file("hint_at = 2.0\n").unwrap_err();
        assert_eq!(error.to_string(), "/p/plainly.toml:1: `hint_at`: 2 is not between 0 and 1");
    }

    /// The body of the first fenced TOML block after `heading` in the README.
    fn readme_toml(heading: &str, nth: usize) -> String {
        let readme = include_str!("../README.md");
        let section = &readme[readme.find(heading).expect("the heading")..];
        let block = section.split("```toml\n").nth(nth + 1).expect("a TOML block");
        block.split("```").next().unwrap_or_default().to_string()
    }

    #[test]
    fn test_the_readme_examples_are_valid_settings() {
        let example = from_toml(&readme_toml("## Configuration", 0));
        assert!(!example.enabled("hedging"));
        assert!(example.questions().iter().any(|q| q.rule == "jargon"));
        let helix: toml::Table = toml::from_str(&readme_toml("## Configuration", 1)).unwrap();
        let options = helix["language-server"]["plainly"]["config"].clone();
        let layer: Layer = options.try_into().unwrap();
        let editor = Config::default().with(layer).unwrap();
        assert!(!editor.enabled("filler-word"));
    }

    fn temp_tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("plainly-{name}-{}", std::process::id()));
        // A tree left by an earlier, failed run may or may not exist.
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo/docs/deep")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        root
    }

    #[test]
    fn test_the_nearest_file_above_the_document_wins() {
        let root = temp_tree("nearest");
        std::fs::write(root.join("repo/plainly.toml"), "").unwrap();
        std::fs::write(root.join("repo/docs/plainly.toml"), "").unwrap();
        let found = find(Some(&root.join("repo/docs/deep")), &[]);
        assert_eq!(found, Some(root.join("repo/docs/plainly.toml")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_without_a_file_above_the_document_a_workspace_root_is_used() {
        let root = temp_tree("fallback");
        std::fs::write(root.join("repo/plainly.toml"), "").unwrap();
        let roots = [root.join("elsewhere"), root.join("repo")];
        let found = find(Some(&root.join("elsewhere")), &roots);
        assert_eq!(found, Some(root.join("repo/plainly.toml")));
        assert_eq!(find(None, &roots), Some(root.join("repo/plainly.toml")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_settings_reread_a_file_only_after_it_changes_and_log_a_broken_one_once() {
        let root = temp_tree("reload");
        let file = root.join("repo/plainly.toml");
        let doc = root.join("repo/docs/a.md");
        let mut settings = Settings::new(Config::default(), Vec::new());
        std::fs::write(&file, "min_words = 7\n").unwrap();
        assert_eq!(settings.for_document(Some(&doc)).0.min_words, 7);
        std::fs::write(&file, "min_words = 9\nmax_words = 1\n").unwrap();
        let (config, error) = settings.for_document(Some(&doc));
        assert_eq!(config.min_words, 4);
        assert_eq!(error.unwrap().line, Some(2));
        assert_eq!(settings.for_document(Some(&doc)).1, None);
        std::fs::write(&file, "min_words = 12\n").unwrap();
        assert_eq!(settings.for_document(Some(&doc)).0.min_words, 12);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_settings_without_a_file_use_the_base() {
        let base = from_toml("min_words = 2\n");
        let mut settings = Settings::new(base, Vec::new());
        let (config, error) = settings.for_document(None);
        assert_eq!((config.min_words, error), (2, None));
    }

    #[test]
    fn test_a_workspace_root_is_not_walked_up() {
        let root = temp_tree("no-walk");
        std::fs::write(root.join("repo/plainly.toml"), "").unwrap();
        assert_eq!(find(None, &[root.join("repo/docs")]), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
