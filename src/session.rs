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
mod tests {
    use super::{
        build_cached_canonical_view, build_canonical_view, build_full_text, build_history,
        build_snapshot, build_snapshot_ansi, build_snapshot_text, dump_screen, push_view_history,
        BytesDump, KittyKeyboardState, Session, SessionCallbacks, TerminalOutputFilter,
    };
    use crate::constants::{DEFAULT_TERMINAL_COLS, DEFAULT_TERMINAL_ROWS};
    use std::collections::VecDeque;
    use std::num::NonZeroU16;
    use std::time::{Duration, Instant};

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            100,
        )
    }

    fn count_sequence(bytes: &[u8], sequence: &[u8]) -> usize {
        bytes
            .windows(sequence.len())
            .filter(|part| *part == sequence)
            .count()
    }

    fn assert_same_view(actual: &vt100::Parser, expected: &vt100::Parser) {
        assert_eq!(
            actual.screen().state_formatted(),
            expected.screen().state_formatted()
        );
        assert_eq!(
            actual.screen().cursor_position(),
            expected.screen().cursor_position()
        );
        assert_eq!(
            actual.screen().hide_cursor(),
            expected.screen().hide_cursor()
        );
    }

    #[test]
    fn history_replay_scrolls_even_if_the_native_view_has_grown() {
        let make_parser = |rows| {
            vt100::Parser::new(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(100).unwrap(),
                2000,
            )
        };
        let mut source = make_parser(80);
        let mut native = make_parser(81);
        for n in 1..=1000 {
            source.process(format!("REC-{n:04}\r\n").as_bytes());
        }
        let before = source.screen().scrollback_generation();
        let initial = build_cached_canonical_view(
            source.screen_mut(),
            100,
            81,
            None,
            usize::MAX,
            &mut None,
            &[],
        );
        native.process(&initial);

        source.process(b"REC-1001\r\n");
        assert_eq!(source.screen().scrollback_generation(), before + 1);
        let update = build_cached_canonical_view(
            source.screen_mut(),
            100,
            80,
            Some(false),
            1,
            &mut None,
            &[],
        );
        native.process(&update);

        // The line that just crossed the history/screen boundary must appear
        // exactly once, even though the renderer used the previous PTY height.
        let seam = "REC-0922";
        assert_eq!(native.screen().scrollback_rows() as u64, before + 1);
        assert_eq!(
            build_full_text(source.screen_mut()).matches(seam).count(),
            1
        );
        assert_eq!(
            build_full_text(native.screen_mut()).matches(seam).count(),
            1
        );
    }

    #[test]
    fn incremental_view_skips_unchanged_rows_and_cursor_only_repaints() {
        let mut source = parser(4, 12);
        source.process(b"header\r\nlong old row\r\nfooter");
        let mut cache = None;
        let mut actual = parser(4, 12);
        let first =
            build_cached_canonical_view(source.screen_mut(), 12, 4, None, 0, &mut cache, &[]);
        actual.process(&first);
        assert_eq!(count_sequence(&first, b"\x1b[2J"), 1);
        let unchanged = build_cached_canonical_view(
            source.screen_mut(),
            12,
            4,
            Some(false),
            0,
            &mut cache,
            &[],
        );
        assert!(unchanged.is_empty());
        source.process(b"\x1b[2;2H\x1b[?1h\x1b[?25l");
        let cursor = build_cached_canonical_view(
            source.screen_mut(),
            12,
            4,
            Some(false),
            0,
            &mut cache,
            &[],
        );
        assert_eq!(count_sequence(&cursor, b"\x1b[2J"), 0);
        assert_eq!(count_sequence(&cursor, b"\x1b[2K"), 0);
        actual.process(&cursor);
        let mut expected = parser(4, 12);
        expected.process(&build_canonical_view(source.screen_mut(), 12, 4, None, 0));
        assert_same_view(&actual, &expected);
        assert!(actual.screen().application_cursor());
        // Tracked state changes must survive even with identical cells/cursor.
        let title = build_cached_canonical_view(
            source.screen_mut(),
            12,
            4,
            Some(false),
            0,
            &mut cache,
            b"\x1b]2;new title\x1b\\",
        );
        assert!(!title.is_empty());
        assert_eq!(count_sequence(&title, b"\x1b[2K"), 0);
    }

    #[test]
    fn incremental_view_erases_stale_wide_cells_and_styled_blanks_on_one_row() {
        let mut source = parser(4, 12);
        source.process("header\r\n\x1b[41m界wide tail\x1b[0m\r\nfooter".as_bytes());
        let mut cache = None;
        let mut actual = parser(4, 12);
        actual.process(&build_cached_canonical_view(
            source.screen_mut(),
            12,
            4,
            None,
            0,
            &mut cache,
            &[],
        ));
        for bytes in [
            b"\x1b[2;1H\x1b[2Kx".as_slice(),
            b"\x1b[2;1H\x1b[42m\x1b[2K\x1b[0m",
        ] {
            source.process(bytes);
            let frame = build_cached_canonical_view(
                source.screen_mut(),
                12,
                4,
                Some(false),
                0,
                &mut cache,
                &[],
            );
            assert_eq!(count_sequence(&frame, b"\x1b[2J"), 0);
            assert_eq!(count_sequence(&frame, b"\x1b[2K"), 1);
            actual.process(&frame);
            let mut expected = parser(4, 12);
            expected.process(&build_canonical_view(source.screen_mut(), 12, 4, None, 0));
            assert_same_view(&actual, &expected);
        }
    }

    #[test]
    fn incremental_view_scroll_preserves_static_rows_and_native_history() {
        let mut source = parser(5, 12);
        source.process(b"\x1b[?1049hheader\r\nrow one\r\nrow two\r\nrow three\r\nfooter");
        let mut cache = None;
        let mut actual = parser(5, 12);
        actual.process(&build_cached_canonical_view(
            source.screen_mut(),
            12,
            5,
            None,
            0,
            &mut cache,
            &[],
        ));
        source.process(b"\x1b[2;4r\x1b[4;1H\nnew row");
        let frame =
            build_cached_canonical_view(source.screen_mut(), 12, 5, Some(true), 0, &mut cache, &[]);
        assert_eq!(count_sequence(&frame, b"\x1b[2J"), 0);
        assert_eq!(count_sequence(&frame, b"\x1b[2K"), 3);
        actual.process(&frame);
        let mut expected = parser(5, 12);
        expected.process(&build_canonical_view(source.screen_mut(), 12, 5, None, 0));
        assert_same_view(&actual, &expected);
        actual.screen_mut().set_scrollback(100);
        assert_eq!(actual.screen().scrollback(), 0);
    }

    #[test]
    fn archiving_a_row_repaints_only_the_scroll_region_and_changed_rows() {
        let mut source = parser(6, 12);
        source.process(b"old\r\ntwo\r\nthree\r\nfour\r\nfive\r\nfooter");
        let mut cache = None;
        let mut native = parser(6, 12);
        native.process(&build_cached_canonical_view(
            source.screen_mut(),
            12,
            6,
            None,
            0,
            &mut cache,
            &[],
        ));
        source.process(b"\x1b[1;3r\x1b[3;1H\r\nnew\x1b[r");
        let update = build_cached_canonical_view(
            source.screen_mut(),
            12,
            6,
            Some(false),
            1,
            &mut cache,
            &[],
        );
        assert_eq!(count_sequence(&update, b"\x1b[2J"), 0);
        assert_eq!(count_sequence(&update, b"\x1b[2K"), 4);
        native.process(&update);
        assert_eq!(native.screen().contents(), source.screen().contents());
        assert_eq!(native.screen().scrollback_rows(), 1);
        native.screen_mut().set_scrollback(1);
        assert_eq!(native.screen().rows(0, 12).next().unwrap(), "old");
    }

    #[test]
    fn incremental_view_invalidates_geometry_alternate_history_and_recovery() {
        let mut source = parser(4, 12);
        source.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let mut cache = None;
        let mut actual = parser(6, 16);
        let mut expected = parser(6, 16);
        for (bytes, cols, rows, previous, history, clear) in [
            (b"".as_slice(), 16, 6, None, 1, false),
            (b"\r\nsix", 16, 6, Some(false), 1, false),
            (b"\x1b[?1049h\x1b[Htui", 16, 6, Some(false), 0, false),
            (b"", 8, 3, Some(true), 0, false),
            (b"", 16, 6, Some(true), 0, false),
            (b"\x1b[?1049l", 16, 6, Some(true), 0, false),
            (b"", 16, 6, Some(false), 0, true),
        ] {
            source.process(bytes);
            actual.set_size(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
            );
            expected.set_size(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
            );
            if clear {
                // Explicit redraw/reset, including zero replay lines.
                cache = None;
                actual.process(b"\x1b[Hcorrupt");
            }
            let frame = build_cached_canonical_view(
                source.screen_mut(),
                cols,
                rows,
                previous,
                history,
                &mut cache,
                &[],
            );
            assert_eq!(
                count_sequence(&frame, b"\x1b[2J"),
                usize::from(bytes != b"\r\nsix")
            );
            actual.process(&frame);
            expected.process(&build_canonical_view(
                source.screen_mut(),
                cols,
                rows,
                previous,
                history,
            ));
            assert_same_view(&actual, &expected);
        }
        actual.screen_mut().set_scrollback(100);
        expected.screen_mut().set_scrollback(100);
        assert_eq!(actual.screen().scrollback(), expected.screen().scrollback());
        assert_eq!(actual.screen().contents(), expected.screen().contents());
    }

    #[test]
    fn incremental_view_cache_is_independent_for_cropped_clients() {
        let mut source = parser(4, 12);
        source.process("header\r\n界 wide text\r\nfooter".as_bytes());
        let mut caches = [None, None];
        let mut clients = [parser(2, 5), parser(6, 16)];
        for (iteration, data) in [b"".as_slice(), b"\x1b[2;8Hnew", b"\x1b[Hchanged"]
            .into_iter()
            .enumerate()
        {
            source.process(data);
            for (index, (cols, rows)) in [(5, 2), (16, 6)].into_iter().enumerate() {
                let frame = build_cached_canonical_view(
                    source.screen_mut(),
                    cols,
                    rows,
                    (iteration > 0).then_some(false),
                    0,
                    &mut caches[index],
                    &[],
                );
                if iteration > 0 {
                    assert_eq!(count_sequence(&frame, b"\x1b[2J"), 0);
                }
                clients[index].process(&frame);
                let unchanged = build_cached_canonical_view(
                    source.screen_mut(),
                    cols,
                    rows,
                    Some(false),
                    0,
                    &mut caches[index],
                    &[],
                );
                assert!(unchanged.is_empty());
                let mut expected = parser(rows, cols);
                expected.process(&build_canonical_view(
                    source.screen_mut(),
                    cols,
                    rows,
                    None,
                    0,
                ));
                assert_same_view(&clients[index], &expected);
            }
        }
    }

    #[test]
    fn incremental_view_matches_full_renderer_across_terminal_operations() {
        let mut source = parser(8, 20);
        let mut actual = parser(10, 24);
        let mut expected = parser(10, 24);
        let mut cache = None;
        let mut previous = None;
        let mut seed = 7u64;
        for iteration in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let row = seed % 8 + 1;
            let col = (seed >> 8) % 20 + 1;
            let update = match (seed >> 16) % 12 {
                0 => format!("\x1b[{row};{col}H"),
                1 => format!("\x1b[{row};1H\x1b[2Kline {iteration}"),
                2 => "\x1b[2;7r\x1b[7;1H\nscroll\x1b[r".into(),
                3 => "\x1b[H\x1b[2J".into(),
                4 => "\x1b[41m styled blank \x1b[0m".into(),
                5 => "界e\u{301}🙂".into(),
                6 => "\x1b[?25l\x1b[?1h".into(),
                7 => "\x1b[?25h\x1b[?1l".into(),
                8 => "\x1b[?1049h".into(),
                9 => "\x1b[?1049l".into(),
                10 => "\x1b[3;1H\x1b[M".into(),
                _ => "\x1b[3;1H\x1b[L".into(),
            };
            source.process(update.as_bytes());
            let frame = build_cached_canonical_view(
                source.screen_mut(),
                24,
                10,
                previous,
                0,
                &mut cache,
                &[],
            );
            actual.process(&frame);
            expected.process(&build_canonical_view(
                source.screen_mut(),
                24,
                10,
                previous,
                0,
            ));
            assert_same_view(&actual, &expected);
            previous = Some(source.screen().alternate_screen());
        }
    }

    #[test]
    #[ignore = "manual release-mode wire/renderer measurement"]
    fn measure_incremental_view_updates() {
        for scenario in ["unchanged", "cursor", "row", "scroll"] {
            for incremental in [false, true] {
                let mut source = parser(40, 120);
                source.process(b"\x1b[?1049h");
                for row in 1..=40 {
                    source.process(
                        format!("\x1b[{row};1Hrow {row:02} {}", "x".repeat(100)).as_bytes(),
                    );
                }
                let mut cache = None;
                let mut renderer = parser(40, 120);
                renderer.process(&build_cached_canonical_view(
                    source.screen_mut(),
                    120,
                    40,
                    None,
                    0,
                    &mut cache,
                    &[],
                ));
                let start = Instant::now();
                let (mut bytes, mut paints, mut clears, mut frames) = (0, 0, 0, 0);
                let mut render_time = Duration::ZERO;
                for iteration in 0..2000 {
                    let update = match scenario {
                        "cursor" => format!("\x1b[{};2H", iteration % 40 + 1),
                        "row" => format!("\x1b[20;1Hitem {iteration:06}"),
                        "scroll" => format!("\x1b[2;39r\x1b[39;1H\nitem {iteration:06}\x1b[r"),
                        _ => String::new(),
                    };
                    source.process(update.as_bytes());
                    let frame = if incremental {
                        build_cached_canonical_view(
                            source.screen_mut(),
                            120,
                            40,
                            Some(true),
                            0,
                            &mut cache,
                            &[],
                        )
                    } else {
                        build_canonical_view(source.screen_mut(), 120, 40, Some(true), 0)
                    };
                    bytes += frame.len();
                    paints += count_sequence(&frame, b"\x1b[2K");
                    clears += count_sequence(&frame, b"\x1b[2J");
                    frames += usize::from(!frame.is_empty());
                    let render_start = Instant::now();
                    renderer.process(&frame);
                    render_time += render_start.elapsed();
                }
                println!("scenario={scenario} incremental={incremental} frames={frames} bytes={bytes} row_paints={paints} screen_clears={clears} total_us={} renderer_us={}", start.elapsed().as_micros(), render_time.as_micros());
            }
        }
    }

    #[test]
    #[ignore = "requires PTERM_TUI_CAPTURE: little-endian u32 length-prefixed PTY chunks at 120x40"]
    fn measure_captured_tui_updates() {
        let input =
            std::fs::read(std::env::var("PTERM_TUI_CAPTURE").expect("capture path")).unwrap();
        let mut source = parser(40, 120);
        let mut actual = parser(40, 120);
        let mut expected = parser(40, 120);
        let mut cache = None;
        let mut previous = None;
        let mut remaining = input.as_slice();
        let mut totals = [[0usize; 4]; 2];
        let mut chunks = 0;
        while !remaining.is_empty() {
            let len = u32::from_le_bytes(remaining[..4].try_into().unwrap()) as usize;
            let chunk = &remaining[4..4 + len];
            remaining = &remaining[4 + len..];
            source.process(chunk);
            let before = build_canonical_view(source.screen_mut(), 120, 40, previous, 0);
            let after = build_cached_canonical_view(
                source.screen_mut(),
                120,
                40,
                previous,
                0,
                &mut cache,
                &[],
            );
            for (index, frame) in [&before, &after].into_iter().enumerate() {
                totals[index][0] += usize::from(!frame.is_empty());
                totals[index][1] += frame.len();
                totals[index][2] += count_sequence(frame, b"\x1b[2J");
                totals[index][3] += count_sequence(frame, b"\x1b[2K");
            }
            expected.process(&before);
            actual.process(&after);
            assert_same_view(&actual, &expected);
            previous = Some(source.screen().alternate_screen());
            chunks += 1;
        }
        println!("capture_chunks={chunks} [frames, bytes, full_clears, row_paints] before={:?} after={:?}", totals[0], totals[1]);
    }

    #[test]
    fn managed_frames_are_synchronized_and_application_sync_is_bounded() {
        let mut session =
            Session::new("sync-test".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
        session.process_test_output(b"old");
        let frame = session.canonical_view(80, 24, None, 0, &mut None);
        assert!(frame.starts_with(b"\x1b[?2026h"));
        assert!(frame.ends_with(b"\x1b[?2026l"));
        let mut rendered = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            100,
            SessionCallbacks::default(),
        );
        // Native delivery may split anywhere, including in the final marker.
        for byte in &frame[..frame.len() - 1] {
            rendered.process(&[*byte]);
        }
        assert!(rendered.callbacks().synchronized_output);
        rendered.process(&frame[frame.len() - 1..]);
        assert!(!rendered.callbacks().synchronized_output);
        assert_eq!(rendered.screen().contents(), "old");

        session.process_test_output(b"\x1b[?202");
        assert!(!session.synchronized_output());
        session.process_test_output(b"6h\x1b[2J");
        assert!(session.synchronized_output());
        assert_eq!(session.snapshot_text().trim(), "");
        let start = session
            .parser
            .callbacks()
            .synchronized_output_started
            .unwrap();
        session.process_test_output(b"\x1b[Hnew\x1b[?2026h");
        assert_eq!(
            session.parser.callbacks().synchronized_output_started,
            Some(start)
        );
        session.expire_synchronized_output(start + Duration::from_millis(999));
        assert!(session.synchronized_output());
        session.expire_synchronized_output(start + Duration::from_secs(1));
        assert!(!session.synchronized_output());
        assert_eq!(session.parser.callbacks().synchronized_output_started, None);
        session.process_test_output(b"\x1b[?2026h");
        assert!(session.synchronized_output());
        session.process_test_output(b"\x1b[?2026l");
        assert!(!session.synchronized_output());
        session.process_test_output(b"\x1b[?2026h");
        session.finish_synchronized_output();
        assert!(!session.synchronized_output());
    }

    #[test]
    fn managed_mouse_transport_uses_sgr_without_changing_application_mode() {
        for (sequence, mode, encoding) in [
            (
                b"\x1b[?1000h".as_slice(),
                vt100::MouseProtocolMode::PressRelease,
                vt100::MouseProtocolEncoding::Default,
            ),
            (
                b"\x1b[?1002h\x1b[?1005h".as_slice(),
                vt100::MouseProtocolMode::ButtonMotion,
                vt100::MouseProtocolEncoding::Utf8,
            ),
            (
                b"\x1b[?1003h\x1b[?1006h".as_slice(),
                vt100::MouseProtocolMode::AnyMotion,
                vt100::MouseProtocolEncoding::Sgr,
            ),
        ] {
            let mut source = vt100::Parser::new(
                NonZeroU16::new(2).unwrap(),
                NonZeroU16::new(8).unwrap(),
                100,
            );
            source.process(sequence);
            let mut managed = vt100::Parser::new(
                NonZeroU16::new(8).unwrap(),
                NonZeroU16::new(12).unwrap(),
                100,
            );
            managed.process(&build_canonical_view(source.screen_mut(), 12, 8, None, 0));
            assert_eq!(managed.screen().mouse_protocol_mode(), mode);
            assert_eq!(
                managed.screen().mouse_protocol_encoding(),
                vt100::MouseProtocolEncoding::Sgr
            );
            assert_eq!(source.screen().mouse_protocol_encoding(), encoding);
            let mut standalone = vt100::Parser::new(
                NonZeroU16::new(2).unwrap(),
                NonZeroU16::new(8).unwrap(),
                100,
            );
            standalone.process(source.screen().state_formatted().as_bytes());
            assert_eq!(standalone.screen().mouse_protocol_mode(), mode);
            assert_eq!(standalone.screen().mouse_protocol_encoding(), encoding);
        }
    }

    #[test]
    fn canonical_history_byte_budget_does_not_discard_source_history() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(20).unwrap(),
            100,
        );
        source.process(b"oldest\r\nmiddle\r\nnewest\r\nvisible\r\nlast");
        let original = build_full_text(source.screen_mut());
        let mut limited = String::new();
        push_view_history(&mut limited, source.screen_mut(), 20, usize::MAX, 30);
        assert!(limited.len() <= 30);
        assert!(limited.contains("newest"));
        assert!(!limited.contains("oldest"));
        assert_eq!(build_full_text(source.screen_mut()), original);
        let mut restored = String::new();
        push_view_history(&mut restored, source.screen_mut(), 20, usize::MAX, 4096);
        assert!(restored.contains("oldest"));
        assert!(restored.contains("middle"));
        assert!(restored.contains("newest"));
        assert_eq!(source.screen().scrollback(), 0);
    }

    #[test]
    fn margin_emoji_wraps_only_the_following_character() {
        let mut source = parser(3, 4);
        for byte in "ab👨‍⚕️!".as_bytes() {
            source.process(&[*byte]);
        }
        assert_eq!(source.screen().cell(0, 2).unwrap().contents(), "👨‍⚕️");
        assert_eq!(source.screen().cell(1, 0).unwrap().contents(), "!");
        assert_eq!(source.screen().cursor_position(), (1, 1));
    }

    #[test]
    fn margin_wide_cursor_agrees_across_views_queries_and_motion() {
        let mut source = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(4).unwrap(),
            100,
            SessionCallbacks::default(),
        );
        let mut client = parser(3, 4);
        let mut cache = None;
        for (input, previous) in [("abあ", None), ("\x1b[K", Some(false))] {
            source.process(input.as_bytes());
            source.process(b"\x1b[6n\x1b[?6n");
            assert_eq!(
                std::mem::take(&mut source.callbacks_mut().terminal_responses),
                b"\x1b[1;3R\x1b[?1;3R"
            );
            client.process(&build_cached_canonical_view(
                source.screen_mut(),
                4,
                3,
                previous,
                0,
                &mut cache,
                &[],
            ));
            assert_eq!(client.screen().cursor_position(), (0, 2));
            assert_eq!(source.screen().cursor_position(), (0, 4));
        }
        source.process(b"\nZ");
        assert_eq!(source.screen().cell(1, 2).unwrap().contents(), "Z");
    }

    #[test]
    fn canonical_queries_capture_cursor_once_and_are_filtered_for_legacy_clients() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
            SessionCallbacks::default(),
        );
        let input = b"\x1b[2;4H\x1b[006nHELLO\x1b[5n\x1b[?6n\x1b[18t";
        parser.process(input);
        let replies = std::mem::take(&mut parser.callbacks_mut().terminal_responses);
        assert_eq!(replies, b"\x1b[2;4R\x1b[0n\x1b[?2;8R\x1b[8;4;8t");
        assert!(parser.callbacks().terminal_responses.is_empty());
        let mut filter = TerminalOutputFilter::default();
        let mut filtered = Vec::new();
        for chunk in input.chunks(3) {
            filter.filter(chunk, &mut filtered);
        }
        assert_eq!(filtered, b"\x1b[2;4HHELLO");
        let mut view = build_canonical_view(parser.screen_mut(), 12, 6, None, 0);
        parser
            .callbacks()
            .append_canonical_tracked_state(&mut view, parser.screen());
        assert!(parser.callbacks().terminal_responses.is_empty());
    }

    #[test]
    fn canonical_bells_and_clipboard_are_one_shot_and_unknown_osc_is_not_forwarded() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
            SessionCallbacks::default(),
        );
        parser.process(
            b"\x07\x1bg\x1b]52;c;SGVsbG8=\x07\x1b]51;pterm-reset-history\x07\x1b]51;pterm-save-view\x07\x1b]51;pterm-view-ready\x07\x1b]1337;Custom=1\x07",
        );
        let events = std::mem::take(&mut parser.callbacks_mut().canonical_events);
        assert_eq!(events, b"\x07\x1bg\x1b]52;c;SGVsbG8=\x1b\\");
        let mut view = build_canonical_view(parser.screen_mut(), 8, 4, None, 0);
        parser
            .callbacks()
            .append_canonical_tracked_state(&mut view, parser.screen());
        let view = String::from_utf8_lossy(&view);
        assert!(!view.contains("]52;"));
        assert!(!view.contains("]51;"));
        assert!(!view.contains("Custom"));
        assert!(parser.callbacks().canonical_events.is_empty());
    }

    #[test]
    fn canonical_event_and_response_queues_are_bounded() {
        let mut callbacks = SessionCallbacks::default();
        callbacks.push_canonical_event(&vec![b'x'; SessionCallbacks::MAX_CANONICAL_EVENT_BYTES]);
        callbacks.push_canonical_event(b"overflow");
        assert_eq!(
            callbacks.canonical_events.len(),
            SessionCallbacks::MAX_CANONICAL_EVENT_BYTES
        );
        callbacks
            .push_terminal_response(&vec![b'x'; SessionCallbacks::MAX_TERMINAL_RESPONSE_BYTES]);
        callbacks.push_terminal_response(b"overflow");
        assert_eq!(
            callbacks.terminal_responses.len(),
            SessionCallbacks::MAX_TERMINAL_RESPONSE_BYTES
        );
    }

    #[test]
    fn canonical_width_one_uses_a_safe_placeholder_without_losing_wide_text() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(4).unwrap(),
            100,
        );
        source.process("界".as_bytes());
        source
            .screen_mut()
            .set_size(NonZeroU16::new(2).unwrap(), NonZeroU16::new(1).unwrap());
        let view = build_canonical_view(source.screen_mut(), 8, 4, None, 0);
        assert!(String::from_utf8_lossy(&view).contains('\u{fffd}'));
        assert!(!String::from_utf8_lossy(&view).contains('界'));
        source
            .screen_mut()
            .set_size(NonZeroU16::new(2).unwrap(), NonZeroU16::new(4).unwrap());
        let view = build_canonical_view(source.screen_mut(), 8, 4, None, 0);
        assert!(String::from_utf8_lossy(&view).contains('界'));
    }

    #[test]
    fn canonical_view_crops_and_pads_without_creating_history() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
        );
        source.process(b"abcdefgh\r\n12345678\r\nlast");
        for (rows, cols, expected) in [
            (2, 5, "abcde\n12345"),
            (5, 12, "\n\nabcdefgh\n12345678\nlast"),
        ] {
            let mut client = vt100::Parser::new(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                100,
            );
            for row in 1..=rows {
                client.process(
                    format!("\x1b[{};1H{}", row, "x".repeat(usize::from(cols))).as_bytes(),
                );
            }
            let view = build_canonical_view(source.screen_mut(), cols, rows, None, 0);
            client.process(&view);
            assert_eq!(client.screen().contents(), expected);
            for _ in 0..4 {
                client.process(&build_canonical_view(
                    source.screen_mut(),
                    cols,
                    rows,
                    Some(false),
                    0,
                ));
            }
            assert_eq!(client.screen().contents(), expected);
            client.screen_mut().set_scrollback(usize::MAX);
            assert_eq!(client.screen().scrollback(), 0);
        }
    }

    #[test]
    fn canonical_view_bottom_aligns_rows_and_cursor_for_short_active_window() {
        for alternate in [false, true] {
            let mut source = vt100::Parser::new(
                NonZeroU16::new(3).unwrap(),
                NonZeroU16::new(8).unwrap(),
                100,
            );
            if alternate {
                source.process(b"\x1b[?1049h");
            }
            source.process(b"top\x1b[2;1Hmiddle\x1b[3;1Hbottom\x1b[2;3H");
            let mut client = vt100::Parser::new(
                NonZeroU16::new(7).unwrap(),
                NonZeroU16::new(12).unwrap(),
                100,
            );
            let mut previous_alternate = None;

            // The shared physical renderer stays tall while the active
            // horizontal split shrinks and grows. Neovim shows its last
            // source_rows lines, so those must exactly match the live grid.
            for source_rows in [3, 2, 5, 1, 3] {
                source.screen_mut().set_size(
                    NonZeroU16::new(source_rows).unwrap(),
                    NonZeroU16::new(8).unwrap(),
                );
                let offset = 7 - source_rows;
                let mut expected = vec![String::new(); usize::from(offset)];
                expected.extend(source.screen().rows(0, 8));
                let (cursor_row, cursor_col) = source.screen().cursor_position();
                client.process(&build_canonical_view(
                    source.screen_mut(),
                    12,
                    7,
                    previous_alternate,
                    0,
                ));
                previous_alternate = Some(alternate);

                assert_eq!(client.screen().rows(0, 12).collect::<Vec<_>>(), expected);
                assert_eq!(
                    client.screen().cursor_position(),
                    (offset + cursor_row, cursor_col.min(7))
                );
                assert!(!client.screen().hide_cursor());
                assert_eq!(client.screen().scrollback_rows(), 0);
            }
        }
    }

    #[test]
    fn canonical_view_smaller_physical_view_crops_top_left_and_hides_clipped_cursor() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
        );
        source.process(b"top-left\x1b[2;1Hsecond\x1b[3;1Hthird\x1b[4;1Hbottom");
        let mut client = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(5).unwrap(),
            100,
        );
        for (cursor, visible, position) in [
            (b"\x1b[4;1H".as_slice(), false, (1, 0)),
            (b"\x1b[1;8H".as_slice(), false, (0, 4)),
            (b"\x1b[2;3H".as_slice(), true, (1, 2)),
        ] {
            source.process(cursor);
            client.process(&build_canonical_view(
                source.screen_mut(),
                5,
                2,
                Some(false),
                0,
            ));
            assert_eq!(
                client.screen().rows(0, 5).collect::<Vec<_>>(),
                vec!["top-l", "secon"]
            );
            assert_eq!(client.screen().cursor_position(), position);
            assert_eq!(client.screen().hide_cursor(), !visible);
            assert_eq!(client.screen().scrollback_rows(), 0);
        }
    }

    #[test]
    fn canonical_view_archives_only_requested_rows_at_physical_height() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
        );
        source.process(b"one\r\ntwo\r\nthree\r\nfour");
        let mut client = vt100::Parser::new(
            NonZeroU16::new(5).unwrap(),
            NonZeroU16::new(12).unwrap(),
            100,
        );
        client.process(&build_canonical_view(
            source.screen_mut(),
            12,
            5,
            None,
            usize::MAX,
        ));
        assert_eq!(client.screen().contents(), "\n\n\nthree\nfour");
        assert_eq!(client.screen().scrollback_rows(), 2);
        assert_eq!(
            build_full_text(client.screen_mut())
                .lines()
                .collect::<Vec<_>>(),
            vec!["one", "two", "", "", "", "three", "four"]
        );
        source.process(b"\r\nfive");
        client.process(&build_canonical_view(
            source.screen_mut(),
            12,
            5,
            Some(false),
            1,
        ));
        assert_eq!(client.screen().scrollback_rows(), 3);
        assert_eq!(client.screen().contents(), "\n\n\nfour\nfive");
        client.process(&build_canonical_view(
            source.screen_mut(),
            12,
            5,
            Some(false),
            0,
        ));
        assert_eq!(client.screen().scrollback_rows(), 3);
    }

    #[test]
    fn canonical_view_crops_wide_glyphs_and_preserves_styles() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
        );
        source.process("\x1b[31;44;1mabc界z\x1b[0m\r\nnext".as_bytes());
        let mut client = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(4).unwrap(),
            100,
        );
        client.process(&build_canonical_view(source.screen_mut(), 4, 2, None, 0));
        assert_eq!(client.screen().contents(), "abc\nnext");
        let cell = client.screen().cell(0, 0).unwrap();
        assert_eq!(cell.fgcolor(), vt100::Color::Idx(1));
        assert_eq!(cell.bgcolor(), vt100::Color::Idx(4));
        assert!(cell.bold());
        assert!(!client.screen().cell(0, 3).unwrap().has_contents());
        assert_eq!(client.screen().scrollback_rows(), 0);
    }

    #[test]
    fn canonical_view_alternate_transition_preserves_main_history() {
        let mut source = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
        );
        source.process(b"one\r\ntwo\r\nthree");
        let mut client = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(10).unwrap(),
            100,
        );
        client.process(&build_canonical_view(
            source.screen_mut(),
            10,
            3,
            None,
            usize::MAX,
        ));
        source.process(b"\x1b[?1049halt");
        client.process(&build_canonical_view(
            source.screen_mut(),
            10,
            3,
            Some(false),
            0,
        ));
        assert!(client.screen().alternate_screen());
        let update = build_canonical_view(source.screen_mut(), 10, 3, Some(true), 0);
        assert!(!String::from_utf8_lossy(&update).contains("?1049"));
        client.process(&update);
        source.process(b"\x1b[?1049l");
        client.process(&build_canonical_view(
            source.screen_mut(),
            10,
            3,
            Some(true),
            0,
        ));
        assert!(!client.screen().alternate_screen());
        assert_eq!(client.screen().contents(), "\ntwo\nthree");
        assert_eq!(client.screen().scrollback_rows(), 1);
        client.screen_mut().set_scrollback(1);
        assert_eq!(client.screen().rows(0, 10).next().as_deref(), Some("one"));
    }

    /// Replay `bytes` into a fresh parser and return the visible plain text,
    /// so history streams are verified by their effect on a real terminal.
    fn replay_contents(bytes: &[u8], rows: u16, cols: u16) -> String {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            10_000,
        );
        parser.process(bytes);
        parser.screen().contents()
    }

    #[test]
    fn invalid_resize_preserves_the_terminal_and_allows_boundary_sizes() {
        let mut session =
            super::Session::new("zero-resize".into(), "sh", &["sh", "-c", "exit 0"]).unwrap();
        for (cols, rows) in [
            (0, 24),
            (80, 0),
            (0, 0),
            (513, 1),
            (1, 257),
            (512, 129),
            (u16::MAX, u16::MAX),
        ] {
            assert_eq!(
                session.resize(cols, rows).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                session.parser.screen().size(),
                (
                    NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
                    NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap()
                )
            );
            let mut size: nix::libc::winsize = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { nix::libc::ioctl(session.master_fd(), nix::libc::TIOCGWINSZ, &mut size) },
                0
            );
            assert_eq!(
                (size.ws_row, size.ws_col),
                (DEFAULT_TERMINAL_ROWS, DEFAULT_TERMINAL_COLS)
            );
        }
        for (cols, rows) in [(512, 128), (256, 256), (512, 1), (1, 256), (100, 30)] {
            session.resize(cols, rows).unwrap();
            assert_eq!(
                session.parser.screen().size(),
                (
                    NonZeroU16::new(rows).unwrap(),
                    NonZeroU16::new(cols).unwrap()
                )
            );
            assert!(!session.snapshot().is_empty());
        }
    }

    #[test]
    fn representative_colored_history_and_dumps_fit_response_limits() {
        for (cols, rows) in [(80, 24), (240, 80), (512, 128)] {
            let mut session =
                super::Session::new("payload-size".into(), "sh", &["sh", "-c", "exit 0"]).unwrap();
            session.resize(cols, rows).unwrap();
            let mut line = String::new();
            for col in 0..cols {
                line.push_str(&format!("\x1b[38;5;{}mX", 16 + col % 216));
            }
            line.push_str("\r\n");
            for _ in 0..10_000 + rows as usize {
                session.parser.process(line.as_bytes());
            }
            let sizes = [
                ("snapshot", session.snapshot().len()),
                ("history", session.history_formatted(usize::MAX).len()),
                ("full-text ANSI", session.full_text_ansi().len()),
                (
                    "dump",
                    serde_json::to_vec_pretty(&session.dump()).unwrap().len(),
                ),
            ];
            for (kind, bytes) in sizes {
                eprintln!("{cols}x{rows} {kind}: {bytes} bytes");
                assert!(
                    bytes <= pterm_proto::MAX_SERVER_PAYLOAD,
                    "{cols}x{rows} {kind} exceeded response limit: {bytes}"
                );
            }
        }
    }

    #[test]
    fn history_contains_scrolled_off_lines_but_not_visible_screen() {
        let rows = 5u16;
        let cols = 20u16;
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            10_000,
        );
        for i in 1..=30 {
            parser.process(format!("line-{}\r\n", i).as_bytes());
        }

        let history = build_history(parser.screen_mut(), usize::MAX);
        let history_str = String::from_utf8_lossy(&history);

        // 30 newlines on a 5-row screen: lines 1..=26 scrolled off.
        assert!(history_str.contains("line-1\x1b[0m\r\n"));
        assert!(history_str.contains("line-26"));
        // The live screen (line-27..=30 + prompt row) must not be duplicated.
        assert!(!history_str.contains("line-27"));
        // Offset is restored so later snapshots see the live screen.
        assert_eq!(parser.screen().scrollback(), 0);
        // Viewport padding pushes the history above the STATE_SYNC redraw area.
        assert!(history_str.ends_with(&"\r\n".repeat(usize::from(rows))));
    }

    #[test]
    fn history_max_lines_keeps_only_newest_lines() {
        let rows = 5u16;
        let cols = 20u16;
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            10_000,
        );
        for i in 1..=30 {
            parser.process(format!("line-{}\r\n", i).as_bytes());
        }

        let history = build_history(parser.screen_mut(), 3);
        let history_str = String::from_utf8_lossy(&history);

        assert!(!history_str.contains("line-23"));
        assert!(history_str.contains("line-24"));
        assert!(history_str.contains("line-26"));
        assert!(!history_str.contains("line-27"));
    }

    #[test]
    fn history_rejoins_wrapped_lines_without_crlf() {
        let rows = 4u16;
        let cols = 10u16;
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            10_000,
        );
        // One 25-char line wraps across three rows, then enough lines to
        // push it fully into the scrollback.
        parser.process(b"abcdefghijklmnopqrstuvwxy\r\n");
        for i in 1..=10 {
            parser.process(format!("l{}\r\n", i).as_bytes());
        }

        let history = build_history(parser.screen_mut(), usize::MAX);

        // Replaying into a wide terminal keeps the wrapped line whole, which
        // is what makes search work across the original wrap points.
        let replayed = replay_contents(&history, 40, 40);
        assert!(replayed.contains("abcdefghijklmnopqrstuvwxy"));
    }

    #[test]
    fn history_preserves_lines_after_narrow_resize() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(20).unwrap(),
            100,
        );
        let line = "abcdefghijklmnopqrstuvwx日本語";
        parser.process(format!("\x1b[31m{line}\x1b[0m\r\n\r\n\r\n\r\n\r\n").as_bytes());
        for cols in [10, 30, 8] {
            parser
                .screen_mut()
                .set_size(NonZeroU16::new(4).unwrap(), NonZeroU16::new(cols).unwrap());
            let history = build_history(parser.screen_mut(), usize::MAX);
            let mut client = vt100::Parser::new(
                NonZeroU16::new(40).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                100,
            );
            client.process(&history);
            let replayed = build_full_text(client.screen_mut());
            assert!(replayed.contains(line), "cols={cols}: {replayed:?}");
            assert!(build_full_text(parser.screen_mut()).contains(line));
            assert_eq!(
                client.screen().cell(0, 0).unwrap().fgcolor(),
                vt100::Color::Idx(1)
            );
            assert_eq!(parser.screen().scrollback(), 0);
        }
    }

    #[test]
    fn history_is_empty_on_alternate_screen_and_without_scrollback() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(5).unwrap(),
            NonZeroU16::new(20).unwrap(),
            10_000,
        );
        parser.process(b"just one line\r\n");
        assert!(build_history(parser.screen_mut(), usize::MAX).is_empty());

        for i in 1..=30 {
            parser.process(format!("line-{}\r\n", i).as_bytes());
        }
        parser.process(b"\x1b[?1049h");
        assert!(parser.screen().alternate_screen());
        assert!(build_history(parser.screen_mut(), usize::MAX).is_empty());
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn full_text_contains_scrollback_and_visible_screen_once() {
        let rows = 5u16;
        let cols = 20u16;
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            10_000,
        );
        for i in 1..=30 {
            parser.process(format!("line-{}\r\n", i).as_bytes());
        }

        let text = build_full_text(parser.screen_mut());
        let lines: Vec<&str> = text.split('\n').collect();

        // 30 newlines on a 5-row screen: lines 1..=26 scrolled off,
        // 27..=30 remain on the live screen. All must appear exactly once.
        assert_eq!(lines[0], "line-1");
        for i in 1..=30 {
            let needle = format!("line-{}", i);
            assert_eq!(
                lines.iter().filter(|l| **l == needle).count(),
                1,
                "{} should appear exactly once",
                needle
            );
        }
        // Offset is restored so later snapshots see the live screen.
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn full_text_rejoins_wrapped_lines_across_window_and_screen_boundaries() {
        // 4x10 screen. Two 15-char lines wrap across two rows each,
        // positioned so the first straddles a scrollback paging-window
        // boundary (scrollback rows 3-4) and the second straddles the
        // scrollback -> live-screen seam (last scrollback row -> live row 0).
        // Both exercise the `pending` handoff that a wrap contained in a
        // single window never reaches.
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(10).unwrap(),
            10_000,
        );
        for i in 1..=3 {
            parser.process(format!("s{}\r\n", i).as_bytes());
        }
        parser.process(b"ABCDEFGHIJKLMNO\r\n");
        for i in 1..=5 {
            parser.process(format!("f{}\r\n", i).as_bytes());
        }
        parser.process(b"PQRSTUVWXYZ1234\r\n");
        parser.process(b"g1\r\ng2\r\n");

        let text = build_full_text(parser.screen_mut());
        let lines: Vec<&str> = text.split('\n').collect();

        for needle in ["ABCDEFGHIJKLMNO", "PQRSTUVWXYZ1234"] {
            assert_eq!(
                lines.iter().filter(|l| **l == needle).count(),
                1,
                "wrapped line {} should be rejoined exactly once",
                needle
            );
        }
        // No split fragments left behind.
        assert!(!lines.contains(&"ABCDEFGHIJ"));
        assert!(!lines.contains(&"PQRSTUVWXY"));
    }

    #[test]
    fn full_text_on_alternate_screen_omits_scrollback() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(5).unwrap(),
            NonZeroU16::new(20).unwrap(),
            10_000,
        );
        for i in 1..=30 {
            parser.process(format!("line-{}\r\n", i).as_bytes());
        }
        parser.process(b"\x1b[?1049h");
        parser.process(b"alt-content");

        let text = build_full_text(parser.screen_mut());
        assert!(text.contains("alt-content"));
        assert!(!text.contains("line-1"));
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn full_text_ansi_preserves_history_wraps_and_plain_search_text() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(10).unwrap(),
            100,
        );
        for i in 1..=3 {
            parser.process(format!("s{i}\r\n").as_bytes());
        }
        parser.process(b"\x1b[31mABCDEFGHIJKLMNO\x1b[0m\r\n");
        for i in 1..=5 {
            parser.process(format!("f{i}\r\n").as_bytes());
        }
        parser.process(b"\x1b[1;38;2;10;20;30mPQRSTUVWXYZ1234\x1b[0m\r\ng1\r\ng2\r\n");
        let plain = build_full_text(parser.screen_mut());
        let ansi = super::build_full_text_with_ansi(parser.screen_mut(), true);
        assert_eq!(strip_sgr(&ansi), plain);
        assert_eq!(parser.screen().scrollback(), 0);
        for (needle, color, bold) in [
            ("ABCDEFGHIJKLMNO", vt100::Color::Idx(1), false),
            ("PQRSTUVWXYZ1234", vt100::Color::Rgb(10, 20, 30), true),
        ] {
            let line = ansi.lines().find(|line| strip_sgr(line) == needle).unwrap();
            let mut replay =
                vt100::Parser::new(NonZeroU16::new(2).unwrap(), NonZeroU16::new(40).unwrap(), 0);
            replay.process(line.as_bytes());
            for col in 0..15 {
                let cell = replay.screen().cell(0, col).unwrap();
                assert_eq!(cell.fgcolor(), color);
                assert_eq!(cell.bold(), bold);
            }
        }
    }

    #[test]
    fn full_text_ansi_preserves_unicode_and_attributes_without_extra_blanks() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(24).unwrap(),
            100,
        );
        parser
            .process("\x1b[1;2;3;4;7;38;5;196;48;2;1;2;3m日e\u{301}\x1b[0m  plain\r\n".as_bytes());
        // A styled empty gap followed by text must retain its background;
        // styled trailing blanks must not change the plain search text.
        parser.process(b"\x1b[44m\x1b[K\x1b[4GX\r\n\x1b[0mdefault");
        let ansi = super::build_full_text_with_ansi(parser.screen_mut(), true);
        assert_eq!(strip_sgr(&ansi), build_full_text(parser.screen_mut()));
        let mut replay =
            vt100::Parser::new(NonZeroU16::new(3).unwrap(), NonZeroU16::new(24).unwrap(), 0);
        replay.process(ansi.replace('\n', "\r\n").as_bytes());
        for (row, cols) in [(0, 10), (1, 4), (2, 7)] {
            for col in 0..cols {
                let original = parser.screen().cell(row, col).unwrap();
                let actual = replay.screen().cell(row, col).unwrap();
                assert_eq!(actual.contents().trim_end(), original.contents().trim_end());
                assert!(super::SgrState::from_cell(actual) == super::SgrState::from_cell(original));
            }
        }
    }

    #[test]
    fn full_text_ansi_keeps_resized_history_and_omits_it_in_alternate_screen() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(20).unwrap(),
            100,
        );
        parser.process(b"\x1b[32moriginal-wide-line\x1b[0m\r\na\r\nb\r\nc\r\n");
        parser
            .screen_mut()
            .set_size(NonZeroU16::new(3).unwrap(), NonZeroU16::new(8).unwrap());
        let ansi = super::build_full_text_with_ansi(parser.screen_mut(), true);
        assert_eq!(strip_sgr(&ansi), build_full_text(parser.screen_mut()));
        assert!(strip_sgr(&ansi).contains("original-wide-line"));
        assert!(ansi.contains("\x1b[32m"));
        parser.process(b"\x1b[?1049h\x1b[35malt");
        let alternate = super::build_full_text_with_ansi(parser.screen_mut(), true);
        assert_eq!(strip_sgr(&alternate), build_full_text(parser.screen_mut()));
        assert!(alternate.contains("\x1b[35malt"));
        assert!(!alternate.contains("original"));
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn full_text_ansi_matches_plain_text_through_wide_wraps_and_resizes() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(5).unwrap(),
            100,
        );
        for turn in 0..48 {
            let cols = [5, 2, 9, 1, 7, 4][turn % 6];
            parser
                .screen_mut()
                .set_size(NonZeroU16::new(3).unwrap(), NonZeroU16::new(cols).unwrap());
            parser.process("\x1b[31mABCD日e\u{301}\x1b[0m終\r\n".as_bytes());
            if turn % 5 == 0 {
                parser.process(b"\x1b[44m\x1b[K\x1b[0m\r\n");
            }
            let ansi = super::build_full_text_with_ansi(parser.screen_mut(), true);
            assert_eq!(
                strip_sgr(&ansi),
                build_full_text(parser.screen_mut()),
                "turn {turn}, width {cols}"
            );
            assert_eq!(parser.screen().scrollback(), 0);
        }
    }

    #[test]
    fn dump_screen_includes_rows_cells_and_attributes() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
        );
        parser.process(b"plain \x1b[31mred");

        let dump = dump_screen(parser.screen());
        assert_eq!(dump.size.rows, DEFAULT_TERMINAL_ROWS);
        assert_eq!(dump.size.cols, DEFAULT_TERMINAL_COLS);
        assert!(dump.rows[0].text.contains("plain red"));

        let red_cell = dump.rows[0]
            .cells
            .iter()
            .find(|cell| cell.col == 6)
            .expect("red cell should be present in dump");
        assert_eq!(red_cell.text, "r");
        assert!(matches!(red_cell.attrs.fg, super::ColorDump::Index(1)));
    }

    #[test]
    fn bytes_dump_uses_debuggable_escape_and_hex_forms() {
        let dump = BytesDump::new(b"\x1b[31m\r\n");
        assert_eq!(dump.len, 7);
        assert_eq!(dump.escaped, "\\e[31m\\r\\n");
        assert_eq!(dump.hex, "1b5b33316d0d0a");
    }

    #[test]
    fn snapshot_preserves_unhandled_osc_sequences() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\");
        parser.process(b"\x1b]1337;Custom=1\x1b\\");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot = String::from_utf8_lossy(&snapshot);

        assert!(!snapshot.contains("\x1b]8;;https://example.com\x1b\\"));
        assert!(!snapshot.contains("\x1b]8;;\x1b\\"));
        assert!(snapshot.contains("\x1b]1337;Custom=1\x1b\\"));
    }

    #[test]
    fn snapshot_drops_osc_color_queries() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;1;?\x1b\\");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot = String::from_utf8_lossy(&snapshot);

        assert!(!snapshot.contains("\x1b]10;?\x1b\\"));
        assert!(!snapshot.contains("\x1b]11;?\x1b\\"));
        assert!(!snapshot.contains("\x1b]4;1;?\x1b\\"));
    }

    #[test]
    fn osc_color_queries_do_not_queue_daemon_responses() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;1;?\x1b\\");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot = String::from_utf8_lossy(&snapshot);

        assert!(!snapshot.contains("rgb:"));
    }

    #[test]
    fn terminal_output_filter_strips_reply_generating_queries() {
        let mut filter = TerminalOutputFilter::default();
        let mut output = Vec::new();

        filter.filter(
            b"a\x1b]10;?\x1b\\b\x1b]11;?\x07c\x1b[c\x1b[>0cd",
            &mut output,
        );

        assert_eq!(output, b"abcd");
    }

    #[test]
    fn terminal_output_filter_handles_split_queries() {
        let mut filter = TerminalOutputFilter::default();
        let mut output = Vec::new();

        filter.filter(b"a\x1b]10", &mut output);
        assert_eq!(output, b"a");

        filter.filter(b";?\x1b\\b\x1b[", &mut output);
        assert_eq!(output, b"ab");

        filter.filter(b">cb", &mut output);
        assert_eq!(output, b"abb");
    }

    #[test]
    fn terminal_output_filter_output_can_exceed_input_chunk() {
        // A non-query OSC carried over from an earlier read flushes together
        // with the chunk that terminates it, so a single filter() call can
        // emit more bytes than it consumed. read_pty() must therefore append
        // to a growable Vec instead of writing back into the fixed read
        // buffer (doing the latter panicked on e.g. large OSC 52 payloads).
        let mut filter = TerminalOutputFilter::default();
        let mut output = Vec::new();

        let carryover = [b"\x1b]52;c;".as_slice(), &[b'A'; 128]].concat();
        filter.filter(&carryover, &mut output);
        assert!(output.is_empty());

        let tail = b"\x07x";
        filter.filter(tail, &mut output);
        assert!(output.len() > tail.len());
        assert_eq!(output, [carryover.as_slice(), tail].concat());
    }

    #[test]
    fn terminal_output_filter_preserves_non_query_controls() {
        let mut filter = TerminalOutputFilter::default();
        let mut output = Vec::new();

        filter.filter(b"\x1b]2;title\x1b\\\x1b[31mred", &mut output);

        assert_eq!(output, b"\x1b]2;title\x1b\\\x1b[31mred");
    }

    #[test]
    fn handled_sgr_is_not_added_to_passthrough_sequences() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[31mRED\x1b[m");

        assert!(parser.callbacks().passthrough_sequences.is_empty());
    }

    #[test]
    fn snapshot_preserves_decscusr_cursor_shape() {
        // Vim emits DECSCUSR when switching modes (e.g. ESC[6 q for bar cursor
        // in insert mode, ESC[2 q for block in normal mode).
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[6 q");

        assert!(parser.callbacks().passthrough_sequences.is_empty());
        assert_eq!(
            parser.screen().cursor_style(),
            vt100::CursorStyle::SteadyVerticalBar
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot = String::from_utf8_lossy(&snapshot);

        assert!(
            snapshot.contains("\x1b[6 q"),
            "DECSCUSR (ESC[6 q) should be preserved in snapshot"
        );
    }

    #[test]
    fn upstream_cursor_style_survives_canonical_replay_and_reset() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            100,
            SessionCallbacks::default(),
        );
        let mut replay = vt100::Parser::default();
        for (input, style, shape) in [
            (
                b"\x1b[6 q".as_slice(),
                vt100::CursorStyle::SteadyVerticalBar,
                6,
            ),
            (b"\x1b[0 q".as_slice(), vt100::CursorStyle::Default, 0),
            (
                b"\x1b[3 q".as_slice(),
                vt100::CursorStyle::BlinkUnderline,
                3,
            ),
            (b"\x1bc".as_slice(), vt100::CursorStyle::Default, 0),
        ] {
            parser.process(input);
            let mut view = build_canonical_view(parser.screen_mut(), 8, 3, None, 0);
            parser
                .callbacks()
                .append_canonical_tracked_state(&mut view, parser.screen());
            replay.process(&view);
            assert_eq!(replay.screen().cursor_style(), style);
            assert_eq!(
                parser.callbacks().dump(parser.screen()).cursor_shape,
                Some(shape)
            );
            replay.process(&build_snapshot(parser.screen(), parser.callbacks()));
            assert_eq!(replay.screen().cursor_style(), style);
        }
    }

    #[test]
    fn snapshot_preserves_cursor_blink_mode() {
        // AT&T 610: ESC[?12l disables cursor blink, ESC[?12h enables it.
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[?12l");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(
            snapshot_str.contains("\x1b[?12l"),
            "cursor blink disable (ESC[?12l) should be preserved in snapshot"
        );
    }

    #[test]
    fn snapshot_preserves_declrmm() {
        // DECLRMM: ESC[?69h enables left-right margin mode.
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[?69h");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(
            snapshot_str.contains("\x1b[?69h"),
            "DECLRMM (ESC[?69h) should be preserved in snapshot"
        );
    }

    #[test]
    fn snapshot_preserves_focus_tracking_and_synchronized_output() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[?1004h\x1b[?2026h");

        assert!(parser.callbacks().passthrough_sequences.is_empty());
        assert!(parser.callbacks().focus_tracking);
        assert!(parser.callbacks().synchronized_output);

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[?1004h"));
        assert!(snapshot_str.contains("\x1b[?2026h"));
    }

    #[test]
    fn snapshot_relies_on_vt100_for_tracked_input_modes() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(
            b"\x1b[?25l\x1b[?2004h\x1b[?1002h\x1b[?1006h\
              tracked by vt100",
        );

        assert!(
            parser.callbacks().passthrough_sequences.is_empty(),
            "vt100 handles cursor visibility, bracketed paste, and mouse modes"
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[?25l"));
        assert!(snapshot_str.contains("\x1b[?2004h"));
        assert!(snapshot_str.contains("\x1b[?1002h"));
        assert!(snapshot_str.contains("\x1b[?1006h"));
    }

    #[test]
    fn snapshot_preserves_kitty_keyboard_protocol_sequences() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        let mut screen = parser.screen().clone();
        let gt_params = [1u16];
        let eq_params = [5u16];

        {
            let callbacks = parser.callbacks_mut();
            vt100::Callbacks::unhandled_csi(
                callbacks,
                &mut screen,
                Some(b'>'),
                None,
                &[&gt_params],
                'u',
            );
            vt100::Callbacks::unhandled_csi(
                callbacks,
                &mut screen,
                Some(b'='),
                None,
                &[&eq_params],
                'u',
            );
            vt100::Callbacks::unhandled_csi(callbacks, &mut screen, Some(b'<'), None, &[], 'u');
        }

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(!snapshot_str.contains("\x1b[>1u"));
        assert!(!snapshot_str.contains("\x1b[=5u"));
        assert!(snapshot_str.contains("\x1b[<u\x1b[=0u"));
        assert_eq!(parser.callbacks().kitty_keyboard_states.main.flags, 0);
        assert!(parser
            .callbacks()
            .kitty_keyboard_states
            .main
            .stack
            .is_empty());
        assert_eq!(parser.callbacks().kitty_keyboard_states.alternate.flags, 0);
        assert!(parser
            .callbacks()
            .kitty_keyboard_states
            .alternate
            .stack
            .is_empty());
        assert_eq!(parser.callbacks().pending_da2_queries, 0);
    }

    #[test]
    fn snapshot_replays_kitty_keyboard_stack_and_current_flags() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[=3u\x1b[>7u");

        assert_eq!(parser.callbacks().kitty_keyboard_states.main.flags, 7);
        assert_eq!(
            parser.callbacks().kitty_keyboard_states.main.stack,
            VecDeque::from([3])
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[<u\x1b[=0u"));
        assert!(snapshot_str.contains("\x1b[>7u"));
        assert!(snapshot_str.contains("\x1b[=3;1u"));
    }

    #[test]
    fn kitty_keyboard_enhancement_modes_update_current_flags() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[=3u\x1b[=4;2u\x1b[=1;3u");

        assert_eq!(parser.callbacks().kitty_keyboard_states.main.flags, 6);
        assert!(parser
            .callbacks()
            .kitty_keyboard_states
            .main
            .stack
            .is_empty());

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[=6;1u"));
    }

    #[test]
    fn kitty_keyboard_pop_restores_previous_flags() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[=3u\x1b[>7u\x1b[>0u\x1b[<u");

        assert_eq!(parser.callbacks().kitty_keyboard_states.main.flags, 7);
        assert_eq!(
            parser.callbacks().kitty_keyboard_states.main.stack,
            VecDeque::from([3])
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[=3;1u"));
        assert!(snapshot_str.contains("\x1b[>7u"));
        assert!(!snapshot_str.contains("\x1b[>0u"));
    }

    #[test]
    fn snapshot_preserves_distinct_main_and_alternate_kitty_keyboard_states() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[=3u");
        parser.process(b"\x1b[?1049h");
        parser.process(b"\x1b[=9u\x1b[>12u");

        assert_eq!(parser.callbacks().kitty_keyboard_states.main.flags, 3);
        assert_eq!(parser.callbacks().kitty_keyboard_states.alternate.flags, 12);
        assert_eq!(
            parser.callbacks().kitty_keyboard_states.alternate.stack,
            VecDeque::from([9])
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[=3;1u\x1b[?1049h"));
        assert!(snapshot_str.contains("\x1b[?1049h\x1b[<u\x1b[=0u\x1b[=9;1u\x1b[>12u"));
    }

    #[test]
    fn kitty_keyboard_stack_depth_is_bounded() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );

        for idx in 0..(KittyKeyboardState::MAX_STACK_DEPTH as u32 + 5) {
            let seq = format!("\x1b[>{}u", idx);
            parser.process(seq.as_bytes());
        }

        let state = &parser.callbacks().kitty_keyboard_states.main;
        assert_eq!(state.stack.len(), KittyKeyboardState::MAX_STACK_DEPTH);
        assert_eq!(state.flags, KittyKeyboardState::MAX_STACK_DEPTH as u32 + 4);
        assert_eq!(state.stack.front().copied(), Some(4));
    }

    #[test]
    fn snapshot_replays_open_hyperlink_only() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b]8;;https://example.com\x1b\\link");

        assert_eq!(
            parser.callbacks().hyperlink_uri.as_deref(),
            Some("https://example.com")
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b]8;;https://example.com\x1b\\"));
    }

    #[test]
    fn snapshot_preserves_unhandled_sgr_subparams() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[4:3m\x1b[58:2:1:2:3m");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[4:3m"));
        assert!(snapshot_str.contains("\x1b[58:2:1:2:3m"));
    }

    #[test]
    fn snapshot_preserves_osc_52_clipboard_copy() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b]52;c;SGVsbG8=\x1b\\");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b]52;c;SGVsbG8=\x1b\\"));
    }

    #[test]
    fn snapshot_preserves_non_title_csi_t_sequences() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[14t\x1b[16t\x1b[18t");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        assert!(snapshot_str.contains("\x1b[14t"));
        assert!(snapshot_str.contains("\x1b[16t"));
        assert!(!snapshot_str.contains("\x1b[18t"));
        assert_eq!(
            parser.callbacks().terminal_responses,
            format!(
                "\x1b[8;{};{}t",
                DEFAULT_TERMINAL_ROWS, DEFAULT_TERMINAL_COLS
            )
            .as_bytes()
        );
    }

    #[test]
    fn snapshot_preserves_window_title_stack() {
        // Vim saves the original title on entry with ESC[22;0t, then sets its
        // own title. On exit it restores with ESC[23;0t.
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );

        // Set initial title, save it, then set a new title (Vim's title)
        parser.process(b"\x1b]2;original\x1b\\");
        parser.process(b"\x1b[22;0t");
        parser.process(b"\x1b]2;vim - file.txt\x1b\\");

        assert_eq!(
            parser.callbacks().window_title_stack,
            vec!["original"],
            "title stack should contain the saved title"
        );
        assert_eq!(
            parser.callbacks().window_title.as_deref(),
            Some("vim - file.txt"),
            "current title should be updated"
        );

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());
        let snapshot_str = String::from_utf8_lossy(&snapshot);

        // Snapshot must contain both: the stacked title with a save command,
        // and the current title.
        assert!(
            snapshot_str.contains("original"),
            "stacked title should appear in snapshot"
        );
        assert!(
            snapshot_str.contains("\x1b[22;0t"),
            "title save command should appear in snapshot"
        );
        assert!(
            snapshot_str.contains("vim - file.txt"),
            "current title should appear in snapshot"
        );
    }

    #[test]
    fn window_title_restore_pops_stack() {
        // ESC[23;0t restores the previously saved title.
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );

        parser.process(b"\x1b]2;original\x1b\\");
        parser.process(b"\x1b[22;0t");
        parser.process(b"\x1b]2;vim\x1b\\");
        parser.process(b"\x1b[23;0t");

        assert!(
            parser.callbacks().window_title_stack.is_empty(),
            "stack should be empty after restore"
        );
        assert_eq!(
            parser.callbacks().window_title.as_deref(),
            Some("original"),
            "title should be restored to original"
        );
    }

    #[test]
    fn snapshot_decscusr_comes_after_state_formatted() {
        // DECSCUSR must appear after state_formatted() output so it is not
        // overwritten by the cursor-positioning sequences that state_formatted()
        // emits at the end.
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(DEFAULT_TERMINAL_ROWS).unwrap(),
            NonZeroU16::new(DEFAULT_TERMINAL_COLS).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[6 q");

        let snapshot = build_snapshot(parser.screen(), parser.callbacks());

        // state_formatted() ends with a cursor-position sequence (ESC[...H or
        // similar). Find DECSCUSR and the last ESC occurrence before it to
        // confirm ordering.
        let decscusr_pos = snapshot
            .windows(5)
            .position(|w| w == b"\x1b[6 q")
            .expect("DECSCUSR not found");

        // ESC[H (home) or ESC[r;cH appears in state_formatted output.
        // Any ESC before decscusr_pos indicates state_formatted came first.
        let has_esc_before = snapshot[..decscusr_pos].contains(&0x1b);
        assert!(
            has_esc_before,
            "state_formatted() sequences should appear before DECSCUSR in snapshot"
        );
    }

    #[test]
    fn snapshot_text_rows_include_visible_screen_contents() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"hello\r\nworld");

        assert_eq!(build_snapshot_text(parser.screen()), "hello\nworld\n");
    }

    #[test]
    fn snapshot_ansi_plain_text_matches_plain_snapshot() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"hello\r\nworld");

        let ansi = build_snapshot_ansi(parser.screen());
        // No escape sequences for unstyled text: output is identical to plain.
        assert_eq!(ansi, "hello\nworld\n");
    }

    #[test]
    fn snapshot_ansi_preserves_colors_and_attributes() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(24).unwrap(),
            1000,
            SessionCallbacks::default(),
        );

        parser.process(b"\x1b[31mred");
        parser.process(b"\x1b[1mbold");
        parser.process(b"\x1b[38;2;10;20;30m true");
        parser.process(b"\x1b[48;5;42mcolor");
        parser.process(b"\x1b[0mplain");
        parser.process(b"\r\n\x1b[36mcyan");

        let ansi = build_snapshot_ansi(parser.screen());
        let lines: Vec<&str> = ansi.lines().collect();

        let line0 = lines[0];
        assert!(line0.contains("\x1b[31mred"));
        // Bold inherits the active red foreground.
        assert!(line0.contains("\x1b[1mbold"));
        // Truecolor foreground.
        assert!(line0.contains("\x1b[38;2;10;20;30m"));
        // Indexed background.
        assert!(line0.contains("\x1b[48;5;42m"));
        // Reset back to plain.
        assert!(line0.contains("plain"));
        assert!(line0.ends_with("plain") || line0.contains("\x1b[0m"));

        let line1 = lines[1];
        assert!(line1.contains("\x1b[36mcyan"));

        // Plain-text extraction (stripping SGR codes) must equal the plain snapshot.
        let stripped = strip_sgr(&ansi);
        assert_eq!(stripped, build_snapshot_text(parser.screen()));
    }

    #[test]
    fn snapshot_ansi_emits_diff_only_when_state_changes() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(20).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        parser.process(b"\x1b[32maaaa\x1b[32mbbbb");

        let ansi = build_snapshot_ansi(parser.screen());
        // One SGR sequence for the whole run, not one per cell.
        let count = ansi.matches("\x1b[32m").count();
        assert_eq!(count, 1);
        assert_eq!(strip_sgr(&ansi), "aaaabbbb\n");
    }

    #[test]
    fn snapshot_ansi_preserves_intensity_transitions() {
        let mut parser =
            vt100::Parser::new(NonZeroU16::new(1).unwrap(), NonZeroU16::new(8).unwrap(), 0);
        parser.process(b"\x1b[2md\x1b[1mb\x1b[2md");

        let mut replay =
            vt100::Parser::new(NonZeroU16::new(1).unwrap(), NonZeroU16::new(8).unwrap(), 0);
        replay.process(build_snapshot_ansi(parser.screen()).as_bytes());

        for col in 0..3 {
            let expected = parser.screen().cell(0, col).unwrap();
            let actual = replay.screen().cell(0, col).unwrap();
            assert_eq!(actual.bold(), expected.bold(), "bold at column {col}");
            assert_eq!(actual.dim(), expected.dim(), "dim at column {col}");
        }
    }

    #[test]
    fn snapshot_ansi_resets_attributes_before_padding_gaps() {
        let mut parser =
            vt100::Parser::new(NonZeroU16::new(1).unwrap(), NonZeroU16::new(8).unwrap(), 0);
        parser.process(b"\x1b[41mA\x1b[0m\x1b[3CB");

        let mut replay =
            vt100::Parser::new(NonZeroU16::new(1).unwrap(), NonZeroU16::new(8).unwrap(), 0);
        replay.process(build_snapshot_ansi(parser.screen()).as_bytes());

        assert_eq!(replay.screen().contents(), parser.screen().contents());
        for col in 0..5 {
            assert_eq!(
                replay.screen().cell(0, col).unwrap().bgcolor(),
                parser.screen().cell(0, col).unwrap().bgcolor(),
                "background at column {col}",
            );
        }
    }

    #[test]
    fn snapshot_ansi_pads_to_styled_background_width() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(6).unwrap(),
            1000,
            SessionCallbacks::default(),
        );
        // A background-colored region extending to the full row width.
        parser.process(b"\x1b[41m\x1b[K");

        let ansi = build_snapshot_ansi(parser.screen());
        assert_eq!(strip_sgr(&ansi), "      \n");
    }

    /// Remove SGR escape sequences from an ANSI snapshot, returning the plain text.
    fn strip_sgr(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
}
