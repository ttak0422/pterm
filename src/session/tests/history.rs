use super::{replay_contents, strip_sgr};
use crate::session::{build_full_text, build_full_text_with_ansi, build_history, SgrState};
use std::num::NonZeroU16;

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
    let ansi = build_full_text_with_ansi(parser.screen_mut(), true);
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
    parser.process("\x1b[1;2;3;4;7;38;5;196;48;2;1;2;3m日e\u{301}\x1b[0m  plain\r\n".as_bytes());
    // A styled empty gap followed by text must retain its background;
    // styled trailing blanks must not change the plain search text.
    parser.process(b"\x1b[44m\x1b[K\x1b[4GX\r\n\x1b[0mdefault");
    let ansi = build_full_text_with_ansi(parser.screen_mut(), true);
    assert_eq!(strip_sgr(&ansi), build_full_text(parser.screen_mut()));
    let mut replay =
        vt100::Parser::new(NonZeroU16::new(3).unwrap(), NonZeroU16::new(24).unwrap(), 0);
    replay.process(ansi.replace('\n', "\r\n").as_bytes());
    for (row, cols) in [(0, 10), (1, 4), (2, 7)] {
        for col in 0..cols {
            let original = parser.screen().cell(row, col).unwrap();
            let actual = replay.screen().cell(row, col).unwrap();
            assert_eq!(actual.contents().trim_end(), original.contents().trim_end());
            assert!(SgrState::from_cell(actual) == SgrState::from_cell(original));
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
    let ansi = build_full_text_with_ansi(parser.screen_mut(), true);
    assert_eq!(strip_sgr(&ansi), build_full_text(parser.screen_mut()));
    assert!(strip_sgr(&ansi).contains("original-wide-line"));
    assert!(ansi.contains("\x1b[32m"));
    parser.process(b"\x1b[?1049h\x1b[35malt");
    let alternate = build_full_text_with_ansi(parser.screen_mut(), true);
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
        let ansi = build_full_text_with_ansi(parser.screen_mut(), true);
        assert_eq!(
            strip_sgr(&ansi),
            build_full_text(parser.screen_mut()),
            "turn {turn}, width {cols}"
        );
        assert_eq!(parser.screen().scrollback(), 0);
    }
}
