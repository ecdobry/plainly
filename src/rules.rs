//! Rules that code can check without judgment.

use std::ops::Range;

use lsp_types::DiagnosticSeverity;

use crate::text::{self, Prose};

/// ASD-STE100 caps a procedural sentence at 20 words and a descriptive one at 25.
pub const MAX_SENTENCE_WORDS: usize = 25;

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

/// Runs every code rule over the prose of a document.
pub fn check(prose: &Prose) -> Vec<Finding> {
    let mut findings = Vec::new();
    for block in &prose.blocks {
        for sentence in text::sentences(&prose.masked, block.clone()) {
            findings.extend(long_sentence(prose, sentence));
        }
        for word in text::words(&prose.masked, block.clone()) {
            findings.extend(numeric_date(prose, word.clone()));
            findings.extend(filler(prose, word));
        }
    }
    findings
}

fn long_sentence(prose: &Prose, sentence: Range<usize>) -> Option<Finding> {
    let count = text::words(&prose.masked, sentence.clone()).len();
    (count > MAX_SENTENCE_WORDS).then(|| Finding {
        range: sentence,
        rule: "long-sentence",
        message: format!("Sentence has {count} words. Split it to {MAX_SENTENCE_WORDS} or fewer."),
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

fn filler(prose: &Prose, word: Range<usize>) -> Option<Finding> {
    let text = &prose.masked[word.clone()];
    if !FILLERS.contains(&text.to_lowercase().as_str()) {
        return None;
    }
    Some(Finding {
        range: word.clone(),
        rule: "filler-word",
        message: format!("Cut \"{text}\": it adds no meaning."),
        severity: DiagnosticSeverity::INFORMATION,
        fix: Some(Fix {
            title: format!("Delete \"{text}\""),
            range: with_one_space(&prose.masked, word),
            text: String::new(),
            preferred: true,
        }),
    })
}

/// Widens a word's range over the space after it, or else the space before it, so deleting
/// the word leaves one space between its neighbours.
fn with_one_space(masked: &str, word: Range<usize>) -> Range<usize> {
    if masked[word.end..].starts_with(' ') {
        word.start..word.end + 1
    } else if masked[..word.start].ends_with(' ') {
        word.start - 1..word.end
    } else {
        word
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{Language, prose};

    fn findings(text: &str) -> Vec<Finding> {
        check(&prose(text, Language::Markdown))
    }

    fn rules(text: &str) -> Vec<&'static str> {
        findings(text).iter().map(|f| f.rule).collect()
    }

    #[test]
    fn a_sentence_over_the_limit_is_flagged_and_one_at_the_limit_is_not() {
        let at_limit = format!("{}.", vec!["word"; MAX_SENTENCE_WORDS].join(" "));
        let over = format!("{}.", vec!["word"; MAX_SENTENCE_WORDS + 1].join(" "));
        assert_eq!(rules(&at_limit), Vec::<&str>::new());
        let found = findings(&over);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "long-sentence");
        assert_eq!(found[0].range, 0..over.len());
    }

    #[test]
    fn code_spans_count_as_one_word_toward_sentence_length() {
        let words = vec!["word"; MAX_SENTENCE_WORDS - 1].join(" ");
        assert_eq!(rules(&format!("{words} `a b c d e f`.")), Vec::<&str>::new());
    }

    #[test]
    fn numeric_dates_get_a_month_name_fix() {
        let found = findings("Ship on 10-09, not 2026-12-09.");
        let fixes: Vec<&str> =
            found.iter().filter_map(|f| f.fix.as_ref()).map(|f| f.text.as_str()).collect();
        assert_eq!(fixes, ["Oct 9", "Dec 9, 2026"]);
    }

    #[test]
    fn a_full_date_is_a_warning_with_a_preferred_fix() {
        let found = findings("Ship on 2026-12-09.").remove(0);
        assert_eq!(found.severity, DiagnosticSeverity::WARNING);
        assert!(found.fix.unwrap().preferred);
    }

    #[test]
    fn a_month_and_day_is_a_hint_whose_fix_is_not_preferred() {
        let found = findings("It takes 10-15 minutes.").remove(0);
        assert_eq!(found.rule, "numeric-date");
        assert_eq!(found.severity, DiagnosticSeverity::HINT);
        assert!(found.message.starts_with("If this is a date"));
        assert!(!found.fix.unwrap().preferred);
    }

    #[test]
    fn things_shaped_like_dates_but_out_of_range_are_not_dates() {
        for token in ["13-01", "00-10", "12-32", "12-00", "1-5", "2026-1-09", "ab-cd", "10-09-"] {
            assert_eq!(month_name_date(token), None, "{token}");
        }
    }

    #[test]
    fn dates_inside_code_and_urls_are_ignored() {
        assert_eq!(
            rules("Run `date 10-09` or open https://a.b/2026-12-09 today."),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_filler_word_fix_deletes_it_with_one_space() {
        let text = "This is Really fast.";
        let found = findings(text);
        assert_eq!(found[0].rule, "filler-word");
        let fix = found[0].fix.as_ref().unwrap();
        let mut fixed = text.to_string();
        fixed.replace_range(fix.range.clone(), &fix.text);
        assert_eq!(fixed, "This is fast.");
    }

    #[test]
    fn a_filler_word_at_the_end_takes_the_space_before_it() {
        let text = "It is fast, really";
        let fix = findings(text).remove(0).fix.unwrap();
        let mut fixed = text.to_string();
        fixed.replace_range(fix.range, &fix.text);
        assert_eq!(fixed, "It is fast,");
    }

    #[test]
    fn words_that_contain_a_filler_are_not_fillers() {
        assert_eq!(rules("Every veryfine reality check."), Vec::<&str>::new());
    }
}
