//! Connection management for ESL.
//!
//! The library never reconnects. ESL replays nothing, so events fired while a
//! client is away are gone, and a command cut off before its reply may have run.
//! Only the application can re-read its state and decide on a retry. A command
//! pending when the connection ends fails at once with a connection error, so it
//! cannot be taken for a timeout on a live session. A system of record for live
//! calls cannot accept that gap at all: re-exec exists for it.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::time::{timeout, Instant};
use tracing::{debug, info, warn};

use crate::{
    command::{check_userauth_user, EslResponse},
    constants::{DEFAULT_TIMEOUT_MS, MAX_EVENT_QUEUE_SIZE, SOCKET_BUF_SIZE},
    error::{EslError, EslResult},
    event::EslEvent,
    protocol::{EslMessage, EslParser},
};

mod auth;
mod client;
mod reader;
mod reexec;
mod side_lane;

pub use auth::{AuthMethod, TruncatedAuthReply};
pub use client::SwallowedEventTypes;
#[cfg(unix)]
pub use reexec::ReexecHandoff;

use auth::{authenticate, AuthReply, Handshake, HandshakeDeadline};
use reader::reader_loop;
#[cfg(unix)]
use reexec::ReexecSlot;
use side_lane::SideLane;

/// Connection status for ESL client
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionStatus {
    /// ESL session is active.
    Connected,
    /// ESL session ended.
    Disconnected(DisconnectReason),
}

/// Reason for disconnection
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisconnectReason {
    /// Server sent a `text/disconnect-notice` with `Content-Disposition: disconnect`.
    ///
    /// The notice may include a `Controlled-Session-UUID` header identifying
    /// the session and a body with a human-readable message.
    #[non_exhaustive]
    ServerNotice {
        /// UUID of the controlled session, if present in the notice.
        controlled_session_uuid: Option<String>,
        /// Body text from the disconnect notice (e.g. "Disconnected, goodbye.").
        body: Option<String>,
    },
    /// Liveness timeout exceeded without any inbound traffic
    HeartbeatExpired,
    /// TCP I/O error (io::Error is not Clone, so we store the message)
    IoError(String),
    /// Clean EOF on the TCP connection
    ConnectionClosed,
    /// Client called disconnect()
    ClientRequested,
    /// Client initiated re-exec teardown
    #[cfg(unix)]
    ReexecTeardown,
    /// Protocol-level desync (e.g. unsolicited auth/request after login)
    ProtocolError(String),
    /// Connection rejected by ACL (`text/rude-rejection`)
    AccessDenied(String),
    /// The application dropped its [`EslEventStream`]; the reader stopped at
    /// the next event, error or late reply it had to deliver, or at a re-exec
    /// teardown.
    EventStreamDropped,
}

impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisconnectReason::ServerNotice {
                controlled_session_uuid,
                ..
            } => {
                if let Some(uuid) = controlled_session_uuid {
                    write!(f, "server sent disconnect notice (session {})", uuid)
                } else {
                    write!(f, "server sent disconnect notice")
                }
            }
            DisconnectReason::HeartbeatExpired => write!(f, "liveness timeout expired"),
            DisconnectReason::IoError(msg) => write!(f, "I/O error: {}", msg),
            DisconnectReason::ConnectionClosed => write!(f, "connection closed"),
            DisconnectReason::ClientRequested => write!(f, "client requested disconnect"),
            #[cfg(unix)]
            DisconnectReason::ReexecTeardown => write!(f, "re-exec teardown"),
            DisconnectReason::ProtocolError(msg) => write!(f, "protocol error: {}", msg),
            DisconnectReason::AccessDenied(msg) => write!(f, "access denied: {}", msg),
            DisconnectReason::EventStreamDropped => write!(f, "event stream dropped"),
        }
    }
}

/// Establish a TCP connection within the handshake's deadline.
async fn tcp_connect_with_timeout(
    host: &str,
    port: u16,
    deadline: &HandshakeDeadline,
) -> EslResult<TcpStream> {
    let timeout_ms = deadline.timeout_ms();
    // tokio polls the connect before the timer, so a fast one would beat it.
    if deadline
        .remaining()
        .is_zero()
    {
        return Err(EslError::ConnectTimeout { timeout_ms });
    }
    let tcp_result = timeout(deadline.remaining(), TcpStream::connect((host, port))).await;

    match tcp_result {
        Ok(Ok(s)) => {
            debug!("[CONNECT] TCP connection established");
            Ok(s)
        }
        Ok(Err(e)) => {
            warn!("[CONNECT] TCP connect failed: {}", e);
            Err(EslError::Io(e))
        }
        Err(_) => {
            warn!("[CONNECT] TCP connect timed out after {}ms", timeout_ms);
            Err(EslError::ConnectTimeout { timeout_ms })
        }
    }
}

/// What one [`read_into_parser`] call observed on the socket.
enum ReadStep {
    /// Bytes arrived and were handed to the parser.
    Fed,
    /// The peer closed the connection cleanly.
    Eof,
    /// Nothing arrived before `read_timeout` elapsed.
    Idle,
}

/// Read once into `parser`, the step both the auth handshake and the reader
/// loop take between `parse_message` calls.
///
/// The caller owns what an idle tick means: a handshake deadline for one, a
/// liveness check for the other.
async fn read_into_parser<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    parser: &mut EslParser,
    read_buffer: &mut [u8],
    read_timeout: Duration,
) -> EslResult<ReadStep> {
    use tokio::io::AsyncReadExt;

    let bytes_read = match timeout(read_timeout, stream.read(read_buffer)).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => return Err(EslError::Io(e)),
        Err(_) => return Ok(ReadStep::Idle),
    };
    if bytes_read == 0 {
        return Ok(ReadStep::Eof);
    }
    parser.add_data(&read_buffer[..bytes_read])?;
    Ok(ReadStep::Fed)
}

/// Connection mode for ESL
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionMode {
    /// Inbound connection - client connects to FreeSWITCH
    Inbound,
    /// Outbound connection - FreeSWITCH connects to client
    Outbound,
}

/// Default command timeout in milliseconds (5 seconds)
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 5000;

/// How long a command may take from the start of its write to its reply.
#[derive(Debug, Clone, Copy)]
enum ReplyWait {
    /// The connection's [`EslClient::set_command_timeout`], read once the
    /// writer is held.
    ConnectionDefault,
    /// Until the reply or the end of the connection.
    Unbounded,
    For(Duration),
}

impl ReplyWait {
    /// A caller's timeout, where `None` and zero both mean none.
    fn per_call(timeout: Option<Duration>) -> Self {
        match timeout {
            Some(timeout) if !timeout.is_zero() => Self::For(timeout),
            _ => Self::Unbounded,
        }
    }
}

/// Milliseconds for an error or a log line, saturating rather than wrapping.
fn saturating_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds for a stored timeout where 0 means none: a non-zero duration
/// under a millisecond rounds up instead of switching the timeout off.
fn stored_millis(duration: Duration) -> u64 {
    if duration.is_zero() {
        return 0;
    }
    saturating_millis(duration).max(1)
}

/// One command sent on a connection, numbered in send order.
///
/// [`EslError::CommandTimeout`] hands it out and the [`EslError::LateReply`]
/// answering the same command carries it back. Unique per connection only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CommandTicket(pub(crate) u64);

impl fmt::Display for CommandTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Slot for the in-flight command waiter and the replies still owed.
///
/// ESL carries no correlation IDs and the switch answers in order, so every
/// reply it owes belongs to the installed waiter or to a ticket in `stale`,
/// oldest first. A command that timed out, or whose future was dropped while
/// it waited, moves to `stale`; its reply is then delivered as
/// [`EslError::LateReply`] and never reaches the next waiter. A waiter found on
/// install is such a dropped command's. One dropped before its write completed
/// left an unknown prefix of its command on the wire: no reply can be assumed
/// owed and the next command cannot be framed after it, so the connection is
/// closed instead.
struct PendingReply {
    /// Waiter for the currently in-flight command (`None` between commands).
    waiting: Option<Waiter>,
    /// Commands whose reply is owed but nobody awaits. Non-empty coexists with
    /// `waiting: Some`: the next command installs while one is still in flight.
    stale: VecDeque<CommandTicket>,
    /// Replies a previous process image left owed, answered before any of
    /// this connection's. A count, since it is caller input read back after
    /// `exec()`: a queue of that many tickets could exhaust memory.
    inherited: u64,
    /// Ticket of the next inherited reply; inherited tickets run from 0 and
    /// this connection's commands start after them.
    next_inherited_ticket: u64,
    next_ticket: u64,
    /// Set by the reader loop on exit and checked under this same lock before a
    /// waiter is installed, which closes the window after `is_connected()`.
    reader_dead: bool,
}

impl PendingReply {
    /// `owed` replies a previous process image left unanswered.
    fn new(owed: usize) -> Self {
        let inherited = u64::try_from(owed).unwrap_or(u64::MAX);
        Self {
            waiting: None,
            stale: VecDeque::new(),
            inherited,
            next_inherited_ticket: 0,
            next_ticket: inherited,
            reader_dead: false,
        }
    }

    /// The ticket of the oldest reply owed to nobody waiting, taken off the
    /// books: inherited replies come before this connection's own.
    fn take_owed(&mut self) -> Option<CommandTicket> {
        if self.inherited > 0 {
            self.inherited -= 1;
            let ticket = CommandTicket(self.next_inherited_ticket);
            self.next_inherited_ticket += 1;
            return Some(ticket);
        }
        self.stale
            .pop_front()
    }

    /// Replies owed to nobody waiting, saturating.
    #[cfg(unix)]
    fn owed_count(&self) -> usize {
        usize::try_from(self.inherited)
            .unwrap_or(usize::MAX)
            .saturating_add(
                self.stale
                    .len(),
            )
    }

    fn forget_owed(&mut self) {
        self.inherited = 0;
        self.stale
            .clear();
    }

    /// Installs the waiter for a command about to be written, or reports that
    /// a previous command was dropped mid-write. The returned flag is the
    /// writer's to set once its write completes.
    fn install(
        &mut self,
        tx: oneshot::Sender<EslMessage>,
    ) -> Result<(CommandTicket, Arc<AtomicBool>), AbandonedMidWrite> {
        if let Some(abandoned) = self
            .waiting
            .take()
        {
            if !abandoned
                .written
                .load(Ordering::Acquire)
            {
                return Err(AbandonedMidWrite);
            }
            self.stale
                .push_back(abandoned.ticket);
        }
        let written = Arc::new(AtomicBool::new(false));
        let ticket = CommandTicket(self.next_ticket);
        self.waiting = Some(Waiter {
            ticket,
            tx,
            written: written.clone(),
        });
        // Wraps only after an inherited count near u64::MAX, itself bogus.
        self.next_ticket = self
            .next_ticket
            .wrapping_add(1);
        Ok((ticket, written))
    }
}

/// The command awaiting the next reply.
struct Waiter {
    ticket: CommandTicket,
    tx: oneshot::Sender<EslMessage>,
    /// Set with no await point after the write completes, so a future
    /// dropped after its write cannot leave it unset.
    written: Arc<AtomicBool>,
}

/// The command's end of the reply channel. The reader may have put the reply
/// in it when the command's future is dropped; it is then reported late.
struct ReplyReceiver<'a> {
    rx: oneshot::Receiver<EslMessage>,
    ticket: CommandTicket,
    shared: &'a SharedState,
}

impl Drop for ReplyReceiver<'_> {
    fn drop(&mut self) {
        // Closed first: from here the reader keeps the reply and reports it.
        self.rx
            .close();
        if let Ok(message) = self
            .rx
            .try_recv()
        {
            // Logged either way.
            let _delivered = self
                .shared
                .report_stray_reply(late_reply(self.ticket, message));
        }
        #[cfg(test)]
        reader::run_test_hook(
            &self
                .shared
                .reply_guard_done,
        );
    }
}

fn late_reply(ticket: CommandTicket, message: EslMessage) -> EslError {
    EslError::LateReply {
        response: Box::new(EslResponse::from_message(message)),
        ticket,
    }
}

/// A command's future was dropped before its bytes all reached the socket.
struct AbandonedMidWrite;

/// A liveness check as [`EslClient::set_liveness_timeout`] armed it.
#[derive(Clone, Copy)]
struct Liveness {
    threshold: Duration,
    armed_at: Instant,
}

/// Shared state between EslClient and the reader task
struct SharedState {
    pending_reply: Mutex<PendingReply>,
    /// Connection status sender (shared so disconnect() can set ClientRequested)
    status_tx: watch::Sender<ConnectionStatus>,
    /// `None` while the liveness check is disabled
    liveness: std::sync::Mutex<Option<Liveness>>,
    /// Command response timeout in milliseconds (0 = none)
    command_timeout_ms: AtomicU64,
    side_lane: SideLane,
    /// Total count of dropped events
    dropped_event_count: AtomicU64,
    /// Dispatches that had to wait for queue capacity
    event_stall_count: AtomicU64,
    /// Accumulated nanoseconds spent waiting for queue capacity
    event_stall_nanos: AtomicU64,
    /// Auth reply from inbound connect (None for outbound)
    auth: Option<AuthReply>,
    /// Whether this is an inbound or outbound ESL connection
    mode: ConnectionMode,
    /// Set while a teardown waits for the reader's answer
    #[cfg(unix)]
    liveness_paused: AtomicBool,
    #[cfg(unix)]
    reexec: ReexecSlot,
    /// Run by the reader before dispatching its next message.
    #[cfg(test)]
    induced_panic: std::sync::Mutex<Option<fn()>>,
    /// Run by the reader once a lost re-exec has reached the teardown caller,
    /// which may then be woken.
    #[cfg(test)]
    after_reexec_report: std::sync::Mutex<Option<fn()>>,
    /// Run by the reader as it takes a re-exec it will not refuse for a full
    /// queue, before it reads anything for it.
    #[cfg(test)]
    reexec_accepted: std::sync::Mutex<Option<fn()>>,
    /// Run by the reader as it asks for the pending-reply lock with a reply
    /// in hand.
    #[cfg(test)]
    before_reply_lock: std::sync::Mutex<Option<fn()>>,
    /// Run by a command's reply guard once it has looked for a reply, before
    /// its receiver is gone.
    #[cfg(test)]
    reply_guard_done: std::sync::Mutex<Option<fn()>>,
}

impl SharedState {
    /// Moves the status from `Connected` to `Disconnected(reason)`. The first
    /// reason stands: a later one, such as the EOF the switch answers a
    /// `disconnect()` with, is a consequence of it. `false` when the
    /// connection had already ended.
    fn publish_disconnect(&self, reason: DisconnectReason) -> bool {
        self.status_tx
            .send_if_modified(|status| {
                if !matches!(status, ConnectionStatus::Connected) {
                    return false;
                }
                *status = ConnectionStatus::Disconnected(reason);
                true
            })
    }

    /// Hands a reply no command is awaiting to the caller, who alone can tell
    /// what the switch answered. `false` when the event stream is gone.
    #[must_use]
    fn report_stray_reply(&self, reply: EslError) -> bool {
        // Display names the content type and lengths, never the text.
        let described = reply.to_string();
        let delivered = self
            .side_lane
            .push_reply(reply);
        if delivered {
            warn!("{described}; delivered on the event stream");
        } else {
            warn!("{described}; not delivered, the event stream has ended");
        }
        delivered
    }

    fn liveness(&self) -> std::sync::MutexGuard<'_, Option<Liveness>> {
        self.liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn count_dropped_event(&self) {
        self.dropped_event_count
            .fetch_add(1, Ordering::Relaxed);
        self.side_lane
            .wake();
    }

    fn dropped_events(&self) -> u64 {
        self.dropped_event_count
            .load(Ordering::Relaxed)
    }
}

/// What the reader does when the event queue is full.
///
/// Waiting is only sound on a connection that issues no commands: the reader
/// serves replies from the same loop, and the switch's listener stops reading
/// while its write to us is stalled, so a command sent during a wait times out
/// and its reply arrives as `EslError::LateReply`. An events-only connection still issues
/// commands when it subscribes and re-subscribes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EventOverflow {
    /// Drop the arriving event and count it; [`EslEventStream::recv`] reports
    /// the count as `EslError::QueueFull`. A reply delivered on the stream
    /// (`LateReply`, `UnsolicitedReply`) takes no slot and is never dropped
    /// for a full queue.
    #[default]
    DropIncoming,
    /// Wait up to this long for capacity, the budget of one stall. Once it runs
    /// out, arriving events are dropped and counted without waiting until one
    /// fits again; the next full queue then has the whole budget.
    ///
    /// A budget near the switch's own send-retry window trades a counted loss
    /// for a truncated event on the wire: `switch_socket_send` gives up after
    /// it, and the event-write site in `mod_event_socket.c` does not check the
    /// result. Keep it well short of that.
    BlockFor(Duration),
}

/// Options for ESL connection configuration.
///
/// Controls parameters that are fixed at connection time, such as the event
/// queue capacity and connect timeout. Use [`Default::default()`] for standard settings.
#[derive(Debug, Clone)]
pub struct EslConnectOptions {
    event_queue_size: usize,
    connect_timeout: Duration,
    strict_header_utf8: bool,
    event_overflow: EventOverflow,
    owed_replies: usize,
}

impl EslConnectOptions {
    /// Create default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the event queue capacity. Zero is taken as one, and a size past the
    /// largest tokio's channel holds as that size.
    pub fn with_event_queue_size(mut self, size: usize) -> Self {
        self.event_queue_size = size;
        self
    }

    /// Set the deadline for the TCP connect and the auth handshake together.
    ///
    /// Zero is a deadline already past, so the connect fails with
    /// [`EslError::ConnectTimeout`]; it does not mean no timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Strict UTF-8 validation on event-body header values.
    ///
    /// When `true`, invalid UTF-8 in percent-decoded event-body values returns
    /// `EslError::InvalidUtf8InHeader` and stops the stream. When `false`
    /// (default), invalid bytes are decoded lossily (U+FFFD) and surfaced via
    /// `EslEvent::lossy_values()` for inspection/recovery.
    pub fn with_strict_header_utf8(mut self, strict: bool) -> Self {
        self.strict_header_utf8 = strict;
        self
    }

    /// Set what the reader does when the event queue is full.
    pub fn with_event_overflow(mut self, overflow: EventOverflow) -> Self {
        self.event_overflow = overflow;
        self
    }

    /// Replies the switch still owes the process image that handed this
    /// socket over, from [`ReexecHandoff::owed_replies`](crate::ReexecHandoff::owed_replies).
    ///
    /// Read only by [`EslClient::adopt_stream_with_options`]: the first `n`
    /// replies then arrive as [`EslError::LateReply`] under tickets no command
    /// here was given, instead of being taken as the next commands' own. A
    /// connection this process opened owes nothing, so `connect` and
    /// `accept_outbound` ignore it.
    pub fn with_owed_replies(mut self, n: usize) -> Self {
        self.owed_replies = n;
        self
    }

    /// Capacity of the mpsc channel delivering events. Default: 1000.
    pub fn event_queue_size(&self) -> usize {
        self.event_queue_size
    }

    /// One deadline from the start of the TCP connect through the auth reply,
    /// the auth command's write included; a timeout too large to add to the
    /// current time is none. Default: 2s.
    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Whether to fail on invalid UTF-8 in event-body values. Default: false.
    pub fn strict_header_utf8(&self) -> bool {
        self.strict_header_utf8
    }

    /// Full-queue behaviour. Default: [`EventOverflow::DropIncoming`].
    pub fn event_overflow(&self) -> EventOverflow {
        self.event_overflow
    }

    /// Replies owed on an adopted socket. Default: 0.
    pub fn owed_replies(&self) -> usize {
        self.owed_replies
    }
}

impl Default for EslConnectOptions {
    fn default() -> Self {
        Self {
            event_queue_size: MAX_EVENT_QUEUE_SIZE,
            connect_timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            strict_header_utf8: false,
            event_overflow: EventOverflow::DropIncoming,
            owed_replies: 0,
        }
    }
}

/// ESL client handle (Clone + Send)
///
/// Commands are serialized through the writer mutex. The reader task
/// routes replies to the pending oneshot channel.
#[derive(Clone)]
pub struct EslClient {
    writer: Arc<Mutex<OwnedWriteHalf>>,
    shared: Arc<SharedState>,
    status_rx: watch::Receiver<ConnectionStatus>,
}

impl std::fmt::Debug for EslClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EslClient")
            .field("connected", &self.is_connected())
            .finish()
    }
}

/// Event stream receiver (!Clone)
///
/// Receives events from the background reader task via an mpsc channel.
///
/// Events are delivered as `Result<EslEvent, EslError>`. An
/// `Err(EslError::QueueFull { dropped, .. })` says how many events were dropped
/// because the application fell behind. It comes at the next [`recv`](Self::recv),
/// ahead of the events still queued; while any are, one is returned before the
/// next report. Every drop is reported once, so the values add up to
/// [`EslClient::dropped_event_count`]. [`EventOverflow`] trades those drops for a
/// bounded stall.
///
/// A reply no command was waiting for ([`EslError::LateReply`],
/// [`EslError::UnsolicitedReply`]) also comes ahead of the queued events, however
/// full the queue is.
pub struct EslEventStream {
    rx: mpsc::Receiver<Result<EslEvent, EslError>>,
    status_rx: watch::Receiver<ConnectionStatus>,
    shared: Arc<SharedState>,
    /// The last `QueueFull` returned has had no queued item after it.
    queue_full_returned: bool,
}

impl std::fmt::Debug for EslEventStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EslEventStream")
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl EslClient {
    /// Connect to FreeSWITCH (inbound mode) with the shared `auth` password.
    ///
    /// Shorthand for [`connect_with_auth`](Self::connect_with_auth) with
    /// [`AuthMethod::password`] and default options.
    pub async fn connect(
        host: &str,
        port: u16,
        password: &str,
    ) -> EslResult<(Self, EslEventStream)> {
        Self::connect_with_auth(
            host,
            port,
            AuthMethod::password(password),
            EslConnectOptions::default(),
        )
        .await
    }

    /// Connect with the shared `auth` password and custom options.
    ///
    /// Shorthand for [`connect_with_auth`](Self::connect_with_auth) with
    /// [`AuthMethod::password`].
    pub async fn connect_with_options(
        host: &str,
        port: u16,
        password: &str,
        options: EslConnectOptions,
    ) -> EslResult<(Self, EslEventStream)> {
        Self::connect_with_auth(host, port, AuthMethod::password(password), options).await
    }

    /// Connect to FreeSWITCH (inbound mode), authenticating with `method`.
    ///
    /// The credential lives only in the [`AuthMethod`]; every other connect
    /// constructor is a shorthand for this one. A directory user must be
    /// spelled `user@domain`; any other is refused with
    /// [`EslError::InvalidAuthUser`] before the switch is dialed.
    pub async fn connect_with_auth(
        host: &str,
        port: u16,
        method: AuthMethod,
        options: EslConnectOptions,
    ) -> EslResult<(Self, EslEventStream)> {
        if let AuthMethod::User { user, .. } = &method {
            check_userauth_user(user)?;
        }

        info!("Connecting to FreeSWITCH at {}:{}", host, port);

        let deadline = HandshakeDeadline::starting_now(options.connect_timeout);
        let mut stream = tcp_connect_with_timeout(host, port, &deadline).await?;
        let mut parser = EslParser::new().with_strict_header_utf8(options.strict_header_utf8());
        let mut read_buffer = [0u8; SOCKET_BUF_SIZE];

        let auth = authenticate(
            &mut Handshake {
                stream: &mut stream,
                parser: &mut parser,
                read_buffer: &mut read_buffer,
            },
            &method,
            &deadline,
        )
        .await?;

        info!("Successfully connected and authenticated to FreeSWITCH");
        Ok(Self::split_and_spawn_with_options(
            stream,
            parser,
            options.with_owed_replies(0),
            Some(auth),
            ConnectionMode::Inbound,
        ))
    }

    /// Accept outbound connection from FreeSWITCH.
    ///
    /// After `accept_outbound`, you MUST call [`Self::connect_session`] before
    /// any other command. Calling [`Self::api`], [`Self::subscribe_events`],
    /// etc. before `connect_session()` will leave the channel in an undefined
    /// state. See [`docs/outbound-esl-quirks.md`](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md)
    /// for full context.
    pub async fn accept_outbound(listener: &TcpListener) -> EslResult<(Self, EslEventStream)> {
        Self::accept_outbound_with_options(listener, EslConnectOptions::default()).await
    }

    /// Accept outbound connection from FreeSWITCH with custom options.
    ///
    /// After accepting, you MUST call [`Self::connect_session`] before any
    /// other command. Calling [`Self::api`], [`Self::subscribe_events`], etc.
    /// before `connect_session()` will leave the channel in an undefined
    /// state. See [`docs/outbound-esl-quirks.md`](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md)
    /// for full context.
    pub async fn accept_outbound_with_options(
        listener: &TcpListener,
        options: EslConnectOptions,
    ) -> EslResult<(Self, EslEventStream)> {
        info!("Waiting for outbound connection from FreeSWITCH");

        let (stream, addr) = listener
            .accept()
            .await
            .map_err(EslError::Io)?;
        info!("Accepted outbound connection from {}", addr);

        Ok(Self::accept_outbound_stream_with_options(stream, options))
    }

    /// Create an outbound-mode client from an already-accepted `TcpStream`.
    ///
    /// Use this when you need control over the accept step (e.g. for
    /// timeouts or custom accept logic).
    ///
    /// After this call, you MUST call [`Self::connect_session`] before any
    /// other command. Calling [`Self::api`], [`Self::subscribe_events`], etc.
    /// before `connect_session()` will leave the channel in an undefined
    /// state. See [`docs/outbound-esl-quirks.md`](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md)
    /// for full context.
    pub fn accept_outbound_stream(stream: TcpStream) -> (Self, EslEventStream) {
        Self::accept_outbound_stream_with_options(stream, EslConnectOptions::default())
    }

    /// Create an outbound-mode client from an already-accepted `TcpStream`
    /// with custom options.
    ///
    /// After this call, you MUST call [`Self::connect_session`] before any
    /// other command. Calling [`Self::api`], [`Self::subscribe_events`], etc.
    /// before `connect_session()` will leave the channel in an undefined
    /// state. See [`docs/outbound-esl-quirks.md`](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md)
    /// for full context.
    pub fn accept_outbound_stream_with_options(
        stream: TcpStream,
        options: EslConnectOptions,
    ) -> (Self, EslEventStream) {
        Self::split_and_spawn_with_options(
            stream,
            EslParser::new().with_strict_header_utf8(options.strict_header_utf8()),
            options.with_owed_replies(0),
            None,
            ConnectionMode::Outbound,
        )
    }

    /// Create an `EslClient` from an already-authenticated TCP stream.
    ///
    /// Used after re-exec: the previous process already authenticated and
    /// subscribed to events. The `residual_bytes` are any unparsed data
    /// left in the previous parser buffer (from
    /// [`teardown_for_reexec()`](Self::teardown_for_reexec)). Pass the
    /// handoff's owed reply count through
    /// [`EslConnectOptions::with_owed_replies`]: without it, a reply owed to
    /// the previous process can be taken as the answer to this one's command.
    ///
    /// FreeSWITCH server-side event subscriptions survive across `exec()`.
    /// Events will arrive immediately, so the caller should be ready to
    /// consume them before calling this method.
    pub fn adopt_stream_with_options(
        stream: TcpStream,
        residual_bytes: &[u8],
        options: EslConnectOptions,
    ) -> EslResult<(Self, EslEventStream)> {
        let mut parser = EslParser::new().with_strict_header_utf8(options.strict_header_utf8());
        if !residual_bytes.is_empty() {
            parser.add_data(residual_bytes)?;
        }
        Ok(Self::split_and_spawn_with_options(
            stream,
            parser,
            options,
            None,
            ConnectionMode::Inbound,
        ))
    }

    fn split_and_spawn_with_options(
        stream: TcpStream,
        parser: EslParser,
        options: EslConnectOptions,
        auth: Option<AuthReply>,
        mode: ConnectionMode,
    ) -> (Self, EslEventStream) {
        let queue_size = options
            .event_queue_size
            .clamp(1, tokio::sync::Semaphore::MAX_PERMITS);

        let (read_half, write_half) = stream.into_split();

        let (status_tx, status_rx) = watch::channel(ConnectionStatus::Connected);
        let status_rx2 = status_tx.subscribe();

        let shared = Arc::new(SharedState {
            pending_reply: Mutex::new(PendingReply::new(options.owed_replies)),
            status_tx,
            liveness: std::sync::Mutex::new(None),
            command_timeout_ms: AtomicU64::new(DEFAULT_COMMAND_TIMEOUT_MS),
            side_lane: SideLane::default(),
            dropped_event_count: AtomicU64::new(0),
            event_stall_count: AtomicU64::new(0),
            event_stall_nanos: AtomicU64::new(0),
            auth,
            mode,
            #[cfg(unix)]
            liveness_paused: AtomicBool::new(false),
            #[cfg(unix)]
            reexec: ReexecSlot::default(),
            #[cfg(test)]
            induced_panic: std::sync::Mutex::new(None),
            #[cfg(test)]
            after_reexec_report: std::sync::Mutex::new(None),
            #[cfg(test)]
            reexec_accepted: std::sync::Mutex::new(None),
            #[cfg(test)]
            before_reply_lock: std::sync::Mutex::new(None),
            #[cfg(test)]
            reply_guard_done: std::sync::Mutex::new(None),
        });
        let (event_tx, event_rx) = mpsc::channel(queue_size);

        tokio::spawn(reader_loop(
            read_half,
            parser,
            shared.clone(),
            event_tx,
            options.event_overflow,
        ));

        let stream = EslEventStream {
            rx: event_rx,
            status_rx: status_rx2,
            shared: shared.clone(),
            queue_full_returned: false,
        };

        let client = EslClient {
            writer: Arc::new(Mutex::new(write_half)),
            shared,
            status_rx,
        };

        (client, stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Secret;
    use crate::protocol::MessageType;
    use freeswitch_types::EslHeaders;

    /// Refused before any socket opens, however the method was built and
    /// without quoting the user back. Nothing says the switch refused it.
    #[tokio::test]
    async fn a_user_the_switch_cannot_read_is_refused_before_dialing() {
        for user in [
            "nodomain-sentinel",
            "sentinel@",
            "@sentinel",
            "sentinel@a:b",
            "",
        ] {
            let built = AuthMethod::user(user, "pass").expect_err(user);
            let by_hand = AuthMethod::User {
                user: user.into(),
                password: Secret::new("pass"),
            };
            let connected =
                EslClient::connect_with_auth("localhost", 1, by_hand, EslConnectOptions::new())
                    .await
                    .expect_err(user);
            for err in [built, connected] {
                assert!(!err.is_connection_error(), "{user:?}: {err:?}");
                assert!(!err.is_recoverable(), "{user:?}: {err:?}");
                assert!(
                    !matches!(err, EslError::AuthenticationFailed { .. }),
                    "{user:?}: {err:?}"
                );
                assert!(
                    !err.to_string()
                        .contains("sentinel"),
                    "{err}"
                );
            }
        }
    }

    /// The disconnect reason after the reader panics on its next message.
    async fn reason_after_reader_panic(hook: fn()) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("[::1]:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let (client_stream, accept_result) =
            tokio::join!(TcpStream::connect(addr), listener.accept());
        let (mut server_stream, _) = accept_result.unwrap();
        let (client, mut events) = EslClient::split_and_spawn_with_options(
            client_stream.unwrap(),
            EslParser::new(),
            EslConnectOptions::default(),
            None,
            ConnectionMode::Inbound,
        );
        *client
            .shared
            .induced_panic
            .lock()
            .unwrap() = Some(hook);
        server_stream
            .write_all(b"Content-Type: command/reply\nReply-Text: +OK\n\n")
            .await
            .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the reader exits");
        assert!(end.is_none(), "{end:?}");
        match client.status() {
            ConnectionStatus::Disconnected(DisconnectReason::IoError(reason)) => reason,
            other => panic!("expected IoError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reader_panic_reports_its_str_payload() {
        let reason = reason_after_reader_panic(|| panic!("static-payload-sentinel")).await;
        assert!(reason.contains("static-payload-sentinel"), "{reason}");
    }

    #[tokio::test]
    async fn a_reader_panic_reports_its_string_payload() {
        let reason = reason_after_reader_panic(|| {
            let n = 42;
            panic!("formatted-payload-sentinel {n}")
        })
        .await;
        assert!(reason.contains("formatted-payload-sentinel 42"), "{reason}");
    }

    #[tokio::test]
    async fn a_reader_panic_without_a_message_says_so() {
        let reason = reason_after_reader_panic(|| std::panic::panic_any(7u8)).await;
        assert!(reason.contains("non-string payload"), "{reason}");
    }

    #[tokio::test]
    async fn write_failure_clears_pending_waiting() {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("[::1]:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let (client_stream, accept_result) =
            tokio::join!(TcpStream::connect(addr), listener.accept());
        let (_server_stream, _) = accept_result.unwrap();

        let (client, _events) = EslClient::split_and_spawn_with_options(
            client_stream.unwrap(),
            EslParser::new(),
            EslConnectOptions::default(),
            None,
            ConnectionMode::Inbound,
        );

        // Shut down the write half directly: the status watch stays Connected
        // and the reader stays alive, isolating send_command's write-error
        // path (reachable via the public API only through a disconnect()
        // race, since disconnect() flips the status before the shutdown).
        client
            .writer
            .lock()
            .await
            .shutdown()
            .await
            .unwrap();
        assert!(client.is_connected());

        let err = client
            .noop()
            .await
            .expect_err("write on a shut-down half must fail");
        assert!(matches!(err, EslError::Io(_)), "got: {err}");
        // An I/O error may follow a partial write, so the stream is closed.
        assert!(
            matches!(
                client.status(),
                ConnectionStatus::Disconnected(DisconnectReason::IoError(_))
            ),
            "{:?}",
            client.status()
        );

        // The failed command must not leave its waiter installed, and no
        // stale reply can be in flight for a command that never hit the wire.
        {
            let pending = client
                .shared
                .pending_reply
                .lock()
                .await;
            assert!(
                pending
                    .waiting
                    .is_none(),
                "waiting slot must be cleared on write failure"
            );
            assert!(pending
                .stale
                .is_empty());
        }

        // The write error closed the connection, so teardown reports it lost,
        // not a phantom "command still in-flight".
        #[cfg(unix)]
        {
            let result = client
                .teardown_for_reexec()
                .await;
            assert!(
                matches!(result, Err(EslError::ReexecReaderLost { .. })),
                "{result:?}"
            );
        }
    }

    /// The reader takes the waiter after the timeout fired but before
    /// `send_command` re-locks: the reply was delivered, so the command
    /// succeeds instead of timing out with its reply lost.
    #[tokio::test]
    async fn reply_delivered_inside_the_timeout_window_is_returned() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("[::1]:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let (client_stream, accept_result) =
            tokio::join!(TcpStream::connect(addr), listener.accept());
        let (mut server_stream, _) = accept_result.unwrap();
        let (client, _events) = EslClient::split_and_spawn_with_options(
            client_stream.unwrap(),
            EslParser::new(),
            EslConnectOptions::default(),
            None,
            ConnectionMode::Inbound,
        );
        let timeout = Duration::from_millis(300);
        client.set_command_timeout(timeout);

        let cmd = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .api("status")
                    .await
            }
        });
        let mut written = Vec::new();
        while !written.ends_with(b"\n\n") {
            let mut buf = [0u8; 256];
            let n = server_stream
                .read(&mut buf)
                .await
                .unwrap();
            assert!(n > 0, "client closed before writing its command");
            written.extend_from_slice(&buf[..n]);
        }

        // tokio's Mutex grants in request order: the reader queues on the lock
        // first, the timed-out send_command second.
        let held = client
            .shared
            .pending_reply
            .lock()
            .await;
        server_stream
            .write_all(b"Content-Type: api/response\nContent-Length: 6\n\nwindow")
            .await
            .unwrap();
        tokio::time::sleep(timeout + Duration::from_millis(200)).await;
        drop(held);

        let response = cmd
            .await
            .unwrap()
            .expect("the reply arrived, so the command did not time out");
        assert_eq!(response.body(), Some("window"));
    }

    /// A client over a socket whose server end the test drives by hand.
    pub(super) async fn hand_driven_pair() -> (TcpStream, EslClient, EslEventStream) {
        hand_driven_pair_with(EslConnectOptions::default()).await
    }

    pub(super) async fn hand_driven_pair_with(
        options: EslConnectOptions,
    ) -> (TcpStream, EslClient, EslEventStream) {
        let listener = TcpListener::bind("[::1]:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let (client_stream, accept_result) =
            tokio::join!(TcpStream::connect(addr), listener.accept());
        let (server_stream, _) = accept_result.unwrap();
        let (client, events) = EslClient::split_and_spawn_with_options(
            client_stream.unwrap(),
            EslParser::new().with_strict_header_utf8(options.strict_header_utf8()),
            options,
            None,
            ConnectionMode::Inbound,
        );
        (server_stream, client, events)
    }

    pub(super) const HEARTBEAT: &str =
        "Content-Type: text/event-plain\nContent-Length: 22\n\nEvent-Name: HEARTBEAT\n";

    /// Reads one command off the server's end of a [`hand_driven_pair`].
    pub(super) async fn read_command(server: &mut TcpStream) {
        use tokio::io::AsyncReadExt;

        let mut read = Vec::new();
        while !read.ends_with(b"\n\n") {
            let mut buf = [0u8; 256];
            let n = server
                .read(&mut buf)
                .await
                .unwrap();
            assert!(n > 0, "client closed before writing its command");
            read.extend_from_slice(&buf[..n]);
        }
    }

    pub(super) async fn write(server: &mut TcpStream, bytes: &str) {
        use tokio::io::AsyncWriteExt;

        server
            .write_all(bytes.as_bytes())
            .await
            .unwrap();
    }

    pub(super) fn api_reply(body: &str) -> String {
        format!(
            "Content-Type: api/response\nContent-Length: {}\n\n{body}",
            body.len()
        )
    }

    /// Polls `command` until the server has read it whole.
    async fn until_written(
        command: &mut (impl std::future::Future<Output = EslResult<EslResponse>> + Unpin),
        server: &mut TcpStream,
    ) {
        tokio::select! {
            biased;
            early = command => panic!("no reply was sent: {early:?}"),
            () = read_command(server) => {}
        }
    }

    pub(super) async fn next_item(
        events: &mut EslEventStream,
    ) -> Option<Result<EslEvent, EslError>> {
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("an item or the end of the stream arrives")
    }

    pub(super) async fn assert_late_reply(events: &mut EslEventStream, ticket: u64, body: &str) {
        match next_item(events).await {
            Some(Err(EslError::LateReply {
                response,
                ticket: late,
            })) => {
                assert_eq!(late, CommandTicket(ticket));
                assert_eq!(response.body(), Some(body));
            }
            other => panic!("expected LateReply, got {other:?}"),
        }
    }

    /// The caller's select takes the event and drops the command, whose reply
    /// the reader handed over in the same read.
    #[tokio::test]
    async fn a_reply_handed_to_a_command_then_dropped_is_a_late_reply() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        let mut command = Box::pin(client.api("status"));
        until_written(&mut command, &mut server).await;
        write(&mut server, &format!("{HEARTBEAT}{}", api_reply("handed"))).await;

        tokio::select! {
            biased;
            item = events.recv() => assert!(matches!(item, Some(Ok(_))), "{item:?}"),
            reply = &mut command => panic!("the event branch is polled first: {reply:?}"),
        }
        drop(command);
        assert_late_reply(&mut events, 0, "handed").await;

        let mut next = Box::pin(client.api("version"));
        until_written(&mut next, &mut server).await;
        write(&mut server, &api_reply("own")).await;
        let reply = next
            .await
            .expect("the next command gets its reply");
        assert_eq!(reply.body(), Some("own"));

        drop(server);
        let end = next_item(&mut events).await;
        assert!(end.is_none(), "reported once: {end:?}");
    }

    /// The command gives up and waits for the pending-reply lock behind the
    /// reader, which hands it the reply; it is dropped before it gets the lock.
    #[tokio::test]
    async fn a_command_dropped_while_giving_up_still_reports_its_reply() {
        static READER_QUEUED: AtomicBool = AtomicBool::new(false);

        let (mut server, client, mut events) = hand_driven_pair().await;
        let mut command = Box::pin(client.api("status"));
        until_written(&mut command, &mut server).await;
        let held = client
            .shared
            .pending_reply
            .lock()
            .await;
        *client
            .shared
            .before_reply_lock
            .lock()
            .unwrap() = Some(|| READER_QUEUED.store(true, Ordering::Relaxed));
        write(&mut server, &format!("{}{HEARTBEAT}", api_reply("handed"))).await;
        while !READER_QUEUED.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }

        // Any end of the wait goes through the same lock; this one needs no clock.
        client
            .shared
            .publish_disconnect(DisconnectReason::ClientRequested);
        let gave_up = futures_util::poll!(command.as_mut());
        assert!(gave_up.is_pending(), "{gave_up:?}");
        drop(held);
        // The event follows the reply, so the reader has handed that over.
        let event = next_item(&mut events).await;
        assert!(matches!(event, Some(Ok(_))), "{event:?}");
        drop(command);
        assert_late_reply(&mut events, 0, "handed").await;

        drop(server);
        let end = next_item(&mut events).await;
        assert!(end.is_none(), "reported once: {end:?}");
    }

    /// A reply sent once the guard has looked for one is refused, so the reader
    /// still holds it; accepted, it would go down with the receiver.
    #[tokio::test]
    async fn a_reply_sent_after_the_guard_looked_goes_back_to_the_reader() {
        static READER_END: std::sync::Mutex<Option<oneshot::Sender<EslMessage>>> =
            std::sync::Mutex::new(None);
        static REFUSED: AtomicBool = AtomicBool::new(false);

        let (_server, client, _events) = hand_driven_pair().await;
        let (tx, rx) = oneshot::channel();
        *READER_END
            .lock()
            .unwrap() = Some(tx);
        *client
            .shared
            .reply_guard_done
            .lock()
            .unwrap() = Some(|| {
            let tx = READER_END
                .lock()
                .unwrap()
                .take()
                .unwrap();
            let reply = EslMessage::new(MessageType::ApiResponse, EslHeaders::new(), None);
            REFUSED.store(
                tx.send(reply)
                    .is_err(),
                Ordering::Relaxed,
            );
        });
        drop(ReplyReceiver {
            rx,
            ticket: CommandTicket(0),
            shared: &client.shared,
        });
        assert!(REFUSED.load(Ordering::Relaxed), "the reply was lost");
    }

    /// Otherwise another command or a teardown could start before the reply
    /// of the dropped one is reported.
    #[tokio::test]
    async fn a_dropped_command_reports_its_reply_before_it_frees_the_writer() {
        static CLIENT: std::sync::Mutex<Option<EslClient>> = std::sync::Mutex::new(None);
        static HELD: AtomicBool = AtomicBool::new(false);

        let (mut server, client, _events) = hand_driven_pair().await;
        *CLIENT
            .lock()
            .unwrap() = Some(client.clone());
        let mut command = Box::pin(client.api("status"));
        until_written(&mut command, &mut server).await;
        *client
            .shared
            .reply_guard_done
            .lock()
            .unwrap() = Some(|| {
            let client = CLIENT
                .lock()
                .unwrap()
                .take()
                .unwrap();
            HELD.store(
                client
                    .writer
                    .try_lock()
                    .is_err(),
                Ordering::Relaxed,
            );
        });
        drop(command);
        assert!(HELD.load(Ordering::Relaxed), "the writer was already free");
        assert!(client
            .writer
            .try_lock()
            .is_ok());
    }

    /// The consumer can empty the queue and wait between the reader finding it
    /// full and counting the event it dropped.
    #[tokio::test]
    async fn a_drop_counted_while_recv_waits_wakes_it() {
        let (_server, client, mut events) = hand_driven_pair().await;
        // The second report follows the first with nothing queued between.
        for expected in [1, 2] {
            let mut waiting = Box::pin(events.recv());
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            for _ in 0..expected {
                client
                    .shared
                    .count_dropped_event();
            }
            let item = tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .expect("the drop wakes recv()");
            match item {
                Some(Err(EslError::QueueFull { dropped })) => assert_eq!(dropped, expected),
                other => panic!("expected QueueFull, got {other:?}"),
            }
        }
    }

    /// Has the reader say when it accepts a re-exec: [`reexec_accepted`]
    /// returns once it has.
    #[cfg(unix)]
    pub(super) fn watch_reexec(client: &EslClient) {
        *client
            .shared
            .reexec_accepted
            .lock()
            .unwrap() = Some(|| {});
    }

    #[cfg(unix)]
    pub(super) async fn reexec_accepted(client: &EslClient) {
        while client
            .shared
            .reexec_accepted
            .lock()
            .unwrap()
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    }

    /// A command that reaches the writer once teardown has made its in-flight
    /// check must not reach the wire: its reply would cross the exec with
    /// nobody to pair it with.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_racing_teardown_is_not_written() {
        use tokio::io::AsyncReadExt;

        let (mut server, client, _events) = hand_driven_pair().await;
        // Past its check and holding the writer; the reader has not run yet.
        let mut teardown = Box::pin(client.teardown_for_reexec());
        let polled = futures_util::poll!(teardown.as_mut());
        assert!(polled.is_pending(), "{polled:?}");
        let mut command = Box::pin(client.noop());
        let polled = futures_util::poll!(command.as_mut());
        assert!(polled.is_pending(), "the command did not queue: {polled:?}");

        let handoff = tokio::time::timeout(Duration::from_secs(10), teardown)
            .await
            .expect("teardown returns");
        assert!(handoff.is_ok(), "{:?}", handoff.err());
        let err = tokio::time::timeout(Duration::from_secs(5), command)
            .await
            .expect("the command returns")
            .expect_err("the connection was handed off");
        assert!(err.is_connection_error(), "{err:?}");
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_millis(300), server.read(&mut buf)).await;
        assert!(read.is_err(), "the command reached the wire: {read:?}");
    }

    /// A `disconnect()` from a clone while teardown waits for a body ends the
    /// connection it is about to hand over; the handoff must be withheld, or the
    /// fd goes out with a shutdown queued behind it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_disconnect_during_the_teardown_withholds_the_handoff() {
        use tokio::io::AsyncWriteExt;

        let (mut server, client, mut events) = hand_driven_pair().await;
        server
            .write_all(
                concat!(
                    "Content-Type: text/event-plain\nContent-Length: 22\n\nEvent-Name: HEARTBEAT\n",
                    "Content-Type: text/event-plain\nContent-Length: 4\n\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the heartbeat arrives");
        assert!(matches!(first, Some(Ok(_))), "{first:?}");

        let teardown = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .teardown_for_reexec()
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while client
                .writer
                .try_lock()
                .is_ok()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("teardown takes the writer");
        let disconnect = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .disconnect()
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.is_connected() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disconnect publishes its status");
        server
            .write_all(b"abcd")
            .await
            .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(10), teardown)
            .await
            .expect("teardown returns")
            .unwrap();
        assert!(
            matches!(result, Err(EslError::ReexecReaderLost { .. })),
            "{result:?}"
        );
        assert_eq!(
            client.status(),
            ConnectionStatus::Disconnected(DisconnectReason::ClientRequested)
        );
        tokio::time::timeout(Duration::from_secs(5), disconnect)
            .await
            .expect("disconnect returns once teardown lets go")
            .unwrap()
            .expect("the shutdown succeeds");
    }

    /// Starts a teardown with the body of `in_progress` still to come, has the
    /// server send `ending` (closing the socket after it when `close`), and
    /// returns the error with the status read the moment teardown returned. The
    /// reader stalls once it has reported, so a status it publishes later is not
    /// there yet.
    #[cfg(unix)]
    async fn status_when_teardown_fails(
        in_progress: &str,
        ending: &'static [u8],
        close: bool,
    ) -> (EslError, ConnectionStatus) {
        use tokio::io::AsyncWriteExt;

        let (mut server, client, mut events) = hand_driven_pair().await;
        *client
            .shared
            .after_reexec_report
            .lock()
            .unwrap() = Some(|| {
            // Hands the worker over first, so the woken teardown runs meanwhile.
            tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(500)))
        });
        // One write: the reader takes the partial message with the heartbeat.
        write(&mut server, &format!("{HEARTBEAT}{in_progress}")).await;
        let first = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the heartbeat arrives");
        assert!(matches!(first, Some(Ok(_))), "{first:?}");

        watch_reexec(&client);
        let teardown = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .teardown_for_reexec()
                    .await
            }
        });
        reexec_accepted(&client).await;
        server
            .write_all(ending)
            .await
            .unwrap();
        if close {
            drop(server);
        }
        let err = tokio::time::timeout(Duration::from_secs(10), teardown)
            .await
            .expect("teardown returns")
            .unwrap()
            .expect_err("the connection ends first");
        (err, client.status())
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_cut_by_eof_is_published_before_teardown_returns() {
        let (err, status) = status_when_teardown_fails(
            "Content-Type: text/event-plain\nContent-Length: 4\n\n",
            b"ab",
            true,
        )
        .await;
        assert!(matches!(err, EslError::ReexecReaderLost { .. }), "{err:?}");
        assert_eq!(
            status,
            ConnectionStatus::Disconnected(DisconnectReason::ConnectionClosed)
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_disconnect_notice_in_progress_is_published_before_teardown_returns() {
        let (err, status) = status_when_teardown_fails(
            "Content-Type: text/disconnect-notice\nContent-Length: 4\n\n",
            b"bye\n",
            false,
        )
        .await;
        assert!(matches!(err, EslError::ReexecReaderLost { .. }), "{err:?}");
        assert!(
            matches!(
                status,
                ConnectionStatus::Disconnected(DisconnectReason::ServerNotice { .. })
            ),
            "{status:?}"
        );
    }
}
