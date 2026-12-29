mod history;

use super::{
    build_cached_canonical_view, build_canonical_view, build_full_text, build_snapshot,
    build_snapshot_ansi, build_snapshot_text, dump_screen, push_view_history, BytesDump,
    KittyKeyboardState, Session, SessionCallbacks, TerminalOutputFilter,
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
    let update =
        build_cached_canonical_view(source.screen_mut(), 100, 80, Some(false), 1, &mut None, &[]);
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
    let first = build_cached_canonical_view(source.screen_mut(), 12, 4, None, 0, &mut cache, &[]);
    actual.process(&first);
    assert_eq!(count_sequence(&first, b"\x1b[2J"), 1);
    let unchanged =
        build_cached_canonical_view(source.screen_mut(), 12, 4, Some(false), 0, &mut cache, &[]);
    assert!(unchanged.is_empty());
    source.process(b"\x1b[2;2H\x1b[?1h\x1b[?25l");
    let cursor =
        build_cached_canonical_view(source.screen_mut(), 12, 4, Some(false), 0, &mut cache, &[]);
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
    let update =
        build_cached_canonical_view(source.screen_mut(), 12, 6, Some(false), 1, &mut cache, &[]);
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
        let frame =
            build_cached_canonical_view(source.screen_mut(), 24, 10, previous, 0, &mut cache, &[]);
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
                source.process(format!("\x1b[{row};1Hrow {row:02} {}", "x".repeat(100)).as_bytes());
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
    let input = std::fs::read(std::env::var("PTERM_TUI_CAPTURE").expect("capture path")).unwrap();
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
        let after =
            build_cached_canonical_view(source.screen_mut(), 120, 40, previous, 0, &mut cache, &[]);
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
    println!(
        "capture_chunks={chunks} [frames, bytes, full_clears, row_paints] before={:?} after={:?}",
        totals[0], totals[1]
    );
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
    callbacks.push_terminal_response(&vec![b'x'; SessionCallbacks::MAX_TERMINAL_RESPONSE_BYTES]);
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
            client.process(format!("\x1b[{};1H{}", row, "x".repeat(usize::from(cols))).as_bytes());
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
