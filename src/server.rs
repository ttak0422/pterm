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

            self.session
                .expire_synchronized_output(Instant::now(), false);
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
                    self.session
                        .expire_synchronized_output(Instant::now(), true);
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

            if self.session.exited.is_some() && self.clients.is_empty() {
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

        let pid = self.session.pty.child_pid.as_raw();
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
            .then(|| self.session.pty.foreground_executable())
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
mod tests {
    use super::*;
    use crate::session::Session;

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
        let session =
            Session::new("grep-query".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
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
        let session =
            Session::new("sync-view".into(), "sh", &["sh", "-c", "exec sleep 30"]).unwrap();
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
        server
            .session
            .expire_synchronized_output(Instant::now() + Duration::from_secs(2), false);
        server.flush_deferred_views();
        let frames = read_frames_until(&mut client, &mut received, |f| {
            f.msg_type == proto::server::VIEW
        });
        assert!(String::from_utf8_lossy(&frames.last().unwrap().payload).contains("timeout"));
        assert_eq!(server.clients[&0].deferred_view, None);

        // Exit must release the final view before EXIT, without the timeout.
        server.session.process_test_output(b"\x1b[?2026hfinal");
        server.send_view_to_client(0, false);
        server
            .session
            .expire_synchronized_output(Instant::now(), true);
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
        let dir =
            std::env::temp_dir().join(format!("pterm-existing-socket-{}", std::process::id()));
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
        let dir =
            std::env::temp_dir().join(format!("pterm-replaced-socket-{}", std::process::id()));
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
        server.session.exited = Some(23);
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
        let pid = session.pty.child_pid;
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
            let header: [u8; proto::HEADER_SIZE] = stream_bytes
                [offset..offset + proto::HEADER_SIZE]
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
        let dir =
            std::env::temp_dir().join(format!("pterm-diag-resize-test-{}", std::process::id()));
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
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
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
}
