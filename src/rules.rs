//! Rules that code can check without judgment.

use std::ops::Range;

use lsp_types::DiagnosticSeverity;

use crate::config::Config;
use crate::text::{self, Prose};

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// One rule broken at one place, as byte offsets into the document.
#[derive(Debug, PartialEq)]
pub struct Finding {
    pub range: Range<usize>,
    pub rule: &'static str,
    pub message: String,
    pub severity: DiagnosticSeverity,
    pub fix: Option<Fix>,
}

/// An edit that resolves a finding.
#[derive(Debug, PartialEq)]
pub struct Fix {
    pub title: String,
    pub range: Range<usize>,
    pub text: String,
    /// Whether an editor may apply the fix without asking, because it is right every time.
    pub preferred: bool,
}

/// Runs every enabled code rule over `prose`, the prose of `source`.
pub fn check(source: &str, prose: &Prose, config: &Config) -> Vec<Finding> {
    let mut findings = Vec::new();
    for block in &prose.blocks {
        for sentence in text::sentences(&prose.masked, block.clone()) {
            findings.extend(long_sentence(prose, sentence.clone(), config.max_sentence_words));
            for word in text::words(&prose.masked, sentence.clone()) {
                findings.extend(numeric_date(prose, word.clone()));
                if config.is_filler(&prose.masked[word.clone()]) {
                    findings.push(filler(source, prose, sentence.start, word));
                }
            }
        }
    }
    findings.retain(|finding| config.enabled(finding.rule));
    findings
}

fn long_sentence(prose: &Prose, sentence: Range<usize>, max: usize) -> Option<Finding> {
    let count = text::words(&prose.masked, sentence.clone()).len();
    (count > max).then(|| Finding {
        range: sentence,
        rule: "long-sentence",
        message: format!("Sentence has {count} words. Split it to {max} or fewer."),
        severity: DiagnosticSeverity::WARNING,
        fix: None,
    })
}

/// A `YYYY-MM-DD` token is a date. An `MM-DD` token can be a range such as "10-15 minutes", so
/// it is only a hint and its fix is not preferred.
fn numeric_date(prose: &Prose, word: Range<usize>) -> Option<Finding> {
    let (written, certain) = month_name_date(&prose.masked[word.clone()])?;
    let (message, severity) = if certain {
        (format!("Write the date with a month name: {written}."), DiagnosticSeverity::WARNING)
    } else {
        (
            format!("If this is a date, write it with a month name: {written}."),
            DiagnosticSeverity::HINT,
        )
    };
    Some(Finding {
        range: word.clone(),
        rule: "numeric-date",
        message,
        severity,
        fix: Some(Fix {
            title: format!("Write \"{written}\""),
            range: word,
            text: written,
            preferred: certain,
        }),
    })
}

/// `MM-DD` as `Oct 9`, and `YYYY-MM-DD` as `Oct 9, 2026`. Anything else is not a date. The
/// flag is `true` only for the form with a year, which cannot be a number range.
fn month_name_date(token: &str) -> Option<(String, bool)> {
    let parts: Vec<&str> = token.split('-').collect();
    if !parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let (year, month, day) = match parts.as_slice() {
        [y, m, d] if y.len() == 4 && m.len() == 2 && d.len() == 2 => (Some(*y), *m, *d),
        [m, d] if m.len() == 2 && d.len() == 2 => (None, *m, *d),
        _ => return None,
    };
    let month: usize = month.parse().ok()?;
    let day: u8 = day.parse().ok()?;
    let name = MONTHS.get(month.checked_sub(1)?)?;
    if !(1..=31).contains(&day) {
        return None;
    }
    Some(match year {
        Some(year) => (format!("{name} {day}, {year}"), true),
        None => (format!("{name} {day}"), false),
    })
}

fn filler(source: &str, prose: &Prose, sentence: usize, word: Range<usize>) -> Finding {
    let text = &prose.masked[word.clone()];
    let (range, replacement) = deletion(source, &prose.masked, sentence, word.clone());
    Finding {
        range: word,
        rule: "filler-word",
        message: format!("Cut \"{text}\": it adds no meaning."),
        severity: DiagnosticSeverity::INFORMATION,
        fix: Some(Fix {
            title: format!("Delete \"{text}\""),
            range,
            text: replacement,
            preferred: true,
        }),
    }
}

/// The edit that deletes `word` and leaves its sentence well formed: one space between its
/// neighbours, no stray comma, and a capital letter if the word started the sentence.
///
/// The capital comes from `source`, and only where it matches `masked`, so a masked code span
/// or URL is never rewritten.
fn deletion(
    source: &str,
    masked: &str,
    sentence: usize,
    word: Range<usize>,
) -> (Range<usize>, String) {
    let before = &masked[..word.start];
    let after = &masked[word.end..];
    if before.ends_with(", ") && !after.starts_with(' ') {
        let end = word.end + usize::from(after.starts_with(','));
        return (word.start - 2..end, String::new());
    }
    let Some(separator) = [", ", " "].into_iter().find(|s| after.starts_with(s)) else {
        let start = if before.ends_with(' ') { word.start - 1 } else { word.start };
        return (start..word.end, String::new());
    };
    let end = word.end + separator.len();
    let starts_sentence = !masked[sentence..word.start].contains(char::is_alphanumeric);
    match source[end..].chars().next() {
        Some(next) if starts_sentence && next.is_lowercase() && masked[end..].starts_with(next) => {
            (word.start..end + next.len_utf8(), next.to_uppercase().collect())
        }
        _ => (word.start..end, String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{Language, prose};

    fn findings(text: &str) -> Vec<Finding> {
        check(text, &prose(text, Language::Markdown), &Config::default())
    }

    /// The text after applying the fix of the first finding.
    fn fixed(text: &str) -> String {
        let fix = findings(text).remove(0).fix.unwrap();
        let mut fixed = text.to_string();
        fixed.replace_range(fix.range, &fix.text);
        fixed
    }

    fn rules(text: &str) -> Vec<&'static str> {
        findings(text).iter().map(|f| f.rule).collect()
    }

    #[test]
    fn test_a_sentence_over_the_limit_is_flagged_and_one_at_the_limit_is_not() {
        let at_limit = format!("{}.", vec!["word"; Config::default().max_sentence_words].join(" "));
        let over = format!("{}.", vec!["word"; Config::default().max_sentence_words + 1].join(" "));
        assert_eq!(rules(&at_limit), Vec::<&str>::new());
        let found = findings(&over);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "long-sentence");
        assert_eq!(found[0].range, 0..over.len());
    }

    #[test]
    fn test_code_spans_count_as_one_word_toward_sentence_length() {
        let words = vec!["word"; Config::default().max_sentence_words - 1].join(" ");
        assert_eq!(rules(&format!("{words} `a b c d e f`.")), Vec::<&str>::new());
    }

    #[test]
    fn test_numeric_dates_get_a_month_name_fix() {
        let found = findings("Ship on 10-09, not 2026-12-09.");
        let fixes: Vec<&str> =
            found.iter().filter_map(|f| f.fix.as_ref()).map(|f| f.text.as_str()).collect();
        assert_eq!(fixes, ["Oct 9", "Dec 9, 2026"]);
    }

    #[test]
    fn test_a_full_date_is_a_warning_with_a_preferred_fix() {
        let found = findings("Ship on 2026-12-09.").remove(0);
        assert_eq!(found.severity, DiagnosticSeverity::WARNING);
        assert!(found.fix.unwrap().preferred);
    }

    #[test]
    fn test_a_month_and_day_is_a_hint_whose_fix_is_not_preferred() {
        let found = findings("It takes 10-15 minutes.").remove(0);
        assert_eq!(found.rule, "numeric-date");
        assert_eq!(found.severity, DiagnosticSeverity::HINT);
        assert!(found.message.starts_with("If this is a date"));
        assert!(!found.fix.unwrap().preferred);
    }

    #[test]
    fn test_things_shaped_like_dates_but_out_of_range_are_not_dates() {
        for token in ["13-01", "00-10", "12-32", "12-00", "1-5", "2026-1-09", "ab-cd", "10-09-"] {
            assert_eq!(month_name_date(token), None, "{token}");
        }
    }

    #[test]
    fn test_dates_inside_code_and_urls_are_ignored() {
        assert_eq!(
            rules("Run `date 10-09` or open https://a.b/2026-12-09 today."),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn test_a_filler_word_fix_deletes_it_with_one_space() {
        assert_eq!(findings("This is Really fast.")[0].rule, "filler-word");
        assert_eq!(fixed("This is Really fast."), "This is fast.");
        assert_eq!(fixed("It is fast really"), "It is fast");
    }

    #[test]
    fn test_a_filler_word_fix_takes_the_comma_after_it_and_capitalizes_the_next_word() {
        assert_eq!(fixed("Really, it works."), "It works.");
        assert_eq!(fixed("Done. Basically, ébauche works."), "Done. Ébauche works.");
        assert_eq!(fixed("\"Really, it works.\""), "\"It works.\"");
        assert_eq!(fixed("Very good work."), "Good work.");
    }

    #[test]
    fn test_a_filler_word_fix_takes_the_comma_before_it_when_nothing_follows() {
        assert_eq!(fixed("It is fast, really"), "It is fast");
        assert_eq!(fixed("It is fast, really."), "It is fast.");
        assert_eq!(fixed("It is, really, fast."), "It is fast.");
    }

    #[test]
    fn test_a_filler_word_fix_does_not_capitalize_code_or_a_url() {
        assert_eq!(fixed("Really, `cargo` works."), "`cargo` works.");
        assert_eq!(fixed("Really, https://a.b works."), "https://a.b works.");
        assert_eq!(fixed("It is really, `cargo`."), "It is `cargo`.");
    }

    fn rules_with(text: &str, settings: &str) -> Vec<&'static str> {
        let config = crate::config::from_toml(settings);
        check(text, &prose(text, Language::Markdown), &config).iter().map(|f| f.rule).collect()
    }

    #[test]
    fn test_a_disabled_code_rule_reports_nothing() {
        let text = "Ship on 2026-10-09. It is really fast.";
        assert_eq!(rules_with(text, "disable = [\"numeric-date\"]\n"), ["filler-word"]);
        assert_eq!(rules_with(text, "disable = [\"filler-word\"]\n"), ["numeric-date"]);
    }

    #[test]
    fn test_the_filler_list_and_the_sentence_limit_come_from_the_settings() {
        let settings = "fillers = [\"Just\"]\nmax_sentence_words = 3\n";
        let text = "It is just really fast.";
        assert_eq!(rules_with(text, settings), ["long-sentence", "filler-word"]);
        let found =
            check(text, &prose(text, Language::Markdown), &crate::config::from_toml(settings));
        assert_eq!(&text[found[1].range.clone()], "just");
    }

    #[test]
    fn test_words_that_contain_a_filler_are_not_fillers() {
        assert_eq!(rules("Every veryfine reality check."), Vec::<&str>::new());
    }
}
