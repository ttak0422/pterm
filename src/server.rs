use crate::input::MouseInput;
use crate::session::{CanonicalViewCache, Session};
use mio::net::{UnixListener, UnixStream};
use mio::{Events, Interest, Poll, Token};
use pterm_proto::{self as proto};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LISTENER: Token = Token(0);
const PTY_BASE: Token = Token(0x1000_0000);
const CLIENT_BASE: Token = Token(0x2000_0000);
const DA1_RESPONSE: &[u8] = b"\x1b[?62;22c"; // Primary Device Attributes (DA1)
const DA2_RESPONSE: &[u8] = b"\x1b[>1;10;0c"; // Secondary Device Attributes (DA2)
const DA_QUERY_WARN_THRESHOLD: usize = 2;
const LARGE_SEND_BUF_WARN_BYTES: usize = 64 * 1024;
// Allow one maximum-sized history and snapshot together, plus framing/ACKs.
const MAX_CLIENT_SEND_BYTES: usize = 2 * proto::MAX_SERVER_PAYLOAD + 64 * 1024;
// ponytail: one shared 1 MiB input budget; use per-client queues if fair
// scheduling between simultaneous writers becomes necessary.
const MAX_PENDING_PTY_INPUT_BYTES: usize = 1024 * 1024;
/// How often the daemon re-reads the child shell's working directory and
/// refreshes the `cwd` file so session lists can follow `cd`.
const CWD_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const CONTEXT_REFRESH_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, serde::Serialize)]
struct ContextSnapshot {
    cwd: Option<String>,
    foreground: Option<String>,
}

impl ContextSnapshot {
    fn same_fields(&self, next: &Self, fields: u8) -> bool {
        (fields & proto::context_fields::CWD == 0 || self.cwd == next.cwd)
            && (fields & proto::context_fields::FOREGROUND == 0
                || self.foreground == next.foreground)
    }

    fn for_fields(&self, fields: u8) -> Self {
        Self {
            cwd: if fields & proto::context_fields::CWD != 0 {
                self.cwd.clone()
            } else {
                None
            },
            foreground: if fields & proto::context_fields::FOREGROUND != 0 {
                self.foreground.clone()
            } else {
                None
            },
        }
    }
}

struct Client {
    stream: UnixStream,
    recv_buf: Vec<u8>,
    send_buf: SendQueue,
    large_send_buf_warned: bool,
    send_overflowed: bool,
    /// `true` until the initial snapshot has been sent.
    pending_snapshot: bool,
    /// One-shot diagnostic clients should not receive normal terminal output.
    diagnostic: bool,
    context_fields: u8,
    last_context: Option<ContextSnapshot>,
    /// Protocol version from the client HELLO. 0 = no HELLO received
    /// (pre-handshake client), which keeps the legacy behavior.
    proto: u32,
    /// Client requested scrollback history replay (HELLO flag). History is
    /// sent once, alongside the initial snapshot.
    wants_history: bool,
    /// Managed renderers receive canonical rows instead of raw PTY output.
    canonical_view: bool,
    /// Physical renderer dimensions, independent of the authoritative PTY.
    view_size: Option<(u16, u16)>,
    mouse_input: MouseInput,
    mouse_pending_since: Option<Instant>,
    view_history_generation: u64,
    view_reset_generation: u64,
    view_alternate: Option<bool>,
    view_cache: Option<CanonicalViewCache>,
    /// A reset requested while alternate-screen is active is deferred until
    /// the primary screen returns, preserving its native history meanwhile.
    view_history_reset: bool,
    /// Pending managed repaint; the bool retains queue-replacement requests.
    deferred_view: Option<bool>,
    /// HELLO received but HELLO_ACK not queued yet. The ACK is queued ahead
    /// of the first STATE_SYNC so the bridge can use STATE_SYNC arrival as
    /// the "no ACK means old daemon" anchor.
    hello_ack_pending: bool,
}

impl Client {
    fn queue_frame(&mut self, frame: &[u8]) {
        if self.send_overflowed {
            return;
        }
        if frame.len() > proto::MAX_SERVER_PAYLOAD + proto::HEADER_SIZE
            || self
                .send_buf
                .pending_bytes()
                .saturating_add(self.send_buf.front_written)
                .saturating_add(frame.len())
                > MAX_CLIENT_SEND_BYTES
        {
            self.send_overflowed = true;
            return;
        }
        self.send_buf.push(frame);
    }
}

/// Outbound frame queue for a client.
///
/// The front frame may already be partially written to the socket. Discarding
/// its unwritten remainder would leave a truncated frame on the wire and
/// permanently desync the client's decoder, so queue replacement
/// (`clear_unsent`) always preserves it.
#[derive(Default)]
pub(crate) struct SendQueue {
    frames: VecDeque<Vec<u8>>,
    /// Bytes of the front frame already written to the socket.
    front_written: usize,
}

impl SendQueue {
    pub(crate) fn push(&mut self, frame: &[u8]) {
        self.frames.push_back(frame.to_vec());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Total bytes still waiting to go out on the wire.
    pub(crate) fn pending_bytes(&self) -> usize {
        self.frames.iter().map(Vec::len).sum::<usize>() - self.front_written
    }

    /// Drop every queued frame that has not started going out on the wire.
    /// The partially written front frame is kept so framing stays intact.
    fn clear_unsent(&mut self) {
        if self.front_written > 0 {
            self.frames.truncate(1);
        } else {
            self.frames.clear();
        }
    }

    /// Write as much as the stream accepts, stopping on `WouldBlock`.
    pub(crate) fn write_to(&mut self, stream: &mut impl Write) -> io::Result<()> {
        self.write_with(|bytes| stream.write(bytes))
    }

    pub(crate) fn write_with(
        &mut self,
        mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    ) -> io::Result<()> {
        while let Some(front) = self.frames.front() {
            match write(&front[self.front_written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "output stream closed",
                    ));
                }
                Ok(n) => {
                    self.front_written += n;
                    if self.front_written == front.len() {
                        self.frames.pop_front();
                        self.front_written = 0;
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

pub struct Server {
    socket_path: PathBuf,
    socket_identity: (u64, u64),
    session: Session,
    poll: Poll,
    listener: UnixListener,
    clients: HashMap<usize, Client>,
    next_client_id: usize,
    /// Accumulated PTY output waiting to be flushed.
    pending_pty_output: Vec<u8>,
    /// Input waiting for the child to make room in its PTY input buffer.
    pending_pty_input: SendQueue,
    /// `true` after the EXIT message has been broadcast to clients.
    exit_sent: bool,
    /// Path of the `cwd` file recording the session's working directory.
    cwd_path: PathBuf,
    /// Last cwd written to `cwd_path`, to skip redundant writes.
    last_cwd: Option<String>,
    /// When the cwd was last refreshed from the child process.
    last_cwd_refresh: Instant,
    last_context_refresh: Option<Instant>,
}

impl Server {
    /// Create a new server. `session_dir` is the directory for this session
    /// (e.g. `/tmp/pterm-1000/mysession/`). The socket file will be created
    /// as `session_dir/socket`.
    pub fn new(session_dir: &Path, session: Session) -> io::Result<Self> {
        std::fs::create_dir_all(session_dir)?;

        let socket_path = session_dir.join("socket");
        let cwd_path = session_dir.join(crate::paths::CWD_FILENAME);
        let mut listener = UnixListener::bind(&socket_path)?;
        let socket_metadata = std::fs::symlink_metadata(&socket_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o700))?;
        }

        let poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;

        let pty_fd = session.master_fd();
        let mut source_fd = mio::unix::SourceFd(&pty_fd);
        poll.registry()
            .register(&mut source_fd, PTY_BASE, Interest::READABLE)?;

        Ok(Self {
            socket_path,
            socket_identity: (socket_metadata.dev(), socket_metadata.ino()),
            session,
            poll,
            listener,
            clients: HashMap::new(),
            next_client_id: 0,
            pending_pty_output: Vec::new(),
            pending_pty_input: SendQueue::default(),
            exit_sent: false,
            cwd_path,
            last_cwd: None,
            last_cwd_refresh: Instant::now(),
            last_context_refresh: None,
        })
    }

    pub fn run(&mut self) -> io::Result<()> {
        let mut events = Events::with_capacity(64);
        let mut pty_buf = vec![0u8; 65536];
        let mut client_buf = vec![0u8; 65536];

        log::info!(
            "Server running for session '{}' at {:?}",
            self.session.name,
            self.socket_path
        );

        loop {
            // A quick kill/recreate can replace this path with another daemon's
            // socket before we observe its removal.
            if !self.owns_socket() {
                log::warn!(
                    "Socket path '{}' is missing or replaced; shutting down session '{}'",
                    self.socket_path.display(),
                    self.session.name
                );
                break;
            }

            let mouse_pending = self
                .clients
                .values()
                .any(|client| client.mouse_input.has_pending());
            self.poll.poll(
                &mut events,
                Some(Duration::from_millis(if mouse_pending { 25 } else { 100 })),
            )?;

            for event in events.iter() {
                match event.token() {
                    LISTENER => {
                        if let Err(e) = self.accept_client() {
                            log::warn!("Failed to accept client: {}", e);
                        }
                    }
                    token if token.0 >= CLIENT_BASE.0 => {
                        let id = token.0 - CLIENT_BASE.0;
                        if event.is_readable() {
                            if let Err(e) = self.handle_client_data(id, &mut client_buf) {
                                log::warn!("Client {} read error: {}", id, e);
                                self.clients.remove(&id);
                            }
                        }
                        if event.is_writable() {
                            if let Err(e) = self.flush_client_send_buf(id) {
                                log::warn!("Client {} write error: {}", id, e);
                                self.clients.remove(&id);
                            }
                        }
                    }
                    PTY_BASE => {
                        if event.is_readable() {
                            self.handle_pty_output(&mut pty_buf)?;
                        }
                        if event.is_writable() {
                            if let Err(e) = self.flush_pty_input() {
                                log::warn!("PTY input write error: {}", e);
                                self.pending_pty_input = SendQueue::default();
                                self.flush_pty_input()?;
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Only ambiguous escape prefixes wait, never an unbounded lone
            // Escape key. Preserve incomplete/malformed bytes on timeout.
            let mut expired_input = Vec::new();
            for client in self.clients.values_mut() {
                if client
                    .mouse_pending_since
                    .is_some_and(|since| since.elapsed() >= Duration::from_millis(25))
                {
                    expired_input.extend(client.mouse_input.flush_pending());
                    client.mouse_pending_since = None;
                }
            }
            if !expired_input.is_empty() {
                self.queue_pty_input(&expired_input)?;
            }

            self.session.expire_synchronized_output(Instant::now());
            self.flush_deferred_views();

            // Outside a synchronized update, snapshots are sent either:
            // 1. When the client sends RESIZE (handled in process_client_recv_buf)
            // 2. When PTY OUTPUT arrives for a client still awaiting snapshot
            //    (handled in flush_pty_output)

            if !self.exit_sent {
                if let Some(exit_code) = self.session.check_exit() {
                    // The child may have written its final bytes after the
                    // readiness batch above. Drain them before sending EXIT.
                    self.handle_pty_output(&mut pty_buf)?;
                    self.session.finish_synchronized_output();
                    self.flush_deferred_views();
                    log::info!("Child exited with code {}", exit_code);

                    let msg = proto::encode(proto::server::EXIT, &exit_code.to_le_bytes());
                    for client in self.clients.values_mut() {
                        client.queue_frame(&msg);
                    }
                    self.flush_all_clients();
                    self.exit_sent = true;

                    if self.clients.is_empty() {
                        break;
                    }
                }
            }

            self.refresh_context();

            if self.exit_sent && self.clients.is_empty() {
                break;
            }
        }

        self.remove_socket();
        log::info!("Server shut down for session '{}'", self.session.name);
        Ok(())
    }

    fn owns_socket(&self) -> bool {
        std::fs::symlink_metadata(&self.socket_path).is_ok_and(|meta| {
            meta.file_type().is_socket() && (meta.dev(), meta.ino()) == self.socket_identity
        })
    }

    fn remove_socket(&self) {
        if self.owns_socket() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    /// Reuse the original child CWD sample for the picker and live subscribers.
    /// Use existing daemon ticks; without subscribers no extra sampling occurs.
    fn refresh_context(&mut self) {
        let fields = self
            .clients
            .values()
            .fold(0, |fields, c| fields | c.context_fields);
        let context_due = !self.exit_sent
            && fields != 0
            && self
                .last_context_refresh
                .is_none_or(|t| t.elapsed() >= CONTEXT_REFRESH_INTERVAL);
        let cwd_due = self.last_cwd_refresh.elapsed() >= CWD_REFRESH_INTERVAL;
        if !context_due && !cwd_due {
            return;
        }

        let pid = self.session.child_pid().as_raw();
        let cwd = (cwd_due || fields & proto::context_fields::CWD != 0)
            .then(|| crate::paths::process_cwd(pid))
            .flatten()
            .and_then(|path| path.into_os_string().into_string().ok());
        if cwd_due {
            self.last_cwd_refresh = Instant::now();
            if let Some(cwd) = &cwd {
                if self.last_cwd.as_ref() != Some(cwd)
                    && crate::paths::write_cwd(&self.cwd_path, cwd).is_ok()
                {
                    self.last_cwd = Some(cwd.clone());
                }
            }
        }
        if !context_due {
            return;
        }
        self.last_context_refresh = Some(Instant::now());
        let foreground = (fields & proto::context_fields::FOREGROUND != 0)
            .then(|| self.session.foreground_executable())
            .flatten();
        if self.publish_context(&ContextSnapshot { cwd, foreground }) {
            self.flush_all_clients();
        }
    }

    /// Compare the requested fields before encoding, and encode at most once
    /// for each field mask. A subscriber without a snapshot always gets one.
    fn publish_context(&mut self, snapshot: &ContextSnapshot) -> bool {
        let mut pending = false;
        for fields in 1..=proto::context_fields::ALL {
            let mut next = None;
            for client in self
                .clients
                .values_mut()
                .filter(|c| c.context_fields == fields)
            {
                if client
                    .last_context
                    .as_ref()
                    .is_some_and(|last| last.same_fields(snapshot, fields))
                {
                    continue;
                }
                let (scoped, frame) = next.get_or_insert_with(|| {
                    let scoped = snapshot.for_fields(fields);
                    let payload = serde_json::to_vec(&scoped).unwrap_or_default();
                    let payload =
                        if payload.is_empty() || payload.len() > proto::MAX_CONTEXT_PAYLOAD {
                            b"{}".as_slice()
                        } else {
                            &payload
                        };
                    (scoped, proto::encode(proto::server::CONTEXT, payload))
                });
                client.send_buf.clear_unsent();
                client.queue_frame(frame);
                client.last_context = Some(scoped.clone());
                pending = true;
            }
        }
        pending
    }

    fn accept_client(&mut self) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    if crate::socket_auth::verify_peer(&stream).is_err() {
                        continue;
                    }
                    let id = self.next_client_id;
                    self.next_client_id += 1;

                    let token = Token(CLIENT_BASE.0 + id);
                    self.poll
                        .registry()
                        .register(&mut stream, token, Interest::READABLE)?;

                    log::info!("Client {} connected to '{}'", id, self.session.name);

                    self.clients.insert(
                        id,
                        Client {
                            stream,
                            recv_buf: Vec::new(),
                            send_buf: SendQueue::default(),
                            large_send_buf_warned: false,
                            send_overflowed: false,
                            pending_snapshot: true,
                            diagnostic: false,
                            context_fields: 0,
                            last_context: None,
                            proto: 0,
                            wants_history: false,
                            canonical_view: false,
                            view_size: None,
                            mouse_input: MouseInput::new(),
                            mouse_pending_since: None,
                            view_history_generation: 0,
                            view_reset_generation: 0,
                            view_alternate: None,
                            view_cache: None,
                            view_history_reset: true,
                            deferred_view: None,
                            hello_ack_pending: false,
                        },
                    );
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Send the current terminal snapshot to a specific client and clear its
    /// pending-snapshot flag.
    ///
    /// When `replace_send_buf` is `true`, any queued outbound bytes for that
    /// client are dropped first. This is used on RESIZE so an older-size
    /// snapshot or stale OUTPUT frame cannot remain queued ahead of the fresh
    /// snapshot for the client's new dimensions.
    fn send_snapshot_to_client(&mut self, client_id: usize, replace_send_buf: bool) {
        // Diagnostic query clients (dump/snapshot-text/full-text) await
        // exactly one response frame; a snapshot would only add noise, and
        // with replace_send_buf a RESIZE from another client would drop
        // their still-unsent response outright.
        if self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.diagnostic)
        {
            return;
        }
        if self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.canonical_view)
        {
            self.send_view_to_client(client_id, replace_send_buf);
            return;
        }

        let buffered_pty_bytes = self.pending_pty_output.len();
        let other_pending_snapshots = self
            .clients
            .iter()
            .filter(|&(id, client)| *id != client_id && client.pending_snapshot)
            .count();
        let pending_send_clients = self
            .clients
            .values()
            .filter(|client| !client.send_buf.is_empty())
            .count();

        if buffered_pty_bytes > 0 || other_pending_snapshots > 0 || pending_send_clients > 1 {
            log::debug!(
                "Client {} snapshot sent while {} PTY byte(s) are buffered, {} other client(s) still await snapshot, and {} client(s) have queued output",
                client_id,
                buffered_pty_bytes,
                other_pending_snapshots,
                pending_send_clients
            );
        }

        // History replay happens once, on the initial snapshot only. REDRAW
        // and later RESIZE re-snapshots must not repeat it: auto_redraw runs
        // on every BufEnter, and repeating history would duplicate it in the
        // client's scrollback without bound.
        let send_history = self.clients.get(&client_id).is_some_and(|client| {
            client.pending_snapshot && client.wants_history && !client.diagnostic
        });
        let history = if send_history {
            self.session.history_formatted(history_replay_limit())
        } else {
            Vec::new()
        };

        let snapshot = self.session.snapshot();
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.pending_snapshot = false;
            if replace_send_buf {
                client.send_buf.clear_unsent();
            }
            // (Re-)queue the HELLO_ACK ahead of the STATE_SYNC. On
            // replace_send_buf a previously queued but unsent ACK may just
            // have been dropped, so re-send for any handshaked client;
            // duplicate ACKs are idempotent on the bridge side.
            if client.hello_ack_pending || (replace_send_buf && client.proto != 0) {
                client.queue_frame(&hello_ack_message());
                client.hello_ack_pending = false;
            }
            if !history.is_empty() {
                let msg = proto::encode(proto::server::HISTORY, &history);
                client.queue_frame(&msg);
            }
            if !snapshot.is_empty() {
                let msg = proto::encode(proto::server::STATE_SYNC, &snapshot);
                client.queue_frame(&msg);
            }
        }
        if let Err(e) = self.flush_client_send_buf(client_id) {
            log::warn!(
                "Client {} flush error during snapshot send: {}",
                client_id,
                e
            );
            self.clients.remove(&client_id);
        }
    }

    fn send_snapshot_to_all_clients(&mut self, replace_send_buf: bool) {
        let client_ids: Vec<usize> = self.clients.keys().copied().collect();
        for client_id in client_ids {
            self.send_snapshot_to_client(client_id, replace_send_buf);
        }
    }

    fn flush_deferred_views(&mut self) {
        if self.session.synchronized_output() {
            return;
        }
        let ids: Vec<_> = self
            .clients
            .iter()
            .filter_map(|(&id, client)| client.deferred_view.map(|_| id))
            .collect();
        for id in ids {
            self.send_view_to_client(id, false);
        }
    }

    fn send_view_to_client(&mut self, client_id: usize, replace_send_buf: bool) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if client.diagnostic || !client.canonical_view {
            return;
        }
        let Some((cols, rows)) = client.view_size else {
            // HELLO can arrive before VIEW_SIZE. Never guess physical size:
            // even a single wrongly sized frame can pollute native history.
            return;
        };
        let Some(replace_send_buf) = ready_canonical_view(
            &mut client.deferred_view,
            self.session.synchronized_output(),
            replace_send_buf,
        ) else {
            return;
        };
        let (generation, reset_generation, alternate) = self.session.canonical_view_state();
        let reset_pending = client.view_history_reset
            || replace_send_buf
            || client.pending_snapshot
            || generation < client.view_history_generation
            || reset_generation != client.view_reset_generation;
        let reset_history = reset_pending && !alternate;
        let history_lines = if alternate {
            0
        } else if reset_history {
            if client.wants_history {
                history_replay_limit()
            } else {
                0
            }
        } else {
            usize::try_from(generation.saturating_sub(client.view_history_generation))
                .unwrap_or(usize::MAX)
        };
        let previous_alternate = if replace_send_buf {
            None
        } else {
            client.view_alternate
        };
        if replace_send_buf || reset_history || client.pending_snapshot || client.hello_ack_pending
        {
            client.view_cache = None;
        }
        let view = self.session.canonical_view(
            cols,
            rows,
            previous_alternate,
            history_lines,
            &mut client.view_cache,
        );
        if view.is_empty() {
            return;
        }
        let mut payload = vec![u8::from(reset_history)];
        payload.extend_from_slice(&view);
        if let Some(client) = self.clients.get_mut(&client_id) {
            if replace_send_buf {
                client.send_buf.clear_unsent();
            }
            if client.hello_ack_pending || (replace_send_buf && client.proto != 0) {
                client.queue_frame(&hello_ack_message());
                client.hello_ack_pending = false;
            }
            client.queue_frame(&proto::encode(proto::server::VIEW, &payload));
            client.pending_snapshot = false;
            client.view_alternate = Some(alternate);
            client.view_history_reset = reset_pending && alternate;
            if !alternate {
                client.view_history_generation = generation;
                client.view_reset_generation = reset_generation;
            }
        }
        if let Err(e) = self.flush_client_send_buf(client_id) {
            log::warn!(
                "Client {} flush error during canonical view: {}",
                client_id,
                e
            );
            self.clients.remove(&client_id);
        }
    }

    fn handle_pty_output(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.drain_pty_output(buf)?;

        if !self.pending_pty_output.is_empty() {
            self.flush_pty_output();
        }

        Ok(())
    }

    fn queue_pty_input(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self
            .pending_pty_input
            .pending_bytes()
            .saturating_add(data.len())
            > MAX_PENDING_PTY_INPUT_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PTY input backlog exceeds 1 MiB",
            ));
        }
        self.pending_pty_input.push(data);
        self.flush_pty_input()
    }

    fn flush_pty_input(&mut self) -> io::Result<()> {
        self.pending_pty_input
            .write_with(|bytes| self.session.write_pty(bytes))?;
        let interest = if self.pending_pty_input.is_empty() {
            Interest::READABLE
        } else {
            Interest::READABLE.add(Interest::WRITABLE)
        };
        let fd = self.session.master_fd();
        self.poll
            .registry()
            .reregister(&mut mio::unix::SourceFd(&fd), PTY_BASE, interest)
    }

    fn drain_pty_output(&mut self, buf: &mut [u8]) -> io::Result<()> {
        // Drain all available PTY data (non-blocking). No timer-based batching
        // -- the drain loop itself coalesces all bytes available right now.
        loop {
            match self.session.read_pty(buf, &mut self.pending_pty_output) {
                Ok(0) => break,
                Ok(_) => {
                    // A continuously-writing child must not grow one OUTPUT
                    // frame without bound while the drain loop is running.
                    if self.pending_pty_output.len() >= 64 * 1024 {
                        self.flush_pty_output();
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    if self.pending_pty_output.is_empty() {
                        log::error!("pty read error: {}", e);
                    }
                    break;
                }
            }
        }

        let terminal_responses = self.session.take_terminal_responses();
        if !terminal_responses.is_empty() {
            match self.session.echo_enabled() {
                Ok(false) => self.queue_pty_input(&terminal_responses)?,
                Ok(true) => {
                    log::debug!("Dropping terminal query responses while PTY ECHO is enabled")
                }
                Err(e) => log::warn!(
                    "Dropping terminal query responses after checking PTY ECHO: {}",
                    e
                ),
            }
        }
        let (pending_da1, pending_da2) = self.session.take_pending_da_queries();
        let total_pending_da = pending_da1 + pending_da2;
        if !self.clients.is_empty()
            && (total_pending_da > DA_QUERY_WARN_THRESHOLD
                || (self.clients.len() > 1 && total_pending_da > 0))
        {
            log::warn!(
                "Observed pending device-attribute queries while {} client(s) are attached (DA1={}, DA2={})",
                self.clients.len(),
                pending_da1,
                pending_da2
            );
        }
        if total_pending_da > 0 {
            match self.session.echo_enabled() {
                Ok(false) => {
                    for _ in 0..pending_da1 {
                        if let Err(e) = self.queue_pty_input(DA1_RESPONSE) {
                            log::warn!("Failed to write DA1 response to PTY: {}", e);
                            break;
                        }
                    }
                    for _ in 0..pending_da2 {
                        if let Err(e) = self.queue_pty_input(DA2_RESPONSE) {
                            log::warn!("Failed to write DA2 response to PTY: {}", e);
                            break;
                        }
                    }
                }
                Ok(true) => {
                    log::debug!(
                        "Dropping {} DA query response(s) while PTY ECHO is enabled",
                        total_pending_da
                    );
                }
                Err(e) => {
                    log::warn!(
                        "Dropping {} DA query response(s) after failing to read PTY ECHO state: {}",
                        total_pending_da,
                        e
                    );
                }
            }
        }

        Ok(())
    }

    /// Flush accumulated PTY output to all connected clients.
    /// Clients still awaiting a snapshot receive the snapshot first (triggered
    /// by the arrival of OUTPUT rather than a timer).
    fn flush_pty_output(&mut self) {
        let events = self.session.take_canonical_events();
        if self.pending_pty_output.is_empty() && events.is_empty() {
            return;
        }

        // Clients awaiting snapshot: the arrival of OUTPUT means the VT state
        // is populated, so send their snapshot now (no timer needed).
        // These clients must NOT also receive the raw OUTPUT bytes below,
        // because the snapshot already reflects the effect of those bytes
        // (read_pty feeds data to the VT parser before this method runs).
        // Sending both would cause Neovim's libvterm to process the same
        // content twice, resulting in duplicated rendering.
        let snapshot_ids: Vec<usize> = self
            .clients
            .iter()
            .filter_map(|(&id, c)| {
                if c.pending_snapshot && !c.diagnostic {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in &snapshot_ids {
            log::info!("Client {} snapshot triggered by PTY output arrival", *id);
            self.send_snapshot_to_client(*id, true);
        }

        let view_ids: Vec<usize> = self
            .clients
            .iter()
            .filter_map(|(&id, client)| {
                (client.canonical_view && !client.diagnostic && !snapshot_ids.contains(&id))
                    .then_some(id)
            })
            .collect();
        for id in view_ids {
            self.send_view_to_client(id, false);
        }

        if !events.is_empty() {
            let frame = proto::encode(proto::server::VIEW_EVENT, &events);
            let event_ids: Vec<usize> = self
                .clients
                .iter_mut()
                .filter_map(|(&id, client)| {
                    if client.canonical_view && !client.diagnostic {
                        client.queue_frame(&frame);
                        Some(id)
                    } else {
                        None
                    }
                })
                .collect();
            for id in event_ids {
                if self.flush_client_send_buf(id).is_err() {
                    self.clients.remove(&id);
                }
            }
        }

        let msg = proto::encode(proto::server::OUTPUT, &self.pending_pty_output);
        self.pending_pty_output.clear();

        let mut disconnected = Vec::new();
        let mut flush_ids = Vec::new();
        for (&id, client) in self.clients.iter_mut() {
            if client.diagnostic || client.canonical_view {
                continue;
            }
            // Skip clients that just received a snapshot — they already have
            // the up-to-date screen state and must not get the raw bytes again.
            if snapshot_ids.contains(&id) {
                continue;
            }
            client.queue_frame(&msg);
            flush_ids.push(id);
        }
        for id in flush_ids {
            if self.flush_client_send_buf(id).is_err() {
                disconnected.push(id);
            }
        }
        for id in disconnected {
            log::info!("Client {} disconnected", id);
            self.clients.remove(&id);
        }
    }

    fn set_client_interest(&mut self, client_id: usize, writable: bool) -> io::Result<()> {
        let client = match self.clients.get_mut(&client_id) {
            Some(c) => c,
            None => return Ok(()),
        };
        let token = Token(CLIENT_BASE.0 + client_id);
        let interest = if writable {
            Interest::READABLE.add(Interest::WRITABLE)
        } else {
            Interest::READABLE
        };
        self.poll
            .registry()
            .reregister(&mut client.stream, token, interest)?;
        Ok(())
    }

    fn flush_client_send_buf(&mut self, client_id: usize) -> io::Result<()> {
        let writable = {
            let client = match self.clients.get_mut(&client_id) {
                Some(c) => c,
                None => return Ok(()),
            };

            if client.send_overflowed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "client output backlog or response exceeded its limit",
                ));
            }
            client.send_buf.write_to(&mut client.stream)?;

            let pending_bytes = client.send_buf.pending_bytes();
            if pending_bytes >= LARGE_SEND_BUF_WARN_BYTES {
                if !client.large_send_buf_warned {
                    log::warn!(
                        "Client {} send buffer backlog reached {} bytes",
                        client_id,
                        pending_bytes
                    );
                    client.large_send_buf_warned = true;
                }
            } else {
                client.large_send_buf_warned = false;
            }

            !client.send_buf.is_empty()
        };

        self.set_client_interest(client_id, writable)
    }

    fn flush_all_clients(&mut self) {
        let ids: Vec<usize> = self.clients.keys().copied().collect();
        let mut disconnected = Vec::new();
        for id in ids {
            if self.flush_client_send_buf(id).is_err() {
                disconnected.push(id);
            }
        }
        for id in disconnected {
            log::info!("Client {} disconnected during flush", id);
            self.clients.remove(&id);
        }
    }

    fn handle_client_data(&mut self, client_id: usize, buf: &mut [u8]) -> io::Result<()> {
        // mio readiness is edge-triggered; consume all available bytes before
        // waiting again, processing complete frames before a possible EOF.
        loop {
            let client = match self.clients.get_mut(&client_id) {
                Some(c) => c,
                None => return Ok(()),
            };
            match client.stream.read(buf) {
                Ok(0) => {
                    let pending = client.mouse_input.flush_pending();
                    log::info!("Client {} disconnected", client_id);
                    self.clients.remove(&client_id);
                    self.queue_pty_input(&pending)?;
                    return Ok(());
                }
                Ok(n) => {
                    client.recv_buf.extend_from_slice(&buf[..n]);
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }

            // Flush pending PTY output so the vt state is current before
            // processing client messages (e.g. REDRAW, RESIZE snapshots).
            self.flush_pty_output();
            let needs_flush = self.process_client_recv_buf(client_id)?;
            if needs_flush {
                self.flush_all_clients();
            }
        }
    }

    fn process_client_recv_buf(&mut self, client_id: usize) -> io::Result<bool> {
        // Take the buffer out to avoid borrowing self.clients while using self.session
        let mut recv_buf = match self.clients.get_mut(&client_id) {
            Some(c) => std::mem::take(&mut c.recv_buf),
            None => return Ok(false),
        };

        let mut flush_all = false;
        for frame in proto::decode_frames(&mut recv_buf, proto::MAX_CLIENT_PAYLOAD)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        {
            if self
                .clients
                .get(&client_id)
                .is_some_and(|c| c.context_fields != 0)
            {
                // A metadata connection cannot send terminal input or resize.
                break;
            }
            match frame.msg_type {
                proto::client::SUBSCRIBE_CONTEXT => {
                    let [fields] = frame.payload.as_slice() else {
                        continue;
                    };
                    if *fields == 0 || *fields & !proto::context_fields::ALL != 0 {
                        continue;
                    }
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.diagnostic = true;
                        client.pending_snapshot = false;
                        client.send_buf.clear_unsent();
                        client.context_fields = *fields;
                    }
                    self.last_context_refresh = None;
                }
                proto::client::HELLO => match proto::parse_hello(&frame.payload) {
                    Ok((version, flags)) => {
                        log::info!(
                            "Client {} hello: proto v{}, flags 0x{:x}",
                            client_id,
                            version,
                            flags
                        );
                        if version != proto::PROTO_VERSION {
                            log::warn!(
                                "Client {} protocol v{} differs from daemon v{}",
                                client_id,
                                version,
                                proto::PROTO_VERSION
                            );
                        }
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.proto = version;
                            client.wants_history = flags & proto::hello_flags::REQUEST_HISTORY != 0;
                            client.canonical_view = flags & proto::hello_flags::CANONICAL_VIEW != 0;
                            client.hello_ack_pending = true;
                        }
                    }
                    Err(e) => {
                        log::warn!("Client {} sent invalid hello payload: {}", client_id, e);
                    }
                },
                proto::client::INPUT => {
                    let (cols, rows, mode, encoding) = self.session.input_geometry();
                    let input = if let Some(client) = self.clients.get_mut(&client_id) {
                        if client.canonical_view {
                            let physical_rows = client.view_size.map_or(rows, |(_, rows)| rows);
                            let input = client.mouse_input.transform(
                                &frame.payload,
                                cols,
                                rows,
                                physical_rows,
                                mode,
                                encoding,
                            );
                            if client.mouse_input.has_pending() {
                                client.mouse_pending_since.get_or_insert_with(Instant::now);
                            } else {
                                client.mouse_pending_since = None;
                            }
                            input
                        } else {
                            frame.payload
                        }
                    } else {
                        continue;
                    };
                    self.queue_pty_input(&input)?;
                }
                proto::client::INPUT_ORIGIN => {
                    if frame.payload.len() != 8 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid mouse origin",
                        ));
                    }
                    let row_base = i32::from_le_bytes(frame.payload[..4].try_into().unwrap());
                    let leftcol = i32::from_le_bytes(frame.payload[4..].try_into().unwrap());
                    let mut preceding = Vec::new();
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        if client.canonical_view {
                            // A new origin starts a new UI event. Never join
                            // an earlier partial report across this boundary.
                            preceding = client.mouse_input.flush_pending();
                            client.mouse_pending_since = None;
                            if row_base == i32::MIN || !(0..=1_000_000).contains(&leftcol) {
                                client.mouse_input.invalidate_origin();
                            } else {
                                client.mouse_input.set_origin(row_base, leftcol);
                            }
                        }
                    }
                    self.queue_pty_input(&preceding)?;
                }
                proto::client::RESIZE | proto::client::SET_SIZE => {
                    let (cols, rows) = match proto::parse_resize(&frame.payload) {
                        Ok(size) => size,
                        Err(e) => {
                            log::warn!("Client {} sent invalid resize payload: {}", client_id, e);
                            continue;
                        }
                    };
                    let acknowledge = frame.msg_type == proto::client::SET_SIZE;
                    if acknowledge {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.diagnostic = true;
                            client.pending_snapshot = false;
                            client.send_buf.clear_unsent();
                        }
                    }
                    let changed = self.session.resize(cols, rows)?;

                    // The latest RESIZE is authoritative for every attached
                    // client. Replacing all outbound queues prevents stale-size
                    // frames from surviving ahead of the fresh snapshot.
                    // A focus claim at the existing size must not reset native
                    // scrollback: doing so discards every window's reading cursor.
                    // Still deliver pending initial snapshots and SET_SIZE ACKs.
                    self.send_snapshot_to_all_clients(changed);
                    if acknowledge {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.queue_frame(&proto::encode(
                                proto::server::RESIZE_ACK,
                                &frame.payload,
                            ));
                        }
                        flush_all = true;
                    }
                }
                proto::client::VIEW_SIZE => {
                    let (cols, rows) = match proto::parse_resize(&frame.payload) {
                        Ok(size) => size,
                        Err(e) => {
                            log::warn!("Client {} sent invalid view size: {}", client_id, e);
                            continue;
                        }
                    };
                    if cols == 0 || rows == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid view size",
                        ));
                    }
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        if client.canonical_view {
                            let changed = client.view_size != Some((cols, rows));
                            client.view_size = Some((cols, rows));
                            if changed || client.pending_snapshot {
                                self.send_view_to_client(client_id, true);
                            }
                        }
                    }
                }
                proto::client::DETACH => {}
                proto::client::REDRAW => {
                    log::info!("Redraw requested by client {}", client_id);
                    let mut redraw_data = b"\x1b[2J\x1b[H".to_vec();
                    redraw_data.extend_from_slice(&self.session.snapshot());
                    let msg = proto::encode(proto::server::STATE_SYNC, &redraw_data);
                    for client in self.clients.values_mut() {
                        if client.canonical_view || client.diagnostic {
                            continue;
                        }
                        // The bridge anchors "old daemon" detection on the
                        // first STATE_SYNC, so a pending ACK must precede it.
                        if client.hello_ack_pending {
                            client.queue_frame(&hello_ack_message());
                            client.hello_ack_pending = false;
                        }
                        client.queue_frame(&msg);
                    }
                    let view_ids: Vec<usize> = self
                        .clients
                        .iter()
                        .filter_map(|(&id, client)| {
                            (client.canonical_view && !client.diagnostic).then_some(id)
                        })
                        .collect();
                    for id in view_ids {
                        // REDRAW is explicit native-screen recovery, even if
                        // canonical content has not changed since the last VIEW.
                        self.clients.get_mut(&id).unwrap().view_cache = None;
                        self.send_view_to_client(id, false);
                    }
                    flush_all = true;
                }
                proto::client::DUMP => {
                    log::info!("Dump requested by client {}", client_id);
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.diagnostic = true;
                        client.pending_snapshot = false;
                        client.send_buf.clear_unsent();
                    }

                    let mut pty_buf = vec![0u8; 65536];
                    self.drain_pty_output(&mut pty_buf)?;
                    if !self.pending_pty_output.is_empty() {
                        self.flush_pty_output();
                    }

                    let payload = serde_json::to_vec_pretty(&self.session.dump())
                        .map_err(io::Error::other)?;
                    let msg = proto::encode(proto::server::DUMP, &payload);
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.send_buf.clear_unsent();
                        client.queue_frame(&msg);
                    }
                    flush_all = true;
                }
                proto::client::SNAPSHOT_TEXT => {
                    log::info!("Snapshot text requested by client {}", client_id);
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.diagnostic = true;
                        client.pending_snapshot = false;
                        client.send_buf.clear_unsent();
                    }

                    let mut pty_buf = vec![0u8; 65536];
                    self.drain_pty_output(&mut pty_buf)?;
                    if !self.pending_pty_output.is_empty() {
                        self.flush_pty_output();
                    }

                    let payload = self.session.snapshot_text();
                    let msg = proto::encode(proto::server::SNAPSHOT_TEXT, payload.as_bytes());
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.send_buf.clear_unsent();
                        client.queue_frame(&msg);
                    }
                    flush_all = true;
                }
                proto::client::FULL_TEXT => {
                    log::info!("Full text requested by client {}", client_id);
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.diagnostic = true;
                        client.pending_snapshot = false;
                        client.send_buf.clear_unsent();
                    }

                    let mut pty_buf = vec![0u8; 65536];
                    self.drain_pty_output(&mut pty_buf)?;
                    if !self.pending_pty_output.is_empty() {
                        self.flush_pty_output();
                    }

                    let payload = if frame
                        .payload
                        .first()
                        .is_some_and(|flags| flags & proto::full_text_flags::ANSI != 0)
                    {
                        self.session.full_text_ansi()
                    } else {
                        self.session.full_text()
                    };
                    let msg = proto::encode(proto::server::FULL_TEXT, payload.as_bytes());
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.send_buf.clear_unsent();
                        client.queue_frame(&msg);
                    }
                    flush_all = true;
                }
                proto::client::SNAPSHOT_ANSI => {
                    log::info!("Snapshot ANSI requested by client {}", client_id);
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.diagnostic = true;
                        client.pending_snapshot = false;
                        client.send_buf.clear_unsent();
                    }

                    let mut pty_buf = vec![0u8; 65536];
                    self.drain_pty_output(&mut pty_buf)?;
                    if !self.pending_pty_output.is_empty() {
                        self.flush_pty_output();
                    }

                    let payload = self.session.snapshot_ansi();
                    let msg = proto::encode(proto::server::SNAPSHOT_ANSI, payload.as_bytes());
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.send_buf.clear_unsent();
                        client.queue_frame(&msg);
                    }
                    flush_all = true;
                }
                _ => log::warn!("Unknown message type: 0x{:02x}", frame.msg_type),
            }
        }
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.recv_buf = recv_buf;
        }
        Ok(flush_all)
    }
}

/// Coalesce paints without retaining PTY bytes or losing a reset request.
fn ready_canonical_view(
    deferred: &mut Option<bool>,
    synchronized: bool,
    replace: bool,
) -> Option<bool> {
    let replace = replace || deferred.unwrap_or(false);
    if synchronized {
        *deferred = Some(replace);
        None
    } else {
        *deferred = None;
        Some(replace)
    }
}

fn hello_ack_message() -> Vec<u8> {
    proto::encode(
        proto::server::HELLO_ACK,
        &proto::encode_hello_ack(proto::PROTO_VERSION, env!("CARGO_PKG_VERSION")),
    )
}

/// Maximum number of scrollback lines replayed on attach. Defaults to
/// unlimited (bounded in practice by the parser's scrollback capacity).
fn history_replay_limit() -> usize {
    std::env::var("PTERM_HISTORY_REPLAY_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX)
}

impl Drop for Server {
    fn drop(&mut self) {
        self.remove_socket();
    }
}

#[cfg(test)]
mod tests;
