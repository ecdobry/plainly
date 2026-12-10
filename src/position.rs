//! Converts byte offsets into LSP positions in the encoding the client negotiated.

use std::ops::Range;

use lsp_types::{InitializeParams, Position, PositionEncodingKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

impl Encoding {
    /// Picks UTF-8 when the client offers it. UTF-16 is the fallback every client supports.
    pub fn negotiate(params: &InitializeParams) -> Self {
        let offered =
            params.capabilities.general.as_ref().and_then(|g| g.position_encodings.as_ref());
        if offered.is_some_and(|kinds| kinds.contains(&PositionEncodingKind::UTF8)) {
            Self::Utf8
        } else {
            Self::Utf16
        }
    }

    pub fn kind(self) -> PositionEncodingKind {
        match self {
            Self::Utf8 => PositionEncodingKind::UTF8,
            Self::Utf16 => PositionEncodingKind::UTF16,
        }
    }
}

pub struct LineIndex<'a> {
    text: &'a str,
    starts: Vec<usize>,
    encoding: Encoding,
}

impl<'a> LineIndex<'a> {
    pub fn new(text: &'a str, encoding: Encoding) -> Self {
        let starts =
            std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1)).collect();
        Self { text, starts, encoding }
    }

    /// The position of a byte offset, which must fall on a character boundary.
    pub fn position(&self, offset: usize) -> Position {
        let line = self.starts.partition_point(|&start| start <= offset) - 1;
        let before = &self.text[self.starts[line]..offset];
        let character = match self.encoding {
            Encoding::Utf8 => before.len(),
            Encoding::Utf16 => before.encode_utf16().count(),
        };
        Position::new(to_u32(line), to_u32(character))
    }

    pub fn range(&self, range: Range<usize>) -> lsp_types::Range {
        lsp_types::Range::new(self.position(range.start), self.position(range.end))
    }
}

/// LSP positions are `u32`. Only a document over 4 GiB can exceed that, and no editor sends
/// one, so clamping never moves a real position.
fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_offsets_map_to_lines_and_columns() {
        let index = LineIndex::new("ab\ncd\n", Encoding::Utf8);
        assert_eq!(index.position(0), Position::new(0, 0));
        assert_eq!(index.position(2), Position::new(0, 2));
        assert_eq!(index.position(3), Position::new(1, 0));
        assert_eq!(index.position(6), Position::new(2, 0));
    }

    #[test]
    fn test_columns_count_in_the_negotiated_encoding() {
        let text = "é😀x";
        let at_x = text.find('x').unwrap();
        assert_eq!(LineIndex::new(text, Encoding::Utf8).position(at_x), Position::new(0, 6));
        assert_eq!(LineIndex::new(text, Encoding::Utf16).position(at_x), Position::new(0, 3));
    }

    #[test]
    fn test_utf8_is_chosen_only_when_offered() {
        let mut params = InitializeParams::default();
        assert_eq!(Encoding::negotiate(&params), Encoding::Utf16);
        params.capabilities.general = Some(lsp_types::GeneralClientCapabilities {
            position_encodings: Some(vec![PositionEncodingKind::UTF16, PositionEncodingKind::UTF8]),
            ..Default::default()
        });
        assert_eq!(Encoding::negotiate(&params), Encoding::Utf8);
    }
}
