use crate::constants::{DEFAULT_TERMINAL_COLS, DEFAULT_TERMINAL_ROWS};
use crate::constants::{MAX_TERMINAL_CELLS, MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS};
use crate::pty::Pty;
use nix::sys::termios;
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::num::NonZeroU16;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

#[derive(Default)]
struct SessionCallbacks {
    window_title: Option<String>,
    window_title_stack: Vec<String>,
    pending_da1_queries: usize,
    pending_da2_queries: usize,
    kitty_keyboard_states: ScreenKittyKeyboardStates,
    focus_tracking: bool,
    synchronized_output: bool,
    synchronized_output_started: Option<Instant>,
    hyperlink_uri: Option<String>,
    passthrough_sequences: VecDeque<Vec<u8>>,
    passthrough_bytes: usize,
    canonical_events: Vec<u8>,
    terminal_responses: Vec<u8>,
}

#[derive(Default)]
struct KittyKeyboardState {
    flags: u32,
    stack: VecDeque<u32>,
}

#[derive(Default)]
struct ScreenKittyKeyboardStates {
    main: KittyKeyboardState,
    alternate: KittyKeyboardState,
}

#[derive(Serialize)]
pub struct SessionDump {
    schema_version: u8,
    session: String,
    screen: ScreenDump,
    tracked: TrackedStateDump,
    snapshot: BytesDump,
}

#[derive(Serialize)]
struct ScreenDump {
    size: SizeDump,
    cursor: CursorDump,
    scrollback: usize,
    modes: ScreenModesDump,
    active_attrs: CellAttrsDump,
    rows: Vec<RowDump>,
}

#[derive(Serialize)]
struct SizeDump {
    rows: u16,
    cols: u16,
}

#[derive(Serialize)]
struct CursorDump {
    row: u16,
    col: u16,
}

#[derive(Serialize)]
struct ScreenModesDump {
    alternate_screen: bool,
    application_keypad: bool,
    application_cursor: bool,
    hide_cursor: bool,
    bracketed_paste: bool,
    mouse_protocol_mode: String,
    mouse_protocol_encoding: String,
}

#[derive(Serialize)]
struct RowDump {
    row: u16,
    wrapped: bool,
    text: String,
    cells: Vec<CellDump>,
}

#[derive(Serialize)]
struct CellDump {
    col: u16,
    text: String,
    wide: bool,
    wide_continuation: bool,
    attrs: CellAttrsDump,
}

#[derive(Serialize, PartialEq, Eq)]
struct CellAttrsDump {
    fg: ColorDump,
    bg: ColorDump,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum ColorDump {
    Default,
    Index(u8),
    Rgb { r: u8, g: u8, b: u8 },
}

#[derive(Serialize)]
struct TrackedStateDump {
    window_title: Option<String>,
    window_title_stack: Vec<String>,
    pending_da1_queries: usize,
    pending_da2_queries: usize,
    cursor_shape: Option<u8>,
    kitty_keyboard: ScreenKittyKeyboardStatesDump,
    focus_tracking: bool,
    synchronized_output: bool,
    hyperlink_uri: Option<String>,
    passthrough_sequences: Vec<BytesDump>,
    passthrough_bytes: usize,
}

#[derive(Serialize)]
struct ScreenKittyKeyboardStatesDump {
    main: KittyKeyboardStateDump,
    alternate: KittyKeyboardStateDump,
}

#[derive(Serialize)]
struct KittyKeyboardStateDump {
    flags: u32,
    stack: Vec<u32>,
}

#[derive(Serialize)]
struct BytesDump {
    len: usize,
    escaped: String,
    hex: String,
}

impl SessionCallbacks {
    const MAX_PASSTHROUGH_SEQUENCES: usize = 256;
    const MAX_PASSTHROUGH_BYTES: usize = 16 * 1024;
    const MAX_CANONICAL_EVENT_BYTES: usize = 1024 * 1024;
    const MAX_TERMINAL_RESPONSE_BYTES: usize = 16 * 1024;
    // DEC private modes not fully reconstructed by `vt100::Screen::state_formatted()`.
    // Modes 1004 and 2026 are now tracked as explicit struct fields instead.
    const PASSTHROUGH_DEC_PRIVATE_MODES: [u16; 2] = [12, 69];

    fn default_da_params(params: &[&[u16]]) -> bool {
        params.is_empty()
            || (params.len() == 1
                && (params[0].is_empty() || (params[0].len() == 1 && params[0][0] == 0)))
    }

    fn first_param(params: &[&[u16]]) -> Option<u16> {
        params.first().and_then(|param| param.first()).copied()
    }

    fn first_param_u32(params: &[&[u16]]) -> Option<u32> {
        Self::first_param(params).map(u32::from)
    }

    fn param_u32(params: &[&[u16]], idx: usize) -> Option<u32> {
        params
            .get(idx)
            .and_then(|param| param.first())
            .copied()
            .map(u32::from)
    }

    fn kitty_keyboard_state_mut(&mut self, alternate_screen: bool) -> &mut KittyKeyboardState {
        if alternate_screen {
            &mut self.kitty_keyboard_states.alternate
        } else {
            &mut self.kitty_keyboard_states.main
        }
    }

    fn is_passthrough_private_mode(
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) -> bool {
        i1 == Some(b'?')
            && i2.is_none()
            && matches!(c, 'h' | 'l')
            && Self::first_param(params)
                .is_some_and(|mode| Self::PASSTHROUGH_DEC_PRIVATE_MODES.contains(&mode))
    }

    fn is_kitty_keyboard_protocol(i1: Option<u8>, i2: Option<u8>, c: char) -> bool {
        i2.is_none() && c == 'u' && matches!(i1, Some(b'>') | Some(b'=') | Some(b'<'))
    }

    fn is_passthrough_sgr_subparams(
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) -> bool {
        if i1.is_some() || i2.is_some() || c != 'm' {
            return false;
        }

        let Some(first) = params.first() else {
            return false;
        };

        matches!(first.first().copied(), Some(4) if first.len() > 1)
            || matches!(first.first().copied(), Some(58))
    }

    fn take_pending_da_queries(&mut self) -> (usize, usize) {
        let counts = (self.pending_da1_queries, self.pending_da2_queries);
        self.pending_da1_queries = 0;
        self.pending_da2_queries = 0;
        counts
    }

    fn push_canonical_event(&mut self, event: &[u8]) {
        if self.canonical_events.len().saturating_add(event.len())
            <= Self::MAX_CANONICAL_EVENT_BYTES
        {
            self.canonical_events.extend_from_slice(event);
        } else {
            log::warn!("Dropping terminal event exceeding the managed event budget");
        }
    }

    fn push_terminal_response(&mut self, response: &[u8]) {
        if self.terminal_responses.len().saturating_add(response.len())
            <= Self::MAX_TERMINAL_RESPONSE_BYTES
        {
            self.terminal_responses.extend_from_slice(response);
        } else {
            log::warn!("Dropping terminal response exceeding the reply budget");
        }
    }

    fn push_passthrough_sequence(&mut self, seq: Vec<u8>) {
        if seq.is_empty() {
            return;
        }

        let incoming_len = seq.len();
        self.passthrough_bytes += incoming_len;
        self.passthrough_sequences.push_back(seq);

        let mut dropped_sequences = 0usize;
        let mut dropped_bytes = 0usize;
        while self.passthrough_sequences.len() > Self::MAX_PASSTHROUGH_SEQUENCES
            || self.passthrough_bytes > Self::MAX_PASSTHROUGH_BYTES
        {
            let removed = self
                .passthrough_sequences
                .pop_front()
                .expect("passthrough sequence queue should not be empty");
            dropped_sequences += 1;
            dropped_bytes += removed.len();
            self.passthrough_bytes -= removed.len();
        }

        if dropped_sequences > 0 {
            log::warn!(
                "Dropped {} passthrough sequence(s) totaling {} bytes after enqueueing {} bytes; queue now holds {} sequence(s) / {} bytes (limits: {} sequence(s) / {} bytes)",
                dropped_sequences,
                dropped_bytes,
                incoming_len,
                self.passthrough_sequences.len(),
                self.passthrough_bytes,
                Self::MAX_PASSTHROUGH_SEQUENCES,
                Self::MAX_PASSTHROUGH_BYTES
            );
        }
    }

    fn snapshot_prefix(&self, alternate_screen: bool) -> Vec<u8> {
        let mut prefix = Vec::new();

        // Rebuild the window title stack so subsequent ESC[23;0t restores work
        // correctly after snapshot replay.
        for stacked_title in &self.window_title_stack {
            prefix.extend_from_slice(b"\x1b]2;");
            prefix.extend_from_slice(stacked_title.as_bytes());
            prefix.extend_from_slice(b"\x1b\\");
            prefix.extend_from_slice(b"\x1b[22;0t");
        }

        if let Some(title) = self.window_title.as_ref() {
            prefix.extend_from_slice(b"\x1b]2;");
            prefix.extend_from_slice(title.as_bytes());
            prefix.extend_from_slice(b"\x1b\\");
        }
        self.kitty_keyboard_states.main.append_snapshot(&mut prefix);
        if alternate_screen {
            prefix.extend_from_slice(b"\x1b[?1049h");
            self.kitty_keyboard_states
                .alternate
                .append_snapshot(&mut prefix);
        }
        if self.focus_tracking {
            prefix.extend_from_slice(b"\x1b[?1004h");
        }
        if self.synchronized_output {
            prefix.extend_from_slice(b"\x1b[?2026h");
        }
        if let Some(uri) = self.hyperlink_uri.as_ref() {
            prefix.extend_from_slice(b"\x1b]8;;");
            prefix.extend_from_slice(uri.as_bytes());
            prefix.extend_from_slice(b"\x1b\\");
        }

        prefix
    }

    /// Replay state needed for input and presentation without replaying raw
    /// passthrough commands (which can query, resize windows, or copy clipboard
    /// data every time an unrelated screen cell changes).
    fn append_canonical_tracked_state(&self, out: &mut Vec<u8>, screen: &vt100::Screen) {
        if let Some(title) = &self.window_title {
            out.extend_from_slice(b"\x1b]2;");
            out.extend_from_slice(title.as_bytes());
            out.extend_from_slice(b"\x1b\\");
        }
        let keyboard = if screen.alternate_screen() {
            &self.kitty_keyboard_states.alternate
        } else {
            &self.kitty_keyboard_states.main
        };
        KittyKeyboardState::push_set_mode(out, keyboard.flags);
        out.extend_from_slice(if self.focus_tracking {
            b"\x1b[?1004h"
        } else {
            b"\x1b[?1004l"
        });
        if let Some(blink) = self
            .passthrough_sequences
            .iter()
            .rev()
            .find(|seq| seq.as_slice() == b"\x1b[?12h" || seq.as_slice() == b"\x1b[?12l")
        {
            out.extend_from_slice(blink);
        }
        out.extend_from_slice(format!("\x1b[{} q", cursor_shape(screen)).as_bytes());
    }

    fn passthrough_sequences_formatted(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.passthrough_bytes);
        for seq in &self.passthrough_sequences {
            bytes.extend_from_slice(seq);
        }
        bytes
    }

    fn format_unhandled_escape(i1: Option<u8>, i2: Option<u8>, b: u8) -> Vec<u8> {
        let mut seq = vec![0x1b];
        if let Some(i1) = i1 {
            seq.push(i1);
        }
        if let Some(i2) = i2 {
            seq.push(i2);
        }
        seq.push(b);
        seq
    }

    fn format_unhandled_csi(i1: Option<u8>, i2: Option<u8>, params: &[&[u16]], c: char) -> Vec<u8> {
        let mut seq = vec![0x1b, b'['];
        // Private/prefix bytes (0x3C-0x3F: <, =, >, ?) are collected before
        // numerical parameters in the CSI entry state, so they must be emitted
        // before params.
        if let Some(i) = i1 {
            if i >= 0x3C {
                seq.push(i);
            }
        }
        for (idx, param) in params.iter().enumerate() {
            if idx > 0 {
                seq.push(b';');
            }
            for (sub_idx, value) in param.iter().enumerate() {
                if sub_idx > 0 {
                    seq.push(b':');
                }
                seq.extend_from_slice(value.to_string().as_bytes());
            }
        }
        // True intermediate bytes (0x20-0x2F, e.g. SP in DECSCUSR ESC[Ps SP q)
        // are collected after numerical parameters, so they must be emitted
        // after params.
        if let Some(i) = i1 {
            if i < 0x3C {
                seq.push(i);
            }
        }
        if let Some(i2) = i2 {
            seq.push(i2);
        }
        seq.push(c as u8);
        seq
    }

    fn format_unhandled_osc(params: &[&[u8]]) -> Vec<u8> {
        let mut seq = vec![0x1b, b']'];
        for (idx, param) in params.iter().enumerate() {
            if idx > 0 {
                seq.push(b';');
            }
            seq.extend_from_slice(param);
        }
        seq.extend_from_slice(b"\x1b\\");
        seq
    }

    fn is_passthrough_osc(params: &[&[u8]]) -> bool {
        // OSC queries like `OSC 10 ; ? ST`, `OSC 11 ; ? ST`, or
        // `OSC 4 ; index ; ? ST` ask the attached terminal for runtime
        // information. Replaying them from a snapshot would trigger a fresh
        // query against the client terminal, and its reply can then be
        // forwarded into the PTY as if it were user input.
        params.last().is_none_or(|param| *param != b"?")
    }

    fn format_clipboard_copy(screen: &[u8], data: &[u8]) -> Vec<u8> {
        let mut seq = Vec::with_capacity(8 + screen.len() + data.len());
        seq.extend_from_slice(b"\x1b]52;");
        seq.extend_from_slice(screen);
        seq.push(b';');
        seq.extend_from_slice(data);
        seq.extend_from_slice(b"\x1b\\");
        seq
    }

    fn format_bytes_hex(bytes: &[u8]) -> String {
        let mut formatted = String::with_capacity(bytes.len().saturating_mul(3));
        for (idx, byte) in bytes.iter().enumerate() {
            if idx > 0 {
                formatted.push(' ');
            }
            let _ = write!(&mut formatted, "{:02x}", byte);
        }
        formatted
    }

    fn update_private_mode_state(&mut self, params: &[&[u16]], c: char) -> bool {
        if !matches!(c, 'h' | 'l') {
            return false;
        }

        match Self::first_param(params) {
            Some(1004) => {
                self.focus_tracking = c == 'h';
                true
            }
            Some(2026) => {
                self.synchronized_output = c == 'h';
                self.synchronized_output_started = if c == 'h' {
                    self.synchronized_output_started
                        .or_else(|| Some(Instant::now()))
                } else {
                    None
                };
                true
            }
            _ => false,
        }
    }

    fn update_kitty_keyboard_state(
        &mut self,
        alternate_screen: bool,
        i1: Option<u8>,
        params: &[&[u16]],
    ) -> bool {
        let state = self.kitty_keyboard_state_mut(alternate_screen);
        match i1 {
            Some(b'=') => {
                let flags = Self::first_param_u32(params).unwrap_or(0);
                let mode = Self::param_u32(params, 1).unwrap_or(1);
                match mode {
                    1 => state.flags = flags,
                    2 => state.flags |= flags,
                    3 => state.flags &= !flags,
                    _ => return false,
                }
                true
            }
            Some(b'>') => {
                state.push_current();
                state.flags = Self::first_param_u32(params).unwrap_or(0);
                true
            }
            Some(b'<') => {
                let count = match Self::first_param_u32(params) {
                    Some(0) | None => 1,
                    Some(count) => count,
                };
                for _ in 0..count {
                    match state.stack.pop_back() {
                        Some(flags) => state.flags = flags,
                        None => {
                            state.flags = 0;
                            break;
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn update_hyperlink_state(&mut self, params: &[&[u8]]) -> bool {
        if params.first() != Some(&b"8".as_slice()) || params.len() < 3 {
            return false;
        }

        if params[2].is_empty() {
            self.hyperlink_uri = None;
        } else {
            self.hyperlink_uri = Some(String::from_utf8_lossy(params[2]).into_owned());
        }
        true
    }

    fn dump(&self, screen: &vt100::Screen) -> TrackedStateDump {
        TrackedStateDump {
            window_title: self.window_title.clone(),
            window_title_stack: self.window_title_stack.clone(),
            pending_da1_queries: self.pending_da1_queries,
            pending_da2_queries: self.pending_da2_queries,
            cursor_shape: Some(cursor_shape(screen)),
            kitty_keyboard: ScreenKittyKeyboardStatesDump {
                main: self.kitty_keyboard_states.main.dump(),
                alternate: self.kitty_keyboard_states.alternate.dump(),
            },
            focus_tracking: self.focus_tracking,
            synchronized_output: self.synchronized_output,
            hyperlink_uri: self.hyperlink_uri.clone(),
            passthrough_sequences: self
                .passthrough_sequences
                .iter()
                .map(|seq| BytesDump::new(seq))
                .collect(),
            passthrough_bytes: self.passthrough_bytes,
        }
    }
}

impl KittyKeyboardState {
    fn dump(&self) -> KittyKeyboardStateDump {
        KittyKeyboardStateDump {
            flags: self.flags,
            stack: self.stack.iter().copied().collect(),
        }
    }
}

impl BytesDump {
    fn new(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len(),
            escaped: escape_bytes(bytes),
            hex: format_bytes_hex(bytes),
        }
    }
}

impl ColorDump {
    fn new(color: vt100::Color) -> Self {
        match color {
            vt100::Color::Default => Self::Default,
            vt100::Color::Idx(idx) => Self::Index(idx),
            vt100::Color::Rgb(r, g, b) => Self::Rgb { r, g, b },
        }
    }
}

impl CellAttrsDump {
    fn from_cell(cell: &vt100::Cell) -> Self {
        Self {
            fg: ColorDump::new(cell.fgcolor()),
            bg: ColorDump::new(cell.bgcolor()),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    fn from_screen(screen: &vt100::Screen) -> Self {
        Self {
            fg: ColorDump::new(screen.fgcolor()),
            bg: ColorDump::new(screen.bgcolor()),
            bold: screen.bold(),
            dim: screen.dim(),
            italic: screen.italic(),
            underline: screen.underline(),
            inverse: screen.inverse(),
        }
    }
}

impl Default for CellAttrsDump {
    fn default() -> Self {
        Self {
            fg: ColorDump::Default,
            bg: ColorDump::Default,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
        }
    }
}

fn escape_bytes(bytes: &[u8]) -> String {
    let mut escaped = String::new();
    for &byte in bytes {
        match byte {
            b'\x1b' => escaped.push_str("\\e"),
            b'\n' => escaped.push_str("\\n"),
            b'\r' => escaped.push_str("\\r"),
            b'\t' => escaped.push_str("\\t"),
            b'\\' => escaped.push_str("\\\\"),
            b'"' => escaped.push_str("\\\""),
            0x20..=0x7e => escaped.push(byte as char),
            _ => {
                let _ = write!(&mut escaped, "\\x{byte:02x}");
            }
        }
    }
    escaped
}

fn format_bytes_hex(bytes: &[u8]) -> String {
    let mut formatted = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(&mut formatted, "{byte:02x}");
    }
    formatted
}

fn dump_screen(screen: &vt100::Screen) -> ScreenDump {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let (cursor_row, cursor_col) = screen.cursor_position();
    let default_attrs = CellAttrsDump::default();
    let text_rows: Vec<String> = screen.rows(0, cols).collect();
    let mut rows_dump = Vec::with_capacity(usize::from(rows));

    for row in 0..rows {
        let mut cells = Vec::new();
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let attrs = CellAttrsDump::from_cell(cell);
            if !cell.has_contents()
                && !cell.is_wide()
                && !cell.is_wide_continuation()
                && attrs == default_attrs
            {
                continue;
            }
            cells.push(CellDump {
                col,
                text: cell.contents().to_string(),
                wide: cell.is_wide(),
                wide_continuation: cell.is_wide_continuation(),
                attrs,
            });
        }

        rows_dump.push(RowDump {
            row,
            wrapped: screen.row_wrapped(row),
            text: text_rows.get(usize::from(row)).cloned().unwrap_or_default(),
            cells,
        });
    }

    ScreenDump {
        size: SizeDump { rows, cols },
        cursor: CursorDump {
            row: cursor_row,
            col: cursor_col,
        },
        scrollback: screen.scrollback(),
        modes: ScreenModesDump {
            alternate_screen: screen.alternate_screen(),
            application_keypad: screen.application_keypad(),
            application_cursor: screen.application_cursor(),
            hide_cursor: screen.hide_cursor(),
            bracketed_paste: screen.bracketed_paste(),
            mouse_protocol_mode: format!("{:?}", screen.mouse_protocol_mode()),
            mouse_protocol_encoding: format!("{:?}", screen.mouse_protocol_encoding()),
        },
        active_attrs: CellAttrsDump::from_screen(screen),
        rows: rows_dump,
    }
}

fn cursor_shape(screen: &vt100::Screen) -> u8 {
    match screen.cursor_style() {
        vt100::CursorStyle::Default => 0,
        vt100::CursorStyle::BlinkBlock => 1,
        vt100::CursorStyle::SteadyBlock => 2,
        vt100::CursorStyle::BlinkUnderline => 3,
        vt100::CursorStyle::SteadyUnderline => 4,
        vt100::CursorStyle::BlinkVerticalBar => 5,
        vt100::CursorStyle::SteadyVerticalBar => 6,
    }
}

fn build_snapshot(screen: &vt100::Screen, callbacks: &SessionCallbacks) -> Vec<u8> {
    let passthrough = callbacks.passthrough_sequences_formatted();
    let mut snapshot = screen.state_formatted().into_bytes();
    let mut prefix = callbacks.snapshot_prefix(screen.alternate_screen());
    if !prefix.is_empty() {
        prefix.append(&mut snapshot);
        snapshot = prefix;
    }

    // Passthrough sequences and the upstream cursor style must come after
    // state_formatted() so they are not overwritten by cursor-positioning
    // sequences that state_formatted() emits at the end.
    if !passthrough.is_empty() {
        snapshot.extend_from_slice(&passthrough);
    }
    snapshot.extend_from_slice(format!("\x1b[{} q", cursor_shape(screen)).as_bytes());
    snapshot
}

fn build_snapshot_text(screen: &vt100::Screen) -> String {
    let cols = screen.size().1.get();
    screen.rows(0, cols).collect::<Vec<_>>().join("\n")
}

/// Desired SGR (Select Graphic Rendition) state for a terminal cell.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct SgrState {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl SgrState {
    fn from_cell(cell: &vt100::Cell) -> Self {
        Self {
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }
}

fn push_sgr_diff(out: &mut String, from: &SgrState, to: &SgrState) {
    if from == to {
        return;
    }
    if to == &SgrState::default() {
        out.push_str("\x1b[0m");
        return;
    }

    let mut params: Vec<String> = Vec::new();

    let push_color = |params: &mut Vec<String>, color: vt100::Color, prefix: u8| match color {
        vt100::Color::Default => {}
        vt100::Color::Idx(n) if n < 8 => params.push((prefix + n).to_string()),
        vt100::Color::Idx(n) if n < 16 => {
            params.push((prefix + 60 + (n - 8)).to_string());
        }
        vt100::Color::Idx(n) => {
            params.push(format!("{};5;{n}", prefix + 8));
        }
        vt100::Color::Rgb(r, g, b) => {
            params.push(format!("{};2;{r};{g};{b}", prefix + 8));
        }
    };

    if to.fg != from.fg {
        match to.fg {
            vt100::Color::Default => params.push("39".into()),
            _ => push_color(&mut params, to.fg, 30),
        }
    }
    if to.bg != from.bg {
        match to.bg {
            vt100::Color::Default => params.push("49".into()),
            _ => push_color(&mut params, to.bg, 40),
        }
    }
    if to.bold != from.bold || to.dim != from.dim {
        // SGR 22 clears both bold and dim, so reset before enabling either.
        if from.bold || from.dim {
            params.push("22".into());
        }
        if to.bold {
            params.push("1".into());
        }
        if to.dim {
            params.push("2".into());
        }
    }
    if to.italic != from.italic {
        params.push(if to.italic { "3".into() } else { "23".into() });
    }
    if to.underline != from.underline {
        params.push(if to.underline {
            "4".into()
        } else {
            "24".into()
        });
    }
    if to.inverse != from.inverse {
        params.push(if to.inverse { "7".into() } else { "27".into() });
    }

    out.push_str("\x1b[");
    out.push_str(&params.join(";"));
    out.push('m');
}

/// Render the visible screen as text rows with SGR escape sequences, so the
/// output carries the same colors/attributes a real terminal would show.
/// Each row is a complete sequence stream starting from the reset state;
/// trailing blank cells are trimmed like `build_snapshot_text`.
fn build_snapshot_ansi(screen: &vt100::Screen) -> String {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut out = String::new();

    for row in 0..rows {
        if row > 0 {
            out.push('\n');
        }
        let mut prev_col: u16 = 0;
        let mut prev_was_wide = false;
        let mut current = SgrState::default();

        for col in 0..cols {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            prev_was_wide = cell.is_wide();

            let has_contents = cell.has_contents();
            let state = SgrState::from_cell(cell);
            if !has_contents && state == SgrState::default() {
                continue;
            }

            // Pad to this cell's column with default-styled spaces.
            if col > prev_col {
                push_sgr_diff(&mut out, &current, &SgrState::default());
                current = SgrState::default();
            }
            for _ in 0..(col.saturating_sub(prev_col)) {
                out.push(' ');
            }

            push_sgr_diff(&mut out, &current, &state);
            current = state;

            if has_contents {
                out.push_str(cell.contents());
            } else {
                out.push(' ');
            }
            prev_col = col + if cell.is_wide() { 2 } else { 1 };
        }

        if current != SgrState::default() {
            out.push_str("\x1b[0m");
        }
    }

    out
}

/// Paint one canonical row without allowing a client's different width to
/// rewrap it. The caller has positioned the cursor and cleared the row.
fn push_view_row(out: &mut String, screen: &vt100::Screen, row: u16, cols: u16) {
    let mut current = SgrState::default();
    let mut next_col = 0;
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() || (cell.is_wide() && col + 1 >= cols) {
            continue;
        }
        let state = SgrState::from_cell(cell);
        if !cell.has_contents() && state == SgrState::default() {
            continue;
        }
        if col > next_col {
            push_sgr_diff(out, &current, &SgrState::default());
            current = SgrState::default();
            for _ in next_col..col {
                out.push(' ');
            }
        }
        push_sgr_diff(out, &current, &state);
        current = state;
        if cell.has_contents() {
            if cell.natural_width() > 1 && !cell.is_wide() {
                // A two-cell glyph retained through canonical width 1 must
                // not spill into a passive viewer's otherwise blank padding.
                out.push('\u{fffd}');
            } else {
                out.push_str(cell.contents());
            }
        } else {
            out.push(' ');
        }
        next_col = col + if cell.is_wide() { 2 } else { 1 };
    }
    out.push_str("\x1b[0m");
}

/// Keep the newest complete visual rows that fit on the wire. This is a
/// display-only budget: canonical history remains available for later wider
/// views and text queries. Walk newest-first so even a very narrow reflow
/// with millions of rows cannot allocate an oversized VIEW before checking.
fn push_view_history(
    out: &mut String,
    screen: &mut vt100::Screen,
    cols: u16,
    max_lines: usize,
    max_bytes: usize,
) {
    screen.set_scrollback(usize::MAX);
    let total = screen.scrollback().min(max_lines);
    let mut history = Vec::new();
    let mut bytes = 0usize;
    for offset in 1..=total {
        screen.set_scrollback(offset);
        let mut row = String::from("\x1b[1;1H\x1b[2K");
        push_view_row(&mut row, screen, 0, cols);
        // Scroll the entire native screen so row one enters scrollback.
        // The native PTY can already have resized while this frame is in
        // flight; a line feed at the old bottom would silently do nothing.
        row.push_str("\x1b[S");
        if row.len() > max_bytes.saturating_sub(bytes) {
            break;
        }
        bytes += row.len();
        history.push(row);
    }
    screen.set_scrollback(0);
    out.reserve(bytes);
    for row in history.into_iter().rev() {
        out.push_str(&row);
    }
}

/// Last queued canonical view for one managed client. Invalidated whenever
/// queued predecessors can be discarded or the native screen needs recovery.
#[derive(Default)]
pub(crate) struct CanonicalViewCache {
    geometry: (u16, u16, u16, u16),
    alternate: bool,
    rows: Vec<String>,
    state: Vec<u8>,
}

// Retain the pre-incremental renderer as an independent regression/performance
// oracle. Production only uses build_cached_canonical_view below.
#[cfg(test)]
/// Reconstruct a client-sized view of the daemon screen. History is pushed
/// into the native terminal one physical row at a time; live rows use CUP,
/// never LF or implicit autowrap, so passive viewers cannot create history.
fn build_canonical_view(
    screen: &mut vt100::Screen,
    view_cols: u16,
    view_rows: u16,
    previous_alternate: Option<bool>,
    history_lines: usize,
) -> Vec<u8> {
    let alternate = screen.alternate_screen();
    let mut out = String::from("\x1b[?2026h");
    // None means queued views were replaced or this is a fresh attachment.
    // Establish the screen explicitly because a discarded frame might have
    // contained an alternate-screen transition that never reached the client.
    match previous_alternate {
        None => {
            out.push_str("\x1b[?1049l");
            if alternate {
                out.push_str("\x1b[?1049h");
            }
        }
        Some(previous) if previous != alternate => {
            out.push_str(if alternate {
                "\x1b[?1049h"
            } else {
                "\x1b[?1049l"
            });
        }
        Some(_) => {}
    }
    // Keep rendering independent of any application margins/origin modes.
    out.push_str("\x1b[?25l\x1b[?6l\x1b[?69l\x1b[r\x1b[?7l\x1b[0m\x1b]8;;\x1b\\");
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let cols = cols.min(view_cols);
    if !alternate && history_lines > 0 {
        // The bounded 65,536-cell screen needs < 8 MiB even with per-cell
        // RGB/attribute changes and the maximum combining-character bytes.
        const HISTORY_BYTE_BUDGET: usize = pterm_proto::MAX_SERVER_PAYLOAD - 8 * 1024 * 1024;
        push_view_history(&mut out, screen, cols, history_lines, HISTORY_BYTE_BUDGET);
    }
    // Neovim sizes its terminal renderer to the largest window showing the
    // buffer, but a shorter active window follows the bottom of that buffer.
    // Bottom-align the canonical screen so that window sees every live row,
    // leaving blank padding above it in taller passive windows. A physically
    // smaller viewer retains the top-left crop; it never reflows the screen.
    let row_offset = view_rows.saturating_sub(rows);
    out.push_str("\x1b[2J");
    for row in 0..rows.min(view_rows) {
        let _ = write!(out, "\x1b[{};1H\x1b[2K", row_offset + row + 1);
        push_view_row(&mut out, screen, row, cols);
    }
    // input_mode_formatted assumes defaults for mouse modes. Reset them
    // first so disabling/changing a previously active mode works too.
    out.push_str("\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(screen.input_mode_formatted().as_bytes());
    // The renderer may be much taller than the application. Use SGR on this
    // transport so its padded coordinates cannot overflow legacy X10 bytes.
    // The daemon translates/re-encodes mouse reports for the application's
    // original encoding; this does not enable mouse tracking by itself.
    bytes.extend_from_slice(b"\x1b[?1005l\x1b[?1006h");
    bytes.extend_from_slice(screen.attributes_formatted().as_bytes());
    // cursor_state_formatted can repaint a cell to recreate pending wrap.
    // A view cursor must only position, and must stay inside its viewport.
    let (cursor_row, cursor_col) = screen.physical_cursor_position();
    let cursor_visible = !screen.hide_cursor() && cursor_row < view_rows && cursor_col < view_cols;
    bytes.extend_from_slice(
        format!(
            "\x1b[{};{}H{}",
            row_offset + cursor_row.min(rows - 1).min(view_rows - 1) + 1,
            cursor_col.min(view_cols - 1) + 1,
            if cursor_visible {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            }
        )
        .as_bytes(),
    );
    bytes
}

fn build_cached_canonical_view(
    screen: &mut vt100::Screen,
    view_cols: u16,
    view_rows: u16,
    previous_alternate: Option<bool>,
    history_lines: usize,
    cache: &mut Option<CanonicalViewCache>,
    tracked_state: &[u8],
) -> Vec<u8> {
    let alternate = screen.alternate_screen();
    let mut out = String::from("\x1b[?2026h");
    // None means queued views were replaced or this is a fresh attachment.
    // Establish the screen explicitly because a discarded frame might have
    // contained an alternate-screen transition that never reached the client.
    match previous_alternate {
        None => {
            out.push_str("\x1b[?1049l");
            if alternate {
                out.push_str("\x1b[?1049h");
            }
        }
        Some(previous) if previous != alternate => {
            out.push_str(if alternate {
                "\x1b[?1049h"
            } else {
                "\x1b[?1049l"
            });
        }
        Some(_) => {}
    }
    // Keep rendering independent of any application margins/origin modes.
    out.push_str("\x1b[?25l\x1b[?6l\x1b[?69l\x1b[r\x1b[?7l\x1b[0m\x1b]8;;\x1b\\");
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let geometry = (view_cols, view_rows, cols, rows);
    let full_repaint = previous_alternate != Some(alternate)
        || cache.as_ref().is_none_or(|previous| {
            previous.geometry != geometry || previous.alternate != alternate
        });
    let cols = cols.min(view_cols);
    let append_history = !alternate && history_lines > 0 && !full_repaint;
    if !alternate && history_lines > 0 {
        // Neovim archives any full-width scroll starting at physical row one.
        // Limit ordinary appends to two rows so unrelated live rows stay put.
        if append_history {
            out.push_str("\x1b[1;2r");
        }
        // The bounded 65,536-cell screen needs < 8 MiB even with per-cell
        // RGB/attribute changes and the maximum combining-character bytes.
        const HISTORY_BYTE_BUDGET: usize = pterm_proto::MAX_SERVER_PAYLOAD - 8 * 1024 * 1024;
        push_view_history(&mut out, screen, cols, history_lines, HISTORY_BYTE_BUDGET);
    }
    // Neovim sizes its terminal renderer to the largest window showing the
    // buffer, but a shorter active window follows the bottom of that buffer.
    // Bottom-align the canonical screen so that window sees every live row,
    // leaving blank padding above it in taller passive windows. A physically
    // smaller viewer retains the top-left crop; it never reflows the screen.
    let row_offset = view_rows.saturating_sub(rows);
    if full_repaint {
        out.push_str("\x1b[2J");
    }
    if append_history {
        out.push_str("\x1b[r");
        for row in 1..=row_offset.min(2) {
            let _ = write!(out, "\x1b[{row};1H\x1b[2K");
        }
    }
    let mut rendered_rows = Vec::with_capacity(usize::from(rows.min(view_rows)));
    let mut painted = full_repaint || append_history;
    for row in 0..rows.min(view_rows) {
        let mut rendered = String::new();
        push_view_row(&mut rendered, screen, row, cols);
        if full_repaint
            || (append_history && row_offset + row < 2)
            || cache
                .as_ref()
                .and_then(|previous| previous.rows.get(usize::from(row)))
                != Some(&rendered)
        {
            let _ = write!(out, "\x1b[{};1H\x1b[2K", row_offset + row + 1);
            out.push_str(&rendered);
            painted = true;
        }
        rendered_rows.push(rendered);
    }
    let paint = out.into_bytes();
    let mut out = String::new();
    // input_mode_formatted assumes defaults for mouse modes. Reset them
    // first so disabling/changing a previously active mode works too.
    out.push_str("\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(screen.input_mode_formatted().as_bytes());
    // The renderer may be much taller than the application. Use SGR on this
    // transport so its padded coordinates cannot overflow legacy X10 bytes.
    // The daemon translates/re-encodes mouse reports for the application's
    // original encoding; this does not enable mouse tracking by itself.
    bytes.extend_from_slice(b"\x1b[?1005l\x1b[?1006h");
    bytes.extend_from_slice(screen.attributes_formatted().as_bytes());
    // cursor_state_formatted can repaint a cell to recreate pending wrap.
    // A view cursor must only position, and must stay inside its viewport.
    let (cursor_row, cursor_col) = screen.physical_cursor_position();
    let cursor_visible = !screen.hide_cursor() && cursor_row < view_rows && cursor_col < view_cols;
    bytes.extend_from_slice(
        format!(
            "\x1b[{};{}H{}",
            row_offset + cursor_row.min(rows - 1).min(view_rows - 1) + 1,
            cursor_col.min(view_cols - 1) + 1,
            if cursor_visible {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            }
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(tracked_state);
    let unchanged = !painted
        && cache
            .as_ref()
            .is_some_and(|previous| previous.state == bytes);
    *cache = Some(CanonicalViewCache {
        geometry,
        alternate,
        rows: rendered_rows,
        state: bytes.clone(),
    });
    if unchanged {
        return Vec::new();
    }
    // Cursor/mode-only changes must not visit each row or toggle cursor
    // visibility off and on through the paint preamble.
    let mut frame = if painted {
        paint
    } else {
        b"\x1b[?2026h".to_vec()
    };
    frame.extend_from_slice(&bytes);
    frame
}

/// Render the scrollback history (everything above the live screen) as a raw
/// escape-sequence stream suitable for sequential replay into a terminal.
///
/// Pages through the scrollback by moving the visible window from the oldest
/// offset toward the live screen, emitting each history line once. Rows that
/// wrap are emitted without a trailing `\r\n` so a long wrapped line is
/// re-joined into a single logical line on the client. Ends with one
/// viewport's worth of `\r\n` padding so the replayed history is pushed above
/// the region the following STATE_SYNC redraw overwrites.
///
/// Leaves the screen's scrollback offset at 0 (the daemon always operates on
/// the live screen). Returns an empty Vec while the alternate screen is
/// active: vt100's scrollback belongs to the main screen, and replaying it
/// under an altscreen application would corrupt the display.
fn build_history(screen: &mut vt100::Screen, max_lines: usize) -> Vec<u8> {
    if screen.alternate_screen() {
        return Vec::new();
    }
    let rows = screen.size().0.get();

    screen.set_scrollback(usize::MAX);
    let total = screen.scrollback();
    if total == 0 {
        screen.set_scrollback(0);
        return Vec::new();
    }

    let mut out = Vec::new();
    // Skip the oldest lines when a replay limit is set.
    let mut emitted = total.saturating_sub(max_lines);
    while emitted < total {
        // Window starts at history line `emitted`; never emit past `total`,
        // where the live screen begins (STATE_SYNC covers it).
        screen.set_scrollback(total - emitted);
        let take = usize::from(rows).min(total - emitted);
        // Scrollback rows retain their original width after a resize.
        // Read the entire stored row, including columns outside the current viewport.
        for (i, row) in screen.rows_formatted(0, u16::MAX).take(take).enumerate() {
            out.extend_from_slice(row.as_bytes());
            out.extend_from_slice(b"\x1b[0m");
            if !screen.row_wrapped(i as u16) {
                out.extend_from_slice(b"\r\n");
            }
        }
        emitted += take;
    }
    screen.set_scrollback(0);

    out.extend_from_slice("\r\n".repeat(usize::from(rows)).as_bytes());
    out
}

/// Color exactly the text emitted by `Screen::rows`, without adding styled
/// trailing blanks that would change search entries or terminal jump targets.
fn full_text_row_ansi(screen: &vt100::Screen, row: u16, text: &str) -> String {
    let mut out = String::new();
    let mut current = SgrState::default();
    let mut remaining = text.len();
    let mut col = 0;
    while remaining > 0 {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        let content = if cell.has_contents() {
            cell.contents()
        } else {
            " "
        };
        let state = SgrState::from_cell(cell);
        push_sgr_diff(&mut out, &current, &state);
        current = state;
        out.push_str(content);
        remaining -= content.len();
        col += if cell.is_wide() { 2 } else { 1 };
    }
    if current != SgrState::default() {
        out.push_str("\x1b[0m");
    }
    out
}

/// Render the full session contents (scrollback history + visible screen)
/// as plain text, one logical line per LF. Rows that wrap are re-joined so
/// text spanning a wrap point stays searchable.
///
/// Pages through the scrollback like `build_history` and likewise leaves the
/// scrollback offset at 0. While the alternate screen is active only the
/// visible screen is rendered (vt100's scrollback belongs to the main screen).
fn build_full_text(screen: &mut vt100::Screen) -> String {
    build_full_text_with_ansi(screen, false)
}

fn build_full_text_with_ansi(screen: &mut vt100::Screen, ansi: bool) -> String {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut lines: Vec<String> = Vec::new();
    let mut pending = String::new();

    if !screen.alternate_screen() {
        screen.set_scrollback(usize::MAX);
        let total = screen.scrollback();
        let mut emitted = 0;
        while emitted < total {
            screen.set_scrollback(total - emitted);
            let take = usize::from(rows).min(total - emitted);
            // Like history replay, search must include the original row width.
            for (i, row) in screen.rows(0, u16::MAX).take(take).enumerate() {
                pending.push_str(&if ansi {
                    full_text_row_ansi(screen, i as u16, &row)
                } else {
                    row
                });
                if !screen.row_wrapped(i as u16) {
                    lines.push(std::mem::take(&mut pending));
                }
            }
            emitted += take;
        }
        screen.set_scrollback(0);
    }

    for (i, row) in screen.rows(0, cols).enumerate() {
        pending.push_str(&if ansi {
            full_text_row_ansi(screen, i as u16, &row)
        } else {
            row
        });
        if !screen.row_wrapped(i as u16) {
            lines.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        lines.push(pending);
    }

    lines.join("\n")
}

impl KittyKeyboardState {
    const MAX_STACK_DEPTH: usize = 64;

    fn push_current(&mut self) {
        self.stack.push_back(self.flags);
        while self.stack.len() > Self::MAX_STACK_DEPTH {
            let dropped = self
                .stack
                .pop_front()
                .expect("kitty keyboard stack should not be empty");
            log::warn!(
                "Dropped oldest kitty keyboard stack entry {} after exceeding {} entries",
                dropped,
                Self::MAX_STACK_DEPTH
            );
        }
    }

    fn append_snapshot(&self, snapshot: &mut Vec<u8>) {
        snapshot.extend_from_slice(b"\x1b[<u\x1b[=0u");
        if self.stack.is_empty() {
            if self.flags != 0 {
                Self::push_set_mode(snapshot, self.flags);
            }
            return;
        }

        let mut stack_iter = self.stack.iter().copied();
        let first = stack_iter
            .next()
            .expect("kitty keyboard stack should be non-empty");
        if first != 0 {
            Self::push_set_mode(snapshot, first);
        }
        for flags in stack_iter {
            Self::push_stack(snapshot, flags);
        }
        Self::push_stack(snapshot, self.flags);
    }

    fn push_set_mode(snapshot: &mut Vec<u8>, flags: u32) {
        snapshot.extend_from_slice(b"\x1b[=");
        snapshot.extend_from_slice(flags.to_string().as_bytes());
        snapshot.extend_from_slice(b";1u");
    }

    fn push_stack(snapshot: &mut Vec<u8>, flags: u32) {
        snapshot.extend_from_slice(b"\x1b[>");
        snapshot.extend_from_slice(flags.to_string().as_bytes());
        snapshot.extend_from_slice(b"u");
    }
}

impl vt100::Callbacks for SessionCallbacks {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.push_canonical_event(b"\x07");
    }

    fn visual_bell(&mut self, _: &mut vt100::Screen) {
        self.push_canonical_event(b"\x1bg");
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.window_title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let single_param = params.len() == 1 && params[0].len() == 1;
        if single_param && i2.is_none() && c == 'n' && (i1.is_none() || i1 == Some(b'?')) {
            match Self::first_param(params) {
                Some(5) if i1.is_none() => {
                    self.push_terminal_response(b"\x1b[0n");
                    return;
                }
                Some(6) => {
                    // Capture the canonical cursor when queried, before any
                    // following output in this read advances it. Pending wrap
                    // uses the same leading column as the rendered cursor.
                    let (row, col) = screen.physical_cursor_position();
                    let response = format!(
                        "\x1b[{}{};{}R",
                        if i1.is_some() { "?" } else { "" },
                        row + 1,
                        col + 1
                    );
                    self.push_terminal_response(response.as_bytes());
                    return;
                }
                _ => {}
            }
        }
        if single_param
            && i1.is_none()
            && i2.is_none()
            && c == 't'
            && Self::first_param(params) == Some(18)
        {
            let (rows, cols) = screen.size();
            let (rows, cols) = (rows.get(), cols.get());
            self.push_terminal_response(format!("\x1b[8;{};{}t", rows, cols).as_bytes());
            return;
        }
        if i1 == Some(b'?') && i2.is_none() && self.update_private_mode_state(params, c) {
            if Self::is_passthrough_private_mode(i1, i2, params, c) {
                self.push_passthrough_sequence(Self::format_unhandled_csi(i1, i2, params, c));
            }
            return;
        }

        if Self::is_kitty_keyboard_protocol(i1, i2, c) {
            if self.update_kitty_keyboard_state(screen.alternate_screen(), i1, params) {
                return;
            }
            self.push_passthrough_sequence(Self::format_unhandled_csi(i1, i2, params, c));
            return;
        }

        if Self::is_passthrough_private_mode(i1, i2, params, c)
            || Self::is_passthrough_sgr_subparams(i1, i2, params, c)
        {
            self.push_passthrough_sequence(Self::format_unhandled_csi(i1, i2, params, c));
            return;
        }

        if i1.is_none() && i2.is_none() && c == 't' {
            match Self::first_param(params) {
                Some(22) => {
                    let title = self.window_title.clone().unwrap_or_default();
                    self.window_title_stack.push(title);
                }
                Some(23) => {
                    if let Some(title) = self.window_title_stack.pop() {
                        self.window_title = if title.is_empty() { None } else { Some(title) };
                    }
                }
                _ => self.push_passthrough_sequence(Self::format_unhandled_csi(i1, i2, params, c)),
            }
            return;
        }

        if c != 'c' || i2.is_some() || !Self::default_da_params(params) {
            if log::log_enabled!(log::Level::Debug) {
                let seq = Self::format_unhandled_csi(i1, i2, params, c);
                log::debug!(
                    "Dropping unhandled CSI sequence from snapshot replay path: {}",
                    Self::format_bytes_hex(&seq)
                );
            }
            return;
        }

        match i1 {
            None => self.pending_da1_queries += 1,
            Some(b'>') => self.pending_da2_queries += 1,
            _ => {
                self.push_passthrough_sequence(Self::format_unhandled_csi(i1, i2, params, c));
            }
        }
    }

    fn unhandled_escape(&mut self, _: &mut vt100::Screen, i1: Option<u8>, i2: Option<u8>, b: u8) {
        let seq = Self::format_unhandled_escape(i1, i2, b);
        log::debug!(
            "Preserving unhandled ESC sequence as passthrough: {}",
            Self::format_bytes_hex(&seq)
        );
        self.push_passthrough_sequence(seq);
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if self.update_hyperlink_state(params) {
            return;
        }
        if Self::is_passthrough_osc(params) {
            let sequence = Self::format_unhandled_osc(params);
            // Preserve non-rendering color changes once. Never forward
            // arbitrary OSC commands: OSC 51 is the bridge/plugin control
            // channel and must not be spoofable by application output.
            if params.first().is_some_and(|code| {
                matches!(
                    *code,
                    b"4" | b"10" | b"11" | b"12" | b"104" | b"110" | b"111" | b"112"
                )
            }) {
                self.push_canonical_event(&sequence);
            }
            self.push_passthrough_sequence(sequence);
        }
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        let sequence = Self::format_clipboard_copy(ty, data);
        self.push_canonical_event(&sequence);
        self.push_passthrough_sequence(sequence);
    }
}

pub struct Session {
    pub name: String,
    pty: Pty,
    parser: vt100::Parser<SessionCallbacks>,
    output_filter: TerminalOutputFilter,
    exited: Option<i32>,
}

#[derive(Default)]
struct TerminalOutputFilter {
    state: OutputFilterState,
    pending: Vec<u8>,
}

#[derive(Default)]
enum OutputFilterState {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
}

impl TerminalOutputFilter {
    const MAX_CONTROL_SEQUENCE_LEN: usize = 1024 * 1024;

    fn filter(&mut self, input: &[u8], output: &mut Vec<u8>) {
        for &byte in input {
            match self.state {
                OutputFilterState::Ground => {
                    if byte == 0x1b {
                        self.pending.clear();
                        self.pending.push(byte);
                        self.state = OutputFilterState::Esc;
                    } else {
                        output.push(byte);
                    }
                }
                OutputFilterState::Esc => {
                    self.pending.push(byte);
                    match byte {
                        b'[' => self.state = OutputFilterState::Csi,
                        b']' => self.state = OutputFilterState::Osc,
                        _ => self.flush_pending(output),
                    }
                }
                OutputFilterState::Csi => {
                    self.pending.push(byte);
                    if (0x40..=0x7e).contains(&byte) {
                        if !Self::is_terminal_query_csi(&self.pending) {
                            output.extend_from_slice(&self.pending);
                        }
                        self.pending.clear();
                        self.state = OutputFilterState::Ground;
                    } else {
                        self.flush_if_too_long(output);
                    }
                }
                OutputFilterState::Osc => {
                    self.pending.push(byte);
                    if byte == 0x07 || self.pending.ends_with(b"\x1b\\") {
                        if !Self::is_terminal_query_osc(&self.pending) {
                            output.extend_from_slice(&self.pending);
                        }
                        self.pending.clear();
                        self.state = OutputFilterState::Ground;
                    } else {
                        self.flush_if_too_long(output);
                    }
                }
            }
        }
    }

    fn flush_pending(&mut self, output: &mut Vec<u8>) {
        output.extend_from_slice(&self.pending);
        self.pending.clear();
        self.state = OutputFilterState::Ground;
    }

    fn flush_if_too_long(&mut self, output: &mut Vec<u8>) {
        if self.pending.len() > Self::MAX_CONTROL_SEQUENCE_LEN {
            self.flush_pending(output);
        }
    }

    fn is_terminal_query_csi(seq: &[u8]) -> bool {
        if !seq.starts_with(b"\x1b[") {
            return false;
        }
        let params = &seq[2..seq.len() - 1];
        let numeric = |params: &[u8]| -> Option<u16> {
            if params.is_empty() || !params.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(params).ok()?.parse().ok()
        };
        match seq.last() {
            Some(b'c') => matches!(params, b"" | b"0" | b">" | b">0"),
            Some(b'n') => {
                matches!(numeric(params), Some(5 | 6))
                    || params.strip_prefix(b"?").and_then(numeric) == Some(6)
            }
            Some(b't') => numeric(params) == Some(18),
            _ => false,
        }
    }

    fn is_terminal_query_osc(seq: &[u8]) -> bool {
        if !seq.starts_with(b"\x1b]") {
            return false;
        }

        let end = if seq.ends_with(b"\x1b\\") {
            seq.len() - 2
        } else if seq.last() == Some(&0x07) {
            seq.len() - 1
        } else {
            return false;
        };
        let body = &seq[2..end];
        body.split(|&byte| byte == b';')
            .next_back()
            .is_some_and(|param| param == b"?")
    }
}

impl Session {
    /// Create a new session with the given name and command.
    pub fn new(name: String, cmd: &str, args: &[&str]) -> io::Result<Self> {
        let cols = DEFAULT_TERMINAL_COLS;
        let rows = DEFAULT_TERMINAL_ROWS;
        let pty = Pty::spawn(cmd, args, cols, rows)?;
        Ok(Self {
            name,
            pty,
            parser: vt100::Parser::new_with_callbacks(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                10_000,
                SessionCallbacks::default(),
            ),
            output_filter: TerminalOutputFilter::default(),
            exited: None,
        })
    }

    /// Read available data from pty, feed to VT parser, and append the
    /// filtered output to `filtered`. Returns the raw byte count read
    /// (0 = EOF). The filtered output can exceed the raw count when the
    /// filter flushes a control sequence carried over from earlier reads,
    /// which is why it goes to a growable Vec instead of back into `buf`.
    /// Returns `Err(WouldBlock)` when the non-blocking fd has no more data.
    pub fn read_pty(&mut self, buf: &mut [u8], filtered: &mut Vec<u8>) -> io::Result<usize> {
        match nix::unistd::read(&self.pty.master, buf) {
            Ok(n) => {
                if n > 0 {
                    self.parser.process(&buf[..n]);
                    self.output_filter.filter(&buf[..n], filtered);
                }
                Ok(n)
            }
            Err(e) if e == nix::errno::Errno::EAGAIN || e == nix::errno::Errno::EWOULDBLOCK => {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            Err(e) => Err(io::Error::other(e)),
        }
    }

    /// Write available input to the non-blocking PTY. The server retains any
    /// unwritten bytes and retries when the PTY becomes writable.
    pub fn write_pty(&self, data: &[u8]) -> io::Result<usize> {
        loop {
            match nix::unistd::write(&self.pty.master, data) {
                Ok(n) => return Ok(n),
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
    }

    pub fn echo_enabled(&self) -> io::Result<bool> {
        let termios = termios::tcgetattr(&self.pty.master).map_err(io::Error::other)?;
        Ok(termios.local_flags.contains(termios::LocalFlags::ECHO))
    }

    /// Resize the pty and VT parser. Return whether the dimensions changed.
    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<bool> {
        if cols == 0
            || rows == 0
            || cols > MAX_TERMINAL_COLS
            || rows > MAX_TERMINAL_ROWS
            || usize::from(cols) * usize::from(rows) > MAX_TERMINAL_CELLS
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminal size must be 1..512 columns, 1..256 rows, and at most 65536 cells",
            ));
        }
        let (old_rows, old_cols) = self.parser.screen().size();
        if old_cols.get() == cols && old_rows.get() == rows {
            return Ok(false);
        }
        self.pty.resize(cols, rows)?;
        self.parser.set_size(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
        );
        Ok(true)
    }

    /// Generate escape sequences that reproduce the current terminal state.
    pub fn snapshot(&self) -> Vec<u8> {
        build_snapshot(self.parser.screen(), self.parser.callbacks())
    }

    /// Generate an escape-sequence stream replaying the scrollback history
    /// (see `build_history`). At most the newest `max_lines` lines are
    /// included. Empty while the alternate screen is active.
    pub fn history_formatted(&mut self, max_lines: usize) -> Vec<u8> {
        build_history(self.parser.screen_mut(), max_lines)
    }

    pub fn canonical_view_state(&self) -> (u64, u64, bool) {
        let screen = self.parser.screen();
        (
            screen.scrollback_generation(),
            screen.reset_generation(),
            screen.alternate_screen(),
        )
    }

    pub fn input_geometry(
        &self,
    ) -> (
        u16,
        u16,
        vt100::MouseProtocolMode,
        vt100::MouseProtocolEncoding,
    ) {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (rows, cols) = (rows.get(), cols.get());
        (
            cols,
            rows,
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
        )
    }

    /// Managed clients cannot rely on the native terminal honoring DEC 2026:
    /// keep their last complete view until the application ends its update.
    pub fn synchronized_output(&self) -> bool {
        self.parser.callbacks().synchronized_output
    }

    /// Repeated begin markers do not extend the one-second safety deadline.
    pub fn synchronized_output_deadline(&self) -> Option<Instant> {
        self.parser
            .callbacks()
            .synchronized_output_started
            .map(|start| start + Duration::from_secs(1))
    }

    pub fn expire_synchronized_output(&mut self, now: Instant) {
        if self
            .synchronized_output_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            self.finish_synchronized_output();
        }
    }

    /// Release the last view immediately when the child exits.
    pub fn finish_synchronized_output(&mut self) {
        let callbacks = self.parser.callbacks_mut();
        callbacks.synchronized_output = false;
        callbacks.synchronized_output_started = None;
    }

    #[cfg(test)]
    pub(crate) fn process_test_output(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    pub fn canonical_view(
        &mut self,
        cols: u16,
        rows: u16,
        previous_alternate: Option<bool>,
        history_lines: usize,
        cache: &mut Option<CanonicalViewCache>,
    ) -> Vec<u8> {
        let mut tracked = Vec::new();
        self.parser
            .callbacks()
            .append_canonical_tracked_state(&mut tracked, self.parser.screen());
        let mut view = build_cached_canonical_view(
            self.parser.screen_mut(),
            cols,
            rows,
            previous_alternate,
            history_lines,
            cache,
            &tracked,
        );
        if !view.is_empty() {
            view.extend_from_slice(b"\x1b[?2026l");
        }
        view
    }

    /// Build a structured diagnostic dump of the daemon-side terminal state.
    pub fn dump(&self) -> SessionDump {
        let snapshot = self.snapshot();
        SessionDump {
            schema_version: 1,
            session: self.name.clone(),
            screen: dump_screen(self.parser.screen()),
            tracked: self.parser.callbacks().dump(self.parser.screen()),
            snapshot: BytesDump::new(&snapshot),
        }
    }

    /// Generate a plain-text snapshot of the visible terminal screen.
    pub fn snapshot_text(&self) -> String {
        build_snapshot_text(self.parser.screen())
    }

    /// Generate an ANSI-colored snapshot of the visible terminal screen.
    /// Rows carry SGR escape sequences so colors and attributes survive
    /// extraction from the terminal.
    pub fn snapshot_ansi(&self) -> String {
        build_snapshot_ansi(self.parser.screen())
    }

    /// Generate a plain-text rendering of the full session contents
    /// (scrollback history + visible screen).
    pub fn full_text(&mut self) -> String {
        build_full_text(self.parser.screen_mut())
    }

    pub fn full_text_ansi(&mut self) -> String {
        build_full_text_with_ansi(self.parser.screen_mut(), true)
    }

    pub fn take_pending_da_queries(&mut self) -> (usize, usize) {
        self.parser.callbacks_mut().take_pending_da_queries()
    }

    pub fn take_terminal_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().terminal_responses)
    }

    pub fn take_canonical_events(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().canonical_events)
    }

    pub fn child_pid(&self) -> nix::unistd::Pid {
        self.pty.child_pid
    }

    pub fn foreground_executable(&self) -> Option<String> {
        self.pty.foreground_executable()
    }

    /// Get the master fd for polling.
    pub fn master_fd(&self) -> i32 {
        self.pty.master.as_raw_fd()
    }

    /// Check if the child process has exited.
    pub fn check_exit(&mut self) -> Option<i32> {
        if self.exited.is_none() {
            self.exited = match nix::sys::wait::waitpid(
                self.child_pid(),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ) {
                Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => Some(code),
                Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => Some(128 + sig as i32),
                _ => None,
            };
        }
        self.exited
    }

    #[cfg(test)]
    pub(crate) fn simulate_child_exit(&mut self, code: i32) {
        self.exited = Some(code);
    }
}

#[cfg(test)]
mod tests;
