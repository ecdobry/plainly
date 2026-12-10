//! Finds the prose in a document and splits it into blocks, sentences and words.

use std::ops::Range;

/// The kinds of document plainly reads. Each kind marks different lines as not prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Markdown,
    GitCommit,
    JjDescription,
}

impl Language {
    /// Maps an LSP `languageId` to a kind. Unknown ids read as Markdown.
    pub fn from_id(id: &str) -> Self {
        match id {
            "git-commit" => Self::GitCommit,
            "jjdescription" => Self::JjDescription,
            _ => Self::Markdown,
        }
    }
}

/// A document reduced to its prose.
///
/// `masked` has the same byte length as the source, so offsets into it are offsets into the
/// source. Code, URLs, list markers and comment lines are blanked to spaces. An inline code span
/// or URL keeps one `x`, so it still counts as one word.
pub struct Prose {
    pub masked: String,
    pub blocks: Vec<Range<usize>>,
}

enum Line {
    /// Not prose. It ends the open block.
    Skip,
    /// Not prose, and nothing after it is prose either.
    Stop,
    Blank,
    /// Prose whose content starts this many bytes into the line.
    Prose(usize),
    /// A list item: prose that starts a new block after its marker.
    Item(usize),
}

/// Lines indented this many columns, outside a paragraph or list item, are an indented code
/// block.
const CODE_INDENT: usize = 4;

/// An open code fence: its marker character, how many it repeats, and its indent in columns.
struct Fence {
    marker: char,
    len: usize,
    indent: usize,
}

impl Fence {
    fn open(trimmed: &str, indent: usize) -> Option<Self> {
        let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let len = trimmed.chars().take_while(|&c| c == marker).count();
        (len >= 3).then_some(Self { marker, len, indent })
    }

    /// A closer uses the same marker at least as many times, and nothing follows it.
    fn closed_by(&self, trimmed: &str, indent: usize) -> bool {
        let len = trimmed.chars().take_while(|&c| c == self.marker).count();
        len >= self.len
            && trimmed[len * self.marker.len_utf8()..].trim().is_empty()
            && indent < self.indent + CODE_INDENT
    }
}

struct Scanner {
    language: Language,
    fence: Option<Fence>,
    front_matter: bool,
    /// The previous line was prose, so an indented line continues it.
    in_paragraph: bool,
    /// The column where the content of the open list item starts.
    list_content: Option<usize>,
}

impl Scanner {
    fn new(language: Language) -> Self {
        Self { language, fence: None, front_matter: false, in_paragraph: false, list_content: None }
    }

    fn classify(&mut self, index: usize, line: &str) -> Line {
        let kind = self.kind(index, line);
        self.in_paragraph = matches!(kind, Line::Prose(_) | Line::Item(_));
        kind
    }

    fn kind(&mut self, index: usize, line: &str) -> Line {
        let trimmed = line.trim_start();
        if self.front_matter {
            self.front_matter = line != "---";
            return Line::Skip;
        }
        if index == 0 && line == "---" && self.language == Language::Markdown {
            self.front_matter = true;
            return Line::Skip;
        }
        let indent = columns(line);
        if let Some(fence) = &self.fence {
            if fence.closed_by(trimmed, indent) {
                self.fence = None;
            }
            return Line::Skip;
        }
        if trimmed.is_empty() {
            return Line::Blank;
        }
        if !self.in_paragraph && self.list_content.is_some_and(|content| indent < content) {
            self.list_content = None;
        }
        let code_indent = self.list_content.unwrap_or(0) + CODE_INDENT;
        if indent < code_indent
            && let Some(fence) = Fence::open(trimmed, indent)
        {
            self.fence = Some(fence);
            return Line::Skip;
        }
        if indent >= code_indent && !self.in_paragraph {
            return Line::Skip;
        }
        if let Some(line) = self.comment(line, trimmed) {
            return line;
        }
        let offset = line.len() - trimmed.len();
        match item_marker(trimmed) {
            Some(marker) => {
                self.list_content = Some(indent + marker);
                Line::Item(offset + marker)
            }
            None => Line::Prose(offset + quote_marker(trimmed)),
        }
    }

    /// Lines the editor or format adds that are not the author's prose.
    fn comment(&self, line: &str, trimmed: &str) -> Option<Line> {
        let (comment, stop) = match self.language {
            Language::GitCommit => (line.starts_with('#'), line.contains(">8")),
            Language::JjDescription => (line.starts_with("JJ:"), line.contains("ignore-rest")),
            Language::Markdown => (trimmed.starts_with('#') || trimmed.starts_with('|'), false),
        };
        match (comment, stop) {
            (true, true) => Some(Line::Stop),
            (true, false) => Some(Line::Skip),
            _ => None,
        }
    }
}

/// The byte length of a list item marker and the space after it, if the line starts with one.
fn item_marker(trimmed: &str) -> Option<usize> {
    if ["- ", "* ", "+ "].iter().any(|m| trimmed.starts_with(m)) {
        return Some(2);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &trimmed[digits..];
    (digits > 0 && (rest.starts_with(". ") || rest.starts_with(") "))).then_some(digits + 2)
}

/// The width of a line's leading whitespace, with tab stops every four columns.
fn columns(line: &str) -> usize {
    let mut width = 0;
    for byte in line.bytes() {
        match byte {
            b' ' => width += 1,
            b'\t' => width += 4 - width % 4,
            _ => break,
        }
    }
    width
}

fn quote_marker(trimmed: &str) -> usize {
    trimmed.len() - trimmed.trim_start_matches(['>', ' ']).len()
}

/// Replaces every byte in `range` except newlines with a space. Spaces are ASCII, so the result
/// stays valid UTF-8 when `range` falls on character boundaries.
fn blank(masked: &mut [u8], range: Range<usize>) {
    for byte in &mut masked[range] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// Blanks `range` but keeps one `x`, so the span still counts as one word.
fn placeholder(masked: &mut [u8], range: Range<usize>) {
    let start = range.start;
    blank(masked, range);
    masked[start] = b'x';
}

/// Finds the prose blocks of `text` and masks everything in it that is not prose.
pub fn prose(text: &str, language: Language) -> Prose {
    let mut masked = text.as_bytes().to_vec();
    let mut blocks = Vec::new();
    let mut open: Option<Range<usize>> = None;
    let mut scanner = Scanner::new(language);
    let mut start = 0;
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches(['\n', '\r']);
        let end = start + line.len();
        match scanner.classify(index, line) {
            Line::Stop => {
                blank(&mut masked, start..text.len());
                break;
            }
            Line::Skip => {
                blank(&mut masked, start..end);
                blocks.extend(open.take());
            }
            Line::Blank => blocks.extend(open.take()),
            Line::Item(content) => {
                blank(&mut masked, start..start + content);
                blocks.extend(open.take());
                open = Some(start + content..end);
            }
            Line::Prose(content) => {
                blank(&mut masked, start..start + content);
                let block = open.get_or_insert(start + content..end);
                block.end = end;
            }
        }
        start += raw.len();
    }
    blocks.extend(open);
    for block in &blocks {
        mask_inline(&mut masked, block.clone());
    }
    // Every masked range starts and ends at a line break or an ASCII delimiter, so it falls on
    // character boundaries, and `blank` and `placeholder` write only ASCII. The bytes stay UTF-8.
    let masked = String::from_utf8(masked).expect("masking writes only ASCII over whole chars");
    Prose { masked, blocks }
}

/// Masks inline code spans, URLs and Markdown link targets inside one block.
fn mask_inline(masked: &mut [u8], block: Range<usize>) {
    let mut at = block.start;
    while at < block.end {
        let rest = &masked[at..block.end];
        let span = if rest[0] == b'`' {
            rest[1..].iter().position(|&b| b == b'`').map(|close| close + 2)
        } else if rest.starts_with(b"](") {
            rest.iter().position(|&b| b == b')').map(|close| close + 1)
        } else if rest.starts_with(b"http://") || rest.starts_with(b"https://") {
            Some(
                rest.iter()
                    .position(|&b| b.is_ascii_whitespace() || b == b')')
                    .unwrap_or(rest.len()),
            )
        } else {
            None
        };
        match span {
            Some(len) => {
                placeholder(masked, at..at + len);
                at += len;
            }
            None => at += 1,
        }
    }
}

const ABBREVIATIONS: [&str; 9] = ["e.g", "i.e", "etc", "vs", "cf", "mr", "mrs", "dr", "approx"];
const CLOSERS: [char; 6] = ['"', '\'', ')', ']', '\u{2019}', '\u{201d}'];

/// Splits one block of masked text into sentence ranges, trimmed of surrounding whitespace.
pub fn sentences(masked: &str, block: Range<usize>) -> Vec<Range<usize>> {
    let slice = &masked[block.clone()];
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = slice.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if !matches!(c, '.' | '!' | '?') || (c == '.' && abbreviation(&slice[start..at])) {
            continue;
        }
        let mut end = at + c.len_utf8();
        while let Some(&(next, closer)) = chars.peek().filter(|(_, c)| CLOSERS.contains(c)) {
            end = next + closer.len_utf8();
            chars.next();
        }
        if chars.peek().is_none_or(|(_, c)| c.is_whitespace()) {
            out.extend(trimmed(slice, start..end, block.start));
            start = end;
        }
    }
    out.extend(trimmed(slice, start..slice.len(), block.start));
    out
}

fn abbreviation(before: &str) -> bool {
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    let word = word.trim_start_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    ABBREVIATIONS.contains(&word.as_str())
}

fn trimmed(slice: &str, range: Range<usize>, base: usize) -> Option<Range<usize>> {
    let text = &slice[range.clone()];
    let left = text.len() - text.trim_start().len();
    let right = text.trim_end().len();
    (left < right).then(|| base + range.start + left..base + range.start + right)
}

/// The words in `range` of `text`: whitespace-separated tokens that hold a letter or digit,
/// trimmed of the punctuation around them.
pub fn words(text: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let slice = &text[range.clone()];
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in slice.char_indices().chain([(slice.len(), ' ')]) {
        match (c.is_whitespace(), start) {
            (true, Some(from)) => {
                out.extend(
                    word(slice, from..at).map(|w| range.start + w.start..range.start + w.end),
                );
                start = None;
            }
            (false, None) => start = Some(at),
            _ => {}
        }
    }
    out
}

fn word(slice: &str, range: Range<usize>) -> Option<Range<usize>> {
    let token = &slice[range.clone()];
    let left = token.find(char::is_alphanumeric)?;
    let (right, last) = token.char_indices().rev().find(|(_, c)| c.is_alphanumeric())?;
    Some(range.start + left..range.start + right + last.len_utf8())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_texts(text: &str, language: Language) -> Vec<String> {
        let prose = prose(text, language);
        prose.blocks.iter().map(|b| prose.masked[b.clone()].to_string()).collect()
    }

    #[test]
    fn test_blank_lines_and_list_items_separate_blocks() {
        let text = "One line\nstill one.\n\n- First item.\n- Second item.\n";
        assert_eq!(
            block_texts(text, Language::Markdown),
            ["One line\nstill one.", "First item.", "Second item."]
        );
    }

    #[test]
    fn test_code_fences_headings_and_tables_are_not_prose() {
        let text = "# Title\n\n```\nlet x = 1.\n```\n| a | b |\nText.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Text."]);
    }

    #[test]
    fn test_an_indented_code_block_is_not_prose() {
        let text = "Intro.\n\n    let x = 1. It is really fast.\n\n\tcargo test\n\nMore.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Intro.", "More."]);
        assert_eq!(block_texts("    code\nText.\n", Language::Markdown), ["Text."]);
    }

    #[test]
    fn test_an_indented_line_inside_a_paragraph_continues_it() {
        let text = "One line\n    still prose.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["One line\n    still prose."]);
    }

    #[test]
    fn test_an_indented_list_continuation_is_prose_but_deeper_code_is_not() {
        let text = "- Item one.\n\n    Still the item.\n\n      code inside the item\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Item one.", "Still the item."]);
    }

    #[test]
    fn test_a_fence_closes_only_on_its_own_marker_and_length() {
        let text = "```\ncode\n~~~\nstill code\n```\n````\n```\nin code\n````\nText.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Text."]);
    }

    #[test]
    fn test_a_fence_marker_inside_an_indented_code_block_opens_no_fence() {
        let text = "Intro.\n\n    ```\n\nText.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Intro.", "Text."]);
    }

    #[test]
    fn test_front_matter_is_not_prose() {
        let text = "---\ntitle: Notes\n---\nBody.\n";
        assert_eq!(block_texts(text, Language::Markdown), ["Body."]);
    }

    #[test]
    fn test_git_comments_are_skipped_and_the_scissors_line_ends_the_prose() {
        let text = "fix: a thing\n\nBody.\n# Please enter\n# ---- >8 ----\ndiff --git a b\n";
        assert_eq!(block_texts(text, Language::GitCommit), ["fix: a thing", "Body."]);
    }

    #[test]
    fn test_jj_comments_are_skipped_and_ignore_rest_ends_the_prose() {
        let text =
            "Body.\nJJ: Lines starting with \"JJ:\" are removed.\nJJ: ignore-rest\nraw diff\n";
        assert_eq!(block_texts(text, Language::JjDescription), ["Body."]);
    }

    #[test]
    fn test_a_hash_line_is_a_comment_in_git_but_prose_in_jj() {
        assert_eq!(block_texts("# heading\n", Language::GitCommit), Vec::<String>::new());
        assert_eq!(block_texts("# heading\n", Language::JjDescription), ["# heading"]);
    }

    #[test]
    fn test_inline_code_and_urls_become_one_placeholder_word() {
        let prose = prose("Run `cargo test --all` or see https://x.y/a.b now.", Language::Markdown);
        let expected = format!("Run x{} or see x{} now.", " ".repeat(17), " ".repeat(14));
        assert_eq!(prose.masked, expected);
        assert_eq!(words(&prose.masked, prose.blocks[0].clone()).len(), 6);
    }

    #[test]
    fn test_link_targets_are_masked() {
        let prose = prose("See [the docs](https://a.b/2026-12-09).", Language::Markdown);
        assert!(!prose.masked.contains("2026"));
    }

    #[test]
    fn test_masked_text_keeps_byte_offsets_for_multibyte_text() {
        let text = "Café `naïve` déjà vu.";
        let prose = prose(text, Language::Markdown);
        assert_eq!(prose.masked.len(), text.len());
        let found: Vec<&str> = words(&prose.masked, prose.blocks[0].clone())
            .iter()
            .map(|w| &text[w.clone()])
            .collect();
        assert_eq!(found, ["Café", "`", "déjà", "vu"]);
    }

    #[test]
    fn test_sentences_split_on_terminal_punctuation_but_not_abbreviations() {
        let text = "First one, e.g. this. Second? \"Third.\" Fourth";
        let split: Vec<&str> =
            sentences(text, 0..text.len()).iter().map(|s| &text[s.clone()]).collect();
        assert_eq!(split, ["First one, e.g. this.", "Second?", "\"Third.\"", "Fourth"]);
    }

    #[test]
    fn test_a_period_inside_a_token_does_not_end_a_sentence() {
        let text = "Version 1.2 ships today.";
        assert_eq!(sentences(text, 0..text.len()).len(), 1);
    }

    #[test]
    fn test_empty_and_whitespace_input_has_no_blocks_or_sentences() {
        assert_eq!(prose("", Language::Markdown).blocks, Vec::<Range<usize>>::new());
        assert_eq!(prose("  \n\n", Language::Markdown).blocks, Vec::<Range<usize>>::new());
        assert_eq!(sentences("   ", 0..3), Vec::<Range<usize>>::new());
    }

    #[test]
    fn test_words_trim_surrounding_punctuation_and_drop_bare_punctuation() {
        let text = "(hello), -- world's end.";
        let found: Vec<&str> =
            words(text, 0..text.len()).iter().map(|w| &text[w.clone()]).collect();
        assert_eq!(found, ["hello", "world's", "end"]);
    }
}
