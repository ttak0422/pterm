use super::*;
use crate::session::Session;
use std::time::{Duration, Instant};

#[test]
fn context_is_opt_in_and_does_not_send_terminal_data() {
    let dir = std::env::temp_dir().join(format!("pterm-context-{}", std::process::id()));
    let session = Session::new("context".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    server.refresh_context();
    assert!(server.last_context_refresh.is_none());

    server.clients.get_mut(&0).unwrap().recv_buf = proto::encode(
        proto::client::SUBSCRIBE_CONTEXT,
        &[proto::context_fields::CWD],
    );
    server.process_client_recv_buf(0).unwrap();
    assert!(server.clients[&0].diagnostic);
    assert!(!server.clients[&0].pending_snapshot);
    server.refresh_context();
    let mut bytes = vec![0; 16 * 1024 + proto::HEADER_SIZE];
    let size = client.read(&mut bytes).unwrap();
    bytes.truncate(size);
    let frames = proto::decode_frames(&mut bytes, proto::MAX_CONTEXT_PAYLOAD).unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].msg_type, proto::server::CONTEXT);
    let value: serde_json::Value = serde_json::from_slice(&frames[0].payload).unwrap();
    assert!(value["foreground"].is_null());

    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn context_queues_only_changed_subscribed_fields_and_initial_state() {
    let dir = std::env::temp_dir().join(format!("pterm-context-diffs-{}", std::process::id()));
    let session =
        Session::new("context-diffs".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let subscribe = |server: &mut Server, id, mask| {
        let socket = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
        server.accept_client().unwrap();
        let client: &mut Client = server.clients.get_mut(&id).unwrap();
        client.context_fields = mask;
        socket
    };
    let _cwd = subscribe(&mut server, 0, proto::context_fields::CWD);
    let _fg = subscribe(&mut server, 1, proto::context_fields::FOREGROUND);
    let _both = subscribe(&mut server, 2, proto::context_fields::ALL);

    let mut state = ContextSnapshot {
        cwd: Some("/a".into()),
        foreground: Some("tig".into()),
    };
    assert!(server.publish_context(&state));
    for client in server.clients.values_mut() {
        assert_eq!(client.send_buf.frames.len(), 1);
        client.send_buf.clear_unsent();
    }
    assert!(!server.publish_context(&state));
    let _new = subscribe(&mut server, 3, proto::context_fields::ALL);
    assert!(server.publish_context(&state));
    assert!(server.clients[&0].send_buf.is_empty());
    assert!(server.clients[&1].send_buf.is_empty());
    assert!(server.clients[&2].send_buf.is_empty());
    assert_eq!(server.clients[&3].send_buf.frames.len(), 1);

    state.foreground = None;
    assert!(server.publish_context(&state));
    assert!(server.clients[&0].send_buf.is_empty());
    assert_eq!(server.clients[&1].send_buf.frames.len(), 1);
    assert_eq!(server.clients[&2].send_buf.frames.len(), 1);
    assert_eq!(
        server.clients[&3].send_buf.frames.len(),
        1,
        "stale frame was not replaced"
    );

    for client in server.clients.values_mut() {
        client.send_buf.clear_unsent();
    }
    state.cwd = Some("/b".into());
    assert!(server.publish_context(&state));
    assert_eq!(server.clients[&0].send_buf.frames.len(), 1);
    assert!(server.clients[&1].send_buf.is_empty());
    assert_eq!(server.clients[&2].send_buf.frames.len(), 1);

    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn synchronized_view_gate_coalesces_frames_and_preserves_resets() {
    let mut deferred = None;
    assert_eq!(
        ready_canonical_view(&mut deferred, false, false),
        Some(false)
    );
    assert_eq!(ready_canonical_view(&mut deferred, true, false), None);
    assert_eq!(deferred, Some(false));
    assert_eq!(ready_canonical_view(&mut deferred, true, true), None);
    assert_eq!(ready_canonical_view(&mut deferred, true, false), None);
    assert_eq!(deferred, Some(true));
    assert_eq!(
        ready_canonical_view(&mut deferred, false, false),
        Some(true)
    );
    assert_eq!(deferred, None);
    assert_eq!(
        ready_canonical_view(&mut deferred, false, false),
        Some(false)
    );
}

#[test]
fn split_application_redraw_keeps_previous_render_until_complete() {
    let mut session =
        Session::new("split-redraw".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut deferred = None;
    let mut frames = Vec::new();
    for chunk in [
        b"old".as_slice(),
        b"\x1b[?2026h\x1b[2J",
        b"\x1b[Hnew",
        b"\x1b[?2026l",
    ] {
        session.process_test_output(chunk);
        if ready_canonical_view(&mut deferred, session.synchronized_output(), false).is_some() {
            frames.push(session.canonical_view(80, 24, Some(false), 0, &mut None));
        }
    }
    assert_eq!(
        frames.len(),
        2,
        "never publish the erase or incomplete redraw"
    );
    let mut renderer = vt100::Parser::new(
        std::num::NonZeroU16::new(24).unwrap(),
        std::num::NonZeroU16::new(80).unwrap(),
        100,
    );
    renderer.process(&frames[0]);
    assert_eq!(renderer.screen().contents(), "old");
    renderer.process(&frames[1]);
    assert_eq!(renderer.screen().contents(), "new");
    assert_eq!(renderer.screen().scrollback(), 0);
}

#[test]
fn full_text_optional_ansi_preserves_plain_requests_and_history() {
    let dir = std::env::temp_dir().join(format!("pterm-grep-query-{}", std::process::id()));
    let session = Session::new("grep-query".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    for i in 1..=30 {
        server
            .session
            .process_test_output(format!("\x1b[31mline-{i}\x1b[0m\r\n").as_bytes());
    }
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    let mut received = Vec::new();
    for ansi in [false, true, false] {
        let flags = [proto::full_text_flags::ANSI];
        client
            .write_all(&proto::encode(
                proto::client::FULL_TEXT,
                if ansi { &flags } else { &[] },
            ))
            .unwrap();
        server.handle_client_data(0, &mut [0; 4096]).unwrap();
        let frames = read_frames_until(&mut client, &mut received, |frame| {
            frame.msg_type == proto::server::FULL_TEXT
        });
        let text = String::from_utf8(frames.last().unwrap().payload.clone()).unwrap();
        assert!(text.contains("line-1") && text.contains("line-30"));
        assert_eq!(text.contains("\x1b[31m"), ansi);
        assert!(server.clients[&0].diagnostic);
    }
}

#[test]
fn managed_synchronized_redraw_never_publishes_partial_views() {
    let dir = std::env::temp_dir().join(format!("pterm-sync-view-{}", std::process::id()));
    let session = Session::new("sync-view".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    client
        .write_all(&proto::encode(
            proto::client::HELLO,
            &proto::encode_hello(proto::PROTO_VERSION, proto::hello_flags::CANONICAL_VIEW),
        ))
        .unwrap();
    client
        .write_all(&proto::encode(
            proto::client::VIEW_SIZE,
            &proto::encode_resize(80, 24),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let mut received = Vec::new();
    read_frames_until(&mut client, &mut received, |f| {
        f.msg_type == proto::server::VIEW
    });

    // Model separate PTY readiness events, including a split mode marker.
    // The old implementation publishes a blank view after the erase and
    // a half-drawn view after the next write, despite the app's DEC 2026.
    for chunk in [b"\x1b[?202".as_slice(), b"6h\x1b[2J", b"\x1b[Hcomplete"] {
        server.session.process_test_output(chunk);
        server.pending_pty_output.extend_from_slice(chunk);
        server.flush_pty_output();
        if server.session.synchronized_output() {
            assert!(server.clients[&0].deferred_view.is_some());
        }
        // A split marker does not change visible state. Neither that
        // no-op nor an application-synchronized partial view is sent.
        client.set_nonblocking(true).unwrap();
        assert_eq!(
            client.read(&mut [0; 4096]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        client.set_nonblocking(false).unwrap();
        assert!(
            server.pending_pty_output.is_empty(),
            "raw output must not accumulate"
        );
    }
    // Explicit redraw/resize requests must retain their reset semantics,
    // rather than exposing an in-progress frame or losing replacement.
    server.send_view_to_client(0, true);
    assert_eq!(server.clients[&0].deferred_view, Some(true));
    server.session.process_test_output(b"\x1b[?2026l");
    server.pending_pty_output.extend_from_slice(b"\x1b[?2026l");
    server.flush_pty_output();
    let frames = read_frames_until(&mut client, &mut received, |f| {
        f.msg_type == proto::server::VIEW
    });
    let view = &frames.last().unwrap().payload;
    assert_eq!(view[0], 1);
    assert!(view[1..].starts_with(b"\x1b[?2026h"));
    assert!(view.ends_with(b"\x1b[?2026l"));
    assert!(String::from_utf8_lossy(view).contains("complete"));
    assert_eq!(server.clients[&0].deferred_view, None);

    // Missing end markers are released even with no further PTY output.
    server
        .session
        .process_test_output(b"\x1b[?2026h\x1b[Htimeout");
    server.pending_pty_output.extend_from_slice(b"output");
    server.flush_pty_output();
    let deadline = server.session.synchronized_output_deadline().unwrap();
    server.session.expire_synchronized_output(deadline);
    server.flush_deferred_views();
    let frames = read_frames_until(&mut client, &mut received, |f| {
        f.msg_type == proto::server::VIEW
    });
    assert!(String::from_utf8_lossy(&frames.last().unwrap().payload).contains("timeout"));
    assert_eq!(server.clients[&0].deferred_view, None);

    // Exit must release the final view before EXIT, without the timeout.
    server.session.process_test_output(b"\x1b[?2026hfinal");
    server.send_view_to_client(0, false);
    server.session.finish_synchronized_output();
    server.flush_deferred_views();
    read_frames_until(&mut client, &mut received, |f| {
        f.msg_type == proto::server::VIEW
    });
    assert!(!server.session.synchronized_output());
}

#[test]
fn canonical_view_size_is_independent_and_managed_output_is_not_raw() {
    let dir = std::env::temp_dir().join(format!("pterm-canonical-view-{}", std::process::id()));
    let session = Session::new(
        "canonical-view".into(),
        "sh",
        &["sh", "-c", "exec sleep 30"],
    )
    .unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    client
        .write_all(&proto::encode(
            proto::client::HELLO,
            &proto::encode_hello(
                proto::PROTO_VERSION,
                proto::hello_flags::CANONICAL_VIEW | proto::hello_flags::REQUEST_HISTORY,
            ),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    assert!(server.clients[&0].pending_snapshot);
    assert!(server.clients[&0].send_buf.is_empty());

    // The native renderer can be larger than the bounded canonical PTY.
    client
        .write_all(&proto::encode(
            proto::client::VIEW_SIZE,
            &proto::encode_resize(1024, 300),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let mut recv_buf = Vec::new();
    let initial = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    assert_eq!(initial[0].msg_type, proto::server::HELLO_ACK);
    assert_eq!(initial.last().unwrap().payload[0], 1);
    let original_size =
        serde_json::to_value(server.session.dump()).unwrap()["screen"]["size"].clone();

    // An independently sized passive view must never resize the shell.
    client
        .write_all(&proto::encode(
            proto::client::VIEW_SIZE,
            &proto::encode_resize(50, 10),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    assert_eq!(
        serde_json::to_value(server.session.dump()).unwrap()["screen"]["size"],
        original_size
    );

    client
        .write_all(&proto::encode(
            proto::client::RESIZE,
            &proto::encode_resize(70, 20),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let resized = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    assert!(resized
        .iter()
        .all(|frame| frame.msg_type != proto::server::RESIZE_ACK));
    assert_eq!(resized.last().unwrap().payload[0], 1);
    assert_eq!(server.clients[&0].view_size, Some((50, 10)));
    let size = serde_json::to_value(server.session.dump()).unwrap();
    assert_eq!(size["screen"]["size"]["cols"], 70);
    assert_eq!(size["screen"]["size"]["rows"], 20);

    server.session.process_test_output(b"canonical change");
    server
        .pending_pty_output
        .extend_from_slice(b"RAW-OUTPUT-MUST-NOT-LEAK");
    server.flush_pty_output();
    let update = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    assert!(update
        .iter()
        .all(|frame| frame.msg_type != proto::server::OUTPUT));
    let view = update
        .iter()
        .find(|frame| frame.msg_type == proto::server::VIEW)
        .unwrap();
    assert_eq!(view.payload[0], 0);
    assert!(!String::from_utf8_lossy(&view.payload).contains("RAW-OUTPUT-MUST-NOT-LEAK"));

    // Ordinary no-op flushes produce no VIEW, but explicit recovery
    // and re-negotiation still repaint and acknowledge their requests.
    server.send_view_to_client(0, false);
    client.set_nonblocking(true).unwrap();
    assert_eq!(
        client.read(&mut [0; 4096]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    client.set_nonblocking(false).unwrap();
    client
        .write_all(&proto::encode(proto::client::REDRAW, &[]))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let redraw = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    let view = redraw.last().unwrap();
    assert_eq!(view.payload[0], 0, "redraw must not replace history");
    assert!(view.payload.windows(4).any(|bytes| bytes == b"\x1b[2J"));
    client
        .write_all(&proto::encode(
            proto::client::HELLO,
            &proto::encode_hello(proto::PROTO_VERSION, proto::hello_flags::CANONICAL_VIEW),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    server.send_view_to_client(0, false);
    let renegotiated = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::VIEW
    });
    assert_eq!(renegotiated[0].msg_type, proto::server::HELLO_ACK);

    // Reclaiming focus at the same dimensions must not reset history or
    // emit a replacement VIEW. Normal-mode cursors live in that history.
    client
        .write_all(&proto::encode(
            proto::client::RESIZE,
            &proto::encode_resize(70, 20),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    client.set_nonblocking(true).unwrap();
    assert_eq!(
        client.read(&mut [0; 4096]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    client.set_nonblocking(false).unwrap();

    // One-shot authority changes acknowledge only their own completed
    // SET_SIZE, never a previous unsolicited snapshot or PTY update.
    client
        .write_all(&proto::encode(
            proto::client::SET_SIZE,
            &proto::encode_resize(60, 15),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let acknowledged = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::RESIZE_ACK
    });
    assert_eq!(acknowledged.len(), 1);
    assert_eq!(acknowledged[0].msg_type, proto::server::RESIZE_ACK);
    assert_eq!(acknowledged[0].payload, proto::encode_resize(60, 15));
    // A no-op SET_SIZE must still acknowledge completion to its caller.
    client
        .write_all(&proto::encode(
            proto::client::SET_SIZE,
            &proto::encode_resize(60, 15),
        ))
        .unwrap();
    server.handle_client_data(0, &mut [0; 4096]).unwrap();
    let repeated = read_frames_until(&mut client, &mut recv_buf, |frame| {
        frame.msg_type == proto::server::RESIZE_ACK
    });
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].payload, proto::encode_resize(60, 15));
    let size = serde_json::to_value(server.session.dump()).unwrap();
    assert_eq!(size["screen"]["size"]["cols"], 60);
    assert_eq!(size["screen"]["size"]["rows"], 15);
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn oversized_request_disconnects_only_its_sender() {
    let dir = std::env::temp_dir().join(format!("pterm-large-request-{}", std::process::id()));
    let session =
        Session::new("large-request".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let socket = dir.join("socket");
    let worker = std::thread::spawn(move || server.run());
    let mut bad = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    bad.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut header = vec![proto::client::INPUT];
    header.extend_from_slice(&((proto::MAX_CLIENT_PAYLOAD + 1) as u32).to_le_bytes());
    bad.write_all(&header).unwrap();
    let closed = bad.read(&mut [0; 1]);

    let mut query = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    query
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    query
        .write_all(&proto::encode(proto::client::SNAPSHOT_TEXT, &[]))
        .unwrap();
    let frames = read_frames_until(&mut query, &mut Vec::new(), |frame| {
        frame.msg_type == proto::server::SNAPSHOT_TEXT
    });
    std::fs::remove_file(&socket).unwrap();
    worker.join().unwrap().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        closed.unwrap(),
        0,
        "oversized sender was not disconnected on its header"
    );
    assert!(frames
        .iter()
        .any(|frame| frame.msg_type == proto::server::SNAPSHOT_TEXT));
}

#[test]
fn output_backlog_is_bounded_and_other_clients_keep_their_frames() {
    let dir = std::env::temp_dir().join(format!("pterm-output-limit-{}", std::process::id()));
    let session = Session::new("output-limit".into(), "sh", &["sh", "-c", "exit 0"]).unwrap();
    let mut server = Server::new(&dir, session).unwrap();
    let _slow = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    server.accept_client().unwrap();
    let mut healthy = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    healthy
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();

    let chunk = proto::encode(proto::server::OUTPUT, &vec![b'x'; 1024 * 1024]);
    let slow = server.clients.get_mut(&0).unwrap();
    for _ in 0..=MAX_CLIENT_SEND_BYTES / chunk.len() {
        slow.queue_frame(&chunk);
        assert!(slow.send_buf.pending_bytes() <= MAX_CLIENT_SEND_BYTES);
    }
    assert!(slow.send_overflowed);
    let retained = slow.send_buf.pending_bytes();
    slow.queue_frame(&chunk);
    assert_eq!(slow.send_buf.pending_bytes(), retained);

    let healthy_client = server.clients.get_mut(&1).unwrap();
    healthy_client.queue_frame(&proto::encode(proto::server::HISTORY, b"history\r\n"));
    healthy_client.queue_frame(&proto::encode(proto::server::STATE_SYNC, b"screen"));
    server.flush_all_clients();
    assert!(!server.clients.contains_key(&0));
    assert!(server.clients.contains_key(&1));
    let frames = read_frames_until(&mut healthy, &mut Vec::new(), |frame| {
        frame.msg_type == proto::server::STATE_SYNC
    });
    assert_eq!(
        frames.iter().map(|f| f.msg_type).collect::<Vec<_>>(),
        vec![proto::server::HISTORY, proto::server::STATE_SYNC]
    );
    assert_eq!(frames[0].payload, b"history\r\n");
    assert_eq!(frames[1].payload, b"screen");
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn client_read_drains_all_available_bytes() {
    let dir = std::env::temp_dir().join(format!("pterm-client-drain-{}", std::process::id()));
    let session = Session::new("client-drain".into(), "sh", &["sh", "-c", "exit 0"])
        .expect("failed to spawn test session");
    let mut server = Server::new(&dir, session).unwrap();
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    server.accept_client().unwrap();
    client
        .write_all(&proto::encode(
            proto::client::HELLO,
            &proto::encode_hello(proto::PROTO_VERSION, proto::hello_flags::REQUEST_HISTORY),
        ))
        .unwrap();

    // One readiness notification must consume even a frame larger than
    // the read buffer: edge-triggered polling need not notify us again.
    server.handle_client_data(0, &mut [0; 3]).unwrap();
    let received = &server.clients[&0];
    assert_eq!(received.proto, proto::PROTO_VERSION);
    assert!(received.wants_history);
    assert!(received.recv_buf.is_empty());

    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn server_creation_preserves_existing_socket() {
    let dir = std::env::temp_dir().join(format!("pterm-existing-socket-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let session = Session::new("existing-socket".into(), "sh", &["sh", "-c", "exit 0"])
        .expect("failed to spawn test session");

    let result = Server::new(&dir, session);
    assert!(matches!(result, Err(ref e) if e.kind() == io::ErrorKind::AddrInUse));
    let _client = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
    assert!(
        listener.accept().is_ok(),
        "existing listener must remain reachable"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shutdown_preserves_replacement_socket() {
    let dir = std::env::temp_dir().join(format!("pterm-replaced-socket-{}", std::process::id()));
    let session = Session::new("replaced-socket".into(), "sh", &["sh", "-c", "exit 0"])
        .expect("failed to spawn test session");
    let mut server = Server::new(&dir, session).unwrap();
    let socket_path = dir.join("socket");
    std::fs::remove_file(&socket_path).unwrap();
    let replacement = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    replacement.set_nonblocking(true).unwrap();

    server.run().unwrap();
    assert!(socket_path.exists(), "shutdown removed replacement socket");
    drop(server);
    let _client = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
    assert!(replacement.accept().is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn child_exit_drains_final_output_before_exit_frame() {
    let dir = std::env::temp_dir().join(format!("pterm-final-output-{}", std::process::id()));
    let session = Session::new(
        "final-output".into(),
        "sh",
        &["sh", "-c", "printf 'final output'; exec sleep 30"],
    )
    .expect("failed to spawn test session");
    let mut server = Server::new(&dir, session).unwrap();
    let mut client = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    server.clients.get_mut(&0).unwrap().pending_snapshot = false;

    // Simulate child exit becoming visible after the current readiness
    // batch: the final bytes are in the PTY, but no read event is delivered.
    let mut events = Events::with_capacity(4);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        server
            .poll
            .poll(&mut events, Some(Duration::from_millis(50)))
            .unwrap();
        if events
            .iter()
            .any(|event| event.token() == PTY_BASE && event.is_readable())
        {
            break;
        }
        assert!(Instant::now() < deadline, "child did not produce output");
    }
    let fd = server.session.master_fd();
    server
        .poll
        .registry()
        .deregister(&mut mio::unix::SourceFd(&fd))
        .unwrap();
    // Inject the exit observation without depending on OS-specific PTY
    // close behavior (macOS can wait for unread output before closing).
    server.session.simulate_child_exit(23);
    let server_thread = std::thread::spawn(move || server.run());
    let frames = read_frames_until(&mut client, &mut Vec::new(), |frame| {
        frame.msg_type == proto::server::EXIT
    });
    drop(client);
    server_thread.join().unwrap().unwrap();
    std::fs::remove_dir_all(dir).unwrap();

    let output: Vec<u8> = frames
        .iter()
        .take_while(|frame| frame.msg_type != proto::server::EXIT)
        .filter(|frame| frame.msg_type == proto::server::OUTPUT)
        .flat_map(|frame| frame.payload.iter().copied())
        .collect();
    assert_eq!(output, b"final output");
    assert_eq!(
        frames.last().map(|frame| frame.msg_type),
        Some(proto::server::EXIT)
    );
}

#[test]
fn blocked_pty_input_is_bounded_and_does_not_block_queries() {
    use nix::sys::signal::{kill, Signal};

    let dir = std::env::temp_dir().join(format!("pterm-input-backlog-{}", std::process::id()));
    let session = Session::new(
        "input-backlog".into(),
        "sh",
        &["sh", "-c", "stty raw -echo; exec sleep 30"],
    )
    .unwrap();
    let pid = session.child_pid();
    let mut server = Server::new(&dir, session).unwrap();
    let _writer = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    server.accept_client().unwrap();
    let mut query = std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap();
    query
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    server.accept_client().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.session.echo_enabled().unwrap() {
        assert!(Instant::now() < deadline, "child did not enter raw mode");
        std::thread::sleep(Duration::from_millis(10));
    }

    let input = proto::encode(
        proto::client::INPUT,
        &vec![b'x'; MAX_PENDING_PTY_INPUT_BYTES],
    );
    server.clients.get_mut(&0).unwrap().recv_buf = input.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let writer_thread = std::thread::spawn(move || {
        let result = server.process_client_recv_buf(0);
        tx.send((server, result)).ok();
    });
    let received = rx.recv_timeout(Duration::from_secs(2));
    if received.is_err() {
        // Keep this regression bounded even if a blocking write loop returns.
        let _ = kill(pid, Signal::SIGKILL);
    }
    writer_thread.join().unwrap();
    let (mut server, result) = received.expect("PTY input blocked the event loop");
    result.unwrap();
    let pending = server.pending_pty_input.pending_bytes();
    assert!(pending > 0, "test did not fill the PTY input buffer");

    server.clients.get_mut(&0).unwrap().recv_buf = input;
    assert_eq!(
        server.process_client_recv_buf(0).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(server.pending_pty_input.pending_bytes(), pending);
    server.clients.get_mut(&1).unwrap().recv_buf = proto::encode(proto::client::DUMP, &[]);
    assert!(server.process_client_recv_buf(1).unwrap());
    server.flush_all_clients();
    let frames = read_frames_until(&mut query, &mut Vec::new(), |frame| {
        frame.msg_type == proto::server::DUMP
    });
    let _ = kill(pid, Signal::SIGKILL);
    let _ = nix::sys::wait::waitpid(pid, None);
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(frames
        .iter()
        .any(|frame| frame.msg_type == proto::server::DUMP));
}

/// Regression test: a RESIZE arriving while a client's outbound frame is
/// only partially written to the socket must not corrupt the frame stream.
///
/// The daemon replaces each client's send queue on RESIZE so stale-size
/// frames don't precede the fresh snapshot. If that replacement discards
/// the unwritten remainder of a frame whose header is already on the wire,
/// the client-side decoder desyncs permanently and the terminal freezes
/// (observed as "scrolling stops working after splitting the window").
#[test]
fn resize_during_output_backlog_keeps_frame_stream_valid() {
    let dir = std::env::temp_dir().join(format!("pterm-server-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    // Emit ~2MiB quickly, then idle. 'A' (0x41) is not a valid frame type,
    // so any decoder misalignment is detected below.
    let session = Session::new(
        "corruption-test".to_string(),
        "sh",
        &[
            "sh",
            "-c",
            "dd if=/dev/zero bs=1024 count=2048 2>/dev/null | tr '\\0' 'A'; sleep 30",
        ],
    )
    .expect("failed to spawn test session");

    let mut server = Server::new(&dir, session).expect("failed to create server");
    let socket_path = dir.join("socket");
    let server_thread = std::thread::spawn(move || {
        let _ = server.run();
    });

    let mut client = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect("failed to connect to daemon socket");
    let resize =
        |cols, rows| proto::encode(proto::client::RESIZE, &proto::encode_resize(cols, rows));
    client.write_all(&resize(80, 24)).unwrap();

    // Do not read: the socket send buffer fills and the daemon is left
    // with a partially written OUTPUT frame at the front of its queue.
    std::thread::sleep(Duration::from_millis(300));
    client.write_all(&resize(100, 30)).unwrap();

    // Drain and validate the whole stream.
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut stream_bytes = Vec::new();
    let mut chunk = [0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut consecutive_timeouts = 0;
    while Instant::now() < deadline && consecutive_timeouts < 2 {
        match client.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                stream_bytes.extend_from_slice(&chunk[..n]);
                consecutive_timeouts = 0;
            }
            Err(_) => consecutive_timeouts += 1,
        }
    }

    // Walk the byte stream frame by frame. Every complete header must
    // carry a known server frame type; anything else means the stream
    // desynced.
    let mut offset = 0;
    let mut state_syncs = 0;
    while offset + proto::HEADER_SIZE <= stream_bytes.len() {
        let header: [u8; proto::HEADER_SIZE] = stream_bytes[offset..offset + proto::HEADER_SIZE]
            .try_into()
            .unwrap();
        let (msg_type, payload_len) = proto::decode_header(&header);
        assert!(
            matches!(
                msg_type,
                proto::server::OUTPUT | proto::server::EXIT | proto::server::STATE_SYNC
            ),
            "frame stream corrupted: unknown frame type 0x{:02x} at offset {} of {} bytes",
            msg_type,
            offset,
            stream_bytes.len()
        );
        if msg_type == proto::server::STATE_SYNC {
            state_syncs += 1;
        }
        let end = offset + proto::HEADER_SIZE + payload_len as usize;
        if end > stream_bytes.len() {
            break; // trailing partial frame is fine
        }
        offset = end;
    }

    // The second RESIZE must yield a decodable snapshot. If the resize
    // snapshot was swallowed by a truncated frame, only the initial
    // snapshot is observed.
    assert!(
        state_syncs >= 2,
        "expected snapshots for both resizes, decoded {} STATE_SYNC frame(s)",
        state_syncs
    );

    // Removing the socket makes the server loop shut down.
    let _ = std::fs::remove_file(&socket_path);
    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression test: a RESIZE from an attached client must not clear a
/// diagnostic client's queued-but-unsent query response.
///
/// send_snapshot_to_all_clients(true) replaces every client's send queue;
/// without the diagnostic filter it also dropped a FULL_TEXT/DUMP/
/// SNAPSHOT_TEXT response still queued behind an output backlog, so the
/// querying CLI timed out and the session silently vanished from
/// `:Telescope pterm grep` results.
#[test]
fn resize_does_not_drop_queued_diagnostic_response() {
    let dir = std::env::temp_dir().join(format!("pterm-diag-resize-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    // Emit ~2MiB quickly so the query client accumulates an unread
    // OUTPUT backlog between connecting and its request being processed.
    let session = Session::new(
        "diag-resize-test".to_string(),
        "sh",
        &[
            "sh",
            "-c",
            "dd if=/dev/zero bs=1024 count=2048 2>/dev/null | tr '\\0' 'A'; sleep 30",
        ],
    )
    .expect("failed to spawn test session");

    let mut server = Server::new(&dir, session).expect("failed to create server");
    let socket_path = dir.join("socket");
    let server_thread = std::thread::spawn(move || {
        let _ = server.run();
    });

    let mut attached = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect("failed to connect attached client");
    let resize =
        |cols, rows| proto::encode(proto::client::RESIZE, &proto::encode_resize(cols, rows));
    attached.write_all(&resize(80, 24)).unwrap();

    let mut query = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect("failed to connect query client");
    query
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();

    // Let OUTPUT frames pile up unread in the query client's socket
    // buffer, request the full text, then resize from the attached
    // client while the response is still queued behind the backlog.
    std::thread::sleep(Duration::from_millis(300));
    query
        .write_all(&proto::encode(proto::client::FULL_TEXT, &[]))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    attached.write_all(&resize(100, 30)).unwrap();

    let mut recv = Vec::new();
    let frames = read_frames_until(&mut query, &mut recv, |f| {
        f.msg_type == proto::server::FULL_TEXT
    });
    assert!(
        frames
            .iter()
            .any(|f| f.msg_type == proto::server::FULL_TEXT),
        "queued FULL_TEXT response was dropped by RESIZE"
    );

    let _ = std::fs::remove_file(&socket_path);
    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Read frames from `client` until one matches `stop` (or a timeout
/// expires), returning everything received.
fn read_frames_until(
    client: &mut std::os::unix::net::UnixStream,
    recv: &mut Vec<u8>,
    stop: impl Fn(&proto::Frame) -> bool,
) -> Vec<proto::Frame> {
    let mut frames = Vec::new();
    let mut chunk = [0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        for frame in proto::decode_frames(recv, proto::MAX_SERVER_PAYLOAD).unwrap() {
            let done = stop(&frame);
            frames.push(frame);
            if done {
                return frames;
            }
        }
        match client.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => recv.extend_from_slice(&chunk[..n]),
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    frames
}

#[test]
fn history_replay_sent_once_before_initial_snapshot() {
    let dir = std::env::temp_dir().join(format!("pterm-history-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    // 200 lines on the default 80x24 screen leave ~176 lines of scrollback.
    let session = Session::new(
        "history-test".to_string(),
        "sh",
        &["sh", "-c", "seq 1 200; sleep 30"],
    )
    .expect("failed to spawn test session");

    let mut server = Server::new(&dir, session).expect("failed to create server");
    let socket_path = dir.join("socket");
    let server_thread = std::thread::spawn(move || {
        let _ = server.run();
    });

    // Let the daemon drain the child's output into the VT parser before
    // any client attaches.
    std::thread::sleep(Duration::from_millis(500));

    let mut client = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect("failed to connect to daemon socket");
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();

    let hello = proto::encode_hello(proto::PROTO_VERSION, proto::hello_flags::REQUEST_HISTORY);
    let mut msg = proto::encode(proto::client::HELLO, &hello);
    msg.extend_from_slice(&proto::encode(
        proto::client::RESIZE,
        &proto::encode_resize(80, 24),
    ));
    client.write_all(&msg).unwrap();

    let mut recv = Vec::new();
    let frames = read_frames_until(&mut client, &mut recv, |f| {
        f.msg_type == proto::server::STATE_SYNC
    });

    let type_order: Vec<u8> = frames.iter().map(|f| f.msg_type).collect();
    let ack_pos = type_order
        .iter()
        .position(|&t| t == proto::server::HELLO_ACK)
        .expect("HELLO_ACK should arrive before the first STATE_SYNC");
    let history_pos = type_order
        .iter()
        .position(|&t| t == proto::server::HISTORY)
        .expect("HISTORY should arrive before the first STATE_SYNC");
    let sync_pos = type_order
        .iter()
        .position(|&t| t == proto::server::STATE_SYNC)
        .expect("STATE_SYNC should arrive");
    assert!(ack_pos < sync_pos, "HELLO_ACK must precede STATE_SYNC");
    assert!(history_pos < sync_pos, "HISTORY must precede STATE_SYNC");

    let history = &frames[history_pos].payload;
    let history_str = String::from_utf8_lossy(history);
    assert!(
        history_str.contains("100"),
        "history should contain scrolled-off line 100"
    );

    // REDRAW and a later RESIZE must not repeat the history.
    client
        .write_all(&proto::encode(proto::client::REDRAW, &[]))
        .unwrap();
    let frames = read_frames_until(&mut client, &mut recv, |f| {
        f.msg_type == proto::server::STATE_SYNC
    });
    assert!(
        frames.iter().all(|f| f.msg_type != proto::server::HISTORY),
        "REDRAW must not resend history"
    );

    client
        .write_all(&proto::encode(
            proto::client::RESIZE,
            &proto::encode_resize(100, 30),
        ))
        .unwrap();
    let frames = read_frames_until(&mut client, &mut recv, |f| {
        f.msg_type == proto::server::STATE_SYNC
    });
    assert!(
        frames.iter().all(|f| f.msg_type != proto::server::HISTORY),
        "RESIZE must not resend history"
    );

    // A client that never sends HELLO gets neither ACK nor history.
    let mut legacy = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect("failed to connect legacy client");
    legacy
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    legacy
        .write_all(&proto::encode(
            proto::client::RESIZE,
            &proto::encode_resize(80, 24),
        ))
        .unwrap();
    let mut legacy_recv = Vec::new();
    let frames = read_frames_until(&mut legacy, &mut legacy_recv, |f| {
        f.msg_type == proto::server::STATE_SYNC
    });
    assert!(frames
        .iter()
        .any(|f| f.msg_type == proto::server::STATE_SYNC));
    assert!(
        frames
            .iter()
            .all(|f| f.msg_type != proto::server::HISTORY
                && f.msg_type != proto::server::HELLO_ACK),
        "legacy client must not receive HISTORY or HELLO_ACK"
    );

    let _ = std::fs::remove_file(&socket_path);
    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}
