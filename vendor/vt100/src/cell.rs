use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

// Ordinary glyphs stay inline. Extended emoji clusters share the existing
// bounded cell and wire budgets, including after reflow.
const INLINE_BYTES: usize = 15;
const CONTENT_BYTES: usize = 63;

#[derive(Clone, Debug)]
enum CellText {
    Inline([u8; INLINE_BYTES]),
    Extended(alloc::boxed::Box<[u8; CONTENT_BYTES]>),
}

impl CellText {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline(bytes) => bytes,
            Self::Extended(bytes) => bytes.as_slice(),
        }
    }

    fn write(&mut self, start: usize, text: &[u8]) {
        let end = start + text.len();
        if let Self::Inline(inline) = self {
            if end <= INLINE_BYTES {
                inline[start..end].copy_from_slice(text);
                return;
            }
            let mut extended = alloc::boxed::Box::new([0; CONTENT_BYTES]);
            extended[..start].copy_from_slice(&inline[..start]);
            *self = Self::Extended(extended);
        }
        if let Self::Extended(bytes) = self {
            bytes[start..end].copy_from_slice(text);
        }
    }
}

const IS_WIDE: u8 = 0b1000_0000;
const IS_WIDE_CONTINUATION: u8 = 0b0100_0000;
const LEN_BITS: u8 = 0b0011_1111;

/// Represents a single terminal cell.
#[derive(Clone, Debug)]
pub struct Cell {
    contents: CellText,
    len: u8,
    attrs: crate::attrs::Attrs,
}
const _: () = assert!(core::mem::size_of::<Cell>() == 32);

impl Eq for Cell {}

impl PartialEq<Self> for Cell {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        if self.attrs != other.attrs {
            return false;
        }
        let len = self.len();
        self.contents.bytes()[..len] == other.contents.bytes()[..len]
    }
}

impl Cell {
    pub(crate) const DEFAULT: Self = Self::new();

    pub(crate) const fn new() -> Self {
        Self {
            contents: CellText::Inline([0; INLINE_BYTES]),
            len: 0,
            attrs: crate::attrs::Attrs::new(),
        }
    }

    fn len(&self) -> usize {
        usize::from(self.len & LEN_BITS)
    }

    pub(crate) fn set(&mut self, c: char, a: crate::attrs::Attrs) {
        self.len = 0;
        self.append_char(0, c);
        // if we're setting a single character, we can just look at that one
        // character to determine the cell width
        self.set_wide(c.width().unwrap_or(1) > 1);
        self.attrs = a;
    }

    pub(crate) fn append(&mut self, c: char) {
        let len = self.len();
        if len + c.len_utf8() > CONTENT_BYTES {
            return;
        }
        if len == 0 {
            self.contents.write(0, b" ");
            self.len += 1;
        }

        // we already checked that we have space for another codepoint
        self.append_char(self.len(), c);
    }

    pub(crate) fn set_contents(&mut self, s: &str, a: crate::attrs::Attrs) {
        let mut chars = s.chars();
        let Some(c) = chars.next() else {
            return;
        };
        self.set(c, a);
        for c in chars {
            self.append(c);
        }
    }

    // Writes bytes representing c at start
    // Caller checks capacity before appending another scalar.
    fn append_char(&mut self, start: usize, c: char) {
        let mut encoded = [0; 4];
        self.contents
            .write(start, c.encode_utf8(&mut encoded).as_bytes());
        self.len += u8::try_from(c.len_utf8()).unwrap();
        // if we're appending characters, we have to account for emoji
        // presentation being requested, which can turn a base character that
        // is otherwise considered to be narrow into a wide character
        if c == '\u{FE0F}' {
            self.set_wide(self.contents().width() > 1);
        }
    }

    pub(crate) fn joins_emoji(&self, c: char) -> bool {
        let before = self.contents();
        if !(before.ends_with('\u{200d}')
            || matches!(c, '\u{1f3fb}'..='\u{1f3ff}'))
        {
            return false;
        }
        if before.width() != 2 {
            return false;
        }
        const VS16: char = '\u{fe0f}';
        let mut bytes = [0; CONTENT_BYTES + 4 + VS16.len_utf8()];
        bytes[..before.len()].copy_from_slice(before.as_bytes());
        let end =
            before.len() + c.encode_utf8(&mut bytes[before.len()..]).len();
        // Both pieces were encoded as UTF-8. unicode-width recognizes
        // presentation sequences but leaves unrelated neighbors separate.
        let joined = core::str::from_utf8(&bytes[..end]).unwrap();
        if joined.width() == 2 {
            return true;
        }
        // Text-default emoji components (e.g. the medical symbol in 👨‍⚕️)
        // can arrive in a separate read from VS16. Probe emoji presentation
        // before printing the component could wrap and archive the row.
        // Only store the selector if it actually arrives.
        if !before.ends_with('\u{200d}') || c.width() != Some(1) {
            return false;
        }
        let end = end + VS16.encode_utf8(&mut bytes[end..]).len();
        core::str::from_utf8(&bytes[..end]).unwrap().width() == 2
    }

    pub(crate) fn clear(&mut self, attrs: crate::attrs::Attrs) {
        self.len = 0;
        self.attrs = attrs;
    }

    /// Returns the text contents of the cell.
    ///
    /// A displayed glyph can contain combining marks and emoji sequences.
    // Since contents has been constructed by appending chars encoded as UTF-8 it will be valid UTF-8
    #[allow(clippy::missing_panics_doc)]
    #[must_use]
    pub fn contents(&self) -> &str {
        core::str::from_utf8(&self.contents.bytes()[..self.len()]).unwrap()
    }

    /// Returns whether the cell contains any text data.
    #[must_use]
    pub fn has_contents(&self) -> bool {
        self.len() > 0
    }

    /// Returns whether the text data in the cell represents a wide character.
    #[must_use]
    pub fn is_wide(&self) -> bool {
        self.len & IS_WIDE != 0
    }

    /// Returns whether the cell contains the second half of a wide character
    /// (in other words, whether the previous cell in the row contains a wide
    /// character)
    #[must_use]
    pub fn is_wide_continuation(&self) -> bool {
        self.len & IS_WIDE_CONTINUATION != 0
    }

    pub(crate) fn set_wide(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE;
        } else {
            self.len &= !IS_WIDE;
        }
    }

    pub(crate) fn set_wide_continuation(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE_CONTINUATION;
        } else {
            self.len &= !IS_WIDE_CONTINUATION;
        }
    }

    /// Returns the natural display width of the cell's leading character.
    ///
    /// This remains two for a wide Unicode character temporarily stored in
    /// one cell of a one-column terminal. Empty cells return one; combining
    /// marks do not change the width of their leading character.
    #[must_use]
    pub fn natural_width(&self) -> u16 {
        self.contents().width().clamp(1, 2) as u16
    }

    pub(crate) fn attrs(&self) -> &crate::attrs::Attrs {
        &self.attrs
    }

    /// Returns the foreground color of the cell.
    #[must_use]
    pub fn fgcolor(&self) -> crate::Color {
        self.attrs.fgcolor
    }

    /// Returns the background color of the cell.
    #[must_use]
    pub fn bgcolor(&self) -> crate::Color {
        self.attrs.bgcolor
    }

    /// Returns whether the cell should be rendered with the bold text
    /// attribute.
    #[must_use]
    pub fn bold(&self) -> bool {
        self.attrs.bold()
    }

    /// Returns whether the cell should be rendered with the dim text
    /// attribute.
    #[must_use]
    pub fn dim(&self) -> bool {
        self.attrs.dim()
    }

    /// Returns whether the cell should be rendered with the italic text
    /// attribute.
    #[must_use]
    pub fn italic(&self) -> bool {
        self.attrs.italic()
    }

    /// Returns whether the cell should be rendered with the underlined text
    /// attribute.
    #[must_use]
    pub fn underline(&self) -> bool {
        self.attrs.underline()
    }

    /// Returns whether the cell should be rendered with the inverse text
    /// attribute.
    #[must_use]
    pub fn inverse(&self) -> bool {
        self.attrs.inverse()
    }
}
