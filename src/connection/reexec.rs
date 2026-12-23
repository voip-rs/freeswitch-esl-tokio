//! The hand-over of a live connection to the next process image.
//!
//! Re-exec keeps the authenticated, subscribed socket across an upgrade, because
//! a reconnect loses the events fired meanwhile.
//!
//! 1. The reader stops exactly at a message boundary. It finishes the message in
//!    progress and takes nothing further off the socket.
//! 2. A full event queue refuses the re-exec. The connection is untouched; read
//!    the queue and try again.
//! 3. The application processes every event in its `EslEventStream`, up to
//!    `None`, before it calls `exec()`. That is its job, not the library's.
//! 4. Everything the switch sends after the boundary waits in the socket, which
//!    the next process inherits.
//!
//! No byte is lost under these four rules, so nothing here compensates for one.
//! Do not add a second buffer, a list of events to carry over, a replay, a new
//! descriptor or a wait for queue space: each breaks a rule above to solve a
//! problem the rules do not have. A teardown that cannot keep them is refused.

#[cfg(unix)]
use std::sync::atomic::Ordering;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(unix)]
use tokio::sync::{oneshot, Notify};
#[cfg(unix)]
use tracing::{debug, info};

#[cfg(unix)]
use crate::error::{EslError, EslResult, ReexecRefusal};

#[cfg(unix)]
use super::client::ABANDONED_MID_WRITE;
use super::SharedState;
#[cfg(unix)]
use super::{ConnectionStatus, DisconnectReason, EslClient};

/// What the reader answers a teardown with.
#[cfg(unix)]
pub(super) enum ReexecOutcome {
    /// It stopped at a message boundary and reads no more.
    Stopped(Stopped),
    /// It goes on reading.
    Refused(ReexecRefusal),
    /// The connection ended first.
    Lost(EslError),
}

/// What the reader leaves once it stops at a message boundary.
#[cfg(unix)]
pub(super) struct Stopped {
    pub(super) residual: Vec<u8>,
    /// Replies still owed when the reader stopped; the writer is held by
    /// teardown, so no command can add to them.
    pub(super) owed_replies: usize,
}

/// What [`EslClient::teardown_for_reexec`] hands over for the next process image.
///
/// The fd stays open only while the old [`EslClient`] is alive, and its
/// `CLOEXEC` flag is still set: the caller clears it before `exec()`.
#[cfg(unix)]
#[must_use = "the fd, residual bytes and owed replies are what the next process adopts"]
#[derive(Debug)]
pub struct ReexecHandoff {
    fd: std::os::unix::io::RawFd,
    residual: Vec<u8>,
    owed_replies: usize,
}

#[cfg(unix)]
impl ReexecHandoff {
    /// The connected, authenticated socket.
    pub fn fd(&self) -> std::os::unix::io::RawFd {
        self.fd
    }

    /// The start of a message whose headers had not all arrived, usually
    /// empty, for [`EslClient::adopt_stream_with_options`] to seed its parser
    /// with.
    pub fn residual(&self) -> &[u8] {
        &self.residual
    }

    /// Replies the switch still owes for commands that timed out or were
    /// dropped, counted when the reader stopped.
    ///
    /// Carry it across `exec()` with the fd and pass it to
    /// [`EslConnectOptions::with_owed_replies`](super::EslConnectOptions::with_owed_replies):
    /// without it, an owed reply arriving after the new process's first
    /// command is taken as that command's, and every later reply shifts.
    pub fn owed_replies(&self) -> usize {
        self.owed_replies
    }
}

/// Where a teardown leaves its request for the reader. It holds one: teardown
/// holds the writer, so a request the next one replaces has no caller left.
#[cfg(unix)]
#[derive(Default)]
pub(super) struct ReexecSlot {
    state: Mutex<SlotState>,
    /// `notify_one` only: its stored permit covers a request posted between the
    /// reader's look at the slot and its wait.
    posted: Notify,
}

#[cfg(unix)]
#[derive(Default)]
enum SlotState {
    #[default]
    Empty,
    Posted(oneshot::Sender<ReexecOutcome>),
    ReaderGone,
}

#[cfg(unix)]
impl ReexecSlot {
    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `false` once the reader is gone.
    #[must_use]
    fn post(&self, reply_to: oneshot::Sender<ReexecOutcome>) -> bool {
        {
            let mut state = self.state();
            if matches!(*state, SlotState::ReaderGone) {
                return false;
            }
            *state = SlotState::Posted(reply_to);
        }
        self.posted
            .notify_one();
        true
    }

    fn take(&self) -> Option<oneshot::Sender<ReexecOutcome>> {
        let mut state = self.state();
        if !matches!(*state, SlotState::Posted(_)) {
            return None;
        }
        match std::mem::take(&mut *state) {
            SlotState::Posted(reply_to) => Some(reply_to),
            SlotState::Empty | SlotState::ReaderGone => None,
        }
    }

    /// Drops a request nobody will answer, and refuses the next.
    pub(super) fn close(&self) {
        *self.state() = SlotState::ReaderGone;
    }
}

/// The teardown the reader is answering. Dropped only after the disconnect
/// status is published: a teardown reads the drop as the reader gone.
#[derive(Default)]
pub(super) struct ReexecReader {
    #[cfg(unix)]
    reply_to: Option<oneshot::Sender<ReexecOutcome>>,
}

#[cfg(unix)]
impl ReexecReader {
    /// Resolves once a teardown is waiting for an answer. Cancel safe: until
    /// then its request stays in the slot.
    pub(super) async fn requested(&mut self, shared: &SharedState) {
        loop {
            match shared
                .reexec
                .take()
            {
                Some(reply_to) if reply_to.is_closed() => {
                    debug!("Re-exec teardown dropped before the reader took it");
                }
                Some(reply_to) => {
                    self.reply_to = Some(reply_to);
                    return;
                }
                None => {
                    shared
                        .reexec
                        .posted
                        .notified()
                        .await
                }
            }
        }
    }

    /// Answers the teardown, `false` when its caller is gone.
    pub(super) fn answer(&mut self, outcome: ReexecOutcome) -> bool {
        self.reply_to
            .take()
            .is_some_and(|reply_to| {
                reply_to
                    .send(outcome)
                    .is_ok()
            })
    }

    pub(super) fn refuse(&mut self, cause: ReexecRefusal) {
        debug!("Re-exec refused: {cause}");
        if !self.answer(ReexecOutcome::Refused(cause)) {
            debug!("Re-exec caller gone before the refusal was delivered");
        }
    }

    pub(super) fn refuse_full_queue(&mut self) {
        self.refuse(ReexecRefusal::EventQueueFull);
    }

    /// Resolves once the teardown caller has stopped waiting for an answer.
    pub(super) async fn caller_gone(&mut self) {
        match self
            .reply_to
            .as_mut()
        {
            Some(reply_to) => {
                reply_to
                    .closed()
                    .await
            }
            None => std::future::pending().await,
        }
    }
}

#[cfg(not(unix))]
impl ReexecReader {
    pub(super) async fn requested(&mut self, _shared: &SharedState) {
        std::future::pending().await
    }

    pub(super) fn refuse_full_queue(&mut self) {}
}

/// Keeps liveness from ending a connection being handed over; dropping it puts
/// the check back.
#[cfg(unix)]
struct LivenessPause<'a>(&'a SharedState);

#[cfg(unix)]
impl<'a> LivenessPause<'a> {
    fn start(shared: &'a SharedState) -> Self {
        shared
            .liveness_paused
            .store(true, Ordering::Relaxed);
        Self(shared)
    }
}

#[cfg(unix)]
impl Drop for LivenessPause<'_> {
    fn drop(&mut self) {
        self.0
            .liveness_paused
            .store(false, Ordering::Relaxed);
    }
}

#[cfg(unix)]
fn lost(reason: &str) -> EslError {
    EslError::ReexecReaderLost {
        reason: reason.into(),
        source: None,
    }
}

#[cfg(unix)]
impl EslClient {
    /// Stop the reader at a message boundary and hand over the socket for the
    /// next process image, for a binary upgrade through `exec()`.
    ///
    /// The contract:
    ///
    /// 1. The reader finishes the message in progress and takes nothing further
    ///    off the socket.
    /// 2. A full event queue refuses the teardown: read the queue, try again.
    /// 3. Read the [`EslEventStream`](super::EslEventStream) up to `None` and
    ///    process every event before calling `exec()`: they die with this
    ///    process. Keep the stream through teardown; without it teardown fails.
    /// 4. What the switch sends afterwards waits in the socket for the next
    ///    process.
    ///
    /// The caller then clears `CLOEXEC` on the fd and calls `exec()` without
    /// dropping the last `EslClient` (or after [`std::mem::forget`] on it),
    /// which would close the socket. The next process adopts it with
    /// [`adopt_stream_with_options()`](Self::adopt_stream_with_options).
    ///
    /// # Errors
    ///
    /// - [`EslError::ReexecRefused`]: the connection is untouched and teardown
    ///   can be called again. [`ReexecRefusal`] names the cause: a command in
    ///   flight, a full event queue, or a message in progress whose rest did
    ///   not arrive within 5 seconds.
    /// - [`EslError::ReexecReaderLost`]: the connection is over, and the status
    ///   already names why. That covers a connection that ended before or during
    ///   the call, a second call after a successful one, a dropped event
    ///   stream, a `disconnect()` on a clone meanwhile, and an earlier command
    ///   dropped before it was fully written, which leaves the stream
    ///   unframeable.
    ///
    /// A command sent while teardown runs waits for it. After a refusal it is
    /// sent; after a teardown it fails with a connection error and never
    /// reaches the wire. A reply still owed to a command that timed out does
    /// not refuse teardown; [`ReexecHandoff::owed_replies`] counts it.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future before the reader has stopped leaves the connection
    /// running with nothing lost. Dropping it after, before it returned, ends
    /// the connection: the status reads [`DisconnectReason::ReexecTeardown`] and
    /// the socket closes with the last `EslClient`.
    pub async fn teardown_for_reexec(&self) -> EslResult<ReexecHandoff> {
        use std::os::unix::io::AsRawFd;

        const ENDED: &str = "the connection already ended";

        // Held to the end: a command written after the in-flight check would
        // leave its reply to the next process image.
        let mut writer = self
            .writer
            .try_lock()
            .map_err(|_| self.refused(ReexecRefusal::CommandInFlight))?;
        if !self.is_connected() {
            return Err(lost(ENDED));
        }
        let unwritten = match &self
            .shared
            .pending_reply
            .lock()
            .await
            .waiting
        {
            None => false,
            Some(waiter)
                if waiter
                    .written
                    .load(Ordering::Acquire) =>
            {
                return Err(self.refused(ReexecRefusal::CommandInFlight))
            }
            Some(_) => true,
        };
        if unwritten {
            self.close_after_partial_write(
                &mut writer,
                DisconnectReason::ProtocolError(ABANDONED_MID_WRITE.into()),
            )
            .await;
            return Err(lost(ABANDONED_MID_WRITE));
        }

        let _liveness = LivenessPause::start(&self.shared);
        let (reply_to, outcome) = oneshot::channel();
        if !self
            .shared
            .reexec
            .post(reply_to)
        {
            return Err(lost(ENDED));
        }
        let stopped = match outcome.await {
            Ok(ReexecOutcome::Stopped(stopped)) => stopped,
            Ok(ReexecOutcome::Refused(cause)) => return Err(self.refused(cause)),
            Ok(ReexecOutcome::Lost(error)) => return Err(error),
            Err(e) => {
                return Err(EslError::ReexecReaderLost {
                    reason: "the reader ended before it could answer".into(),
                    source: Some(Box::new(e)),
                })
            }
        };

        // The reader may have published ReexecTeardown first; any other reason
        // means a clone ended the connection, and may yet shut the fd down.
        self.shared
            .publish_disconnect(DisconnectReason::ReexecTeardown);
        if self.status() != ConnectionStatus::Disconnected(DisconnectReason::ReexecTeardown) {
            return Err(lost("the connection ended during the teardown"));
        }

        let fd = writer
            .as_ref()
            .as_raw_fd();
        info!(
            "Re-exec teardown complete, fd={}, {} residual bytes",
            fd,
            stopped
                .residual
                .len()
        );
        Ok(ReexecHandoff {
            fd,
            residual: stopped.residual,
            owed_replies: stopped.owed_replies,
        })
    }

    /// The refusal `cause` names, unless the connection has ended meanwhile: a
    /// refusal tells the caller it can go on using it.
    fn refused(&self, cause: ReexecRefusal) -> EslError {
        if self.is_connected() {
            EslError::ReexecRefused { cause }
        } else {
            lost("the connection ended during the teardown")
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{
        api_reply, assert_late_reply, hand_driven_pair, hand_driven_pair_with, next_item,
        read_command, reexec_accepted, watch_reexec, write, HEARTBEAT,
    };
    use super::super::{EslConnectOptions, EslEventStream, EventOverflow};
    use super::*;
    use crate::{EslEvent, HeaderLookup};
    use futures_util::poll;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    fn event(name: &str) -> String {
        let body = format!("Event-Name: CHANNEL_CREATE\nUnique-ID: {name}\n");
        format!(
            "Content-Type: text/event-plain\nContent-Length: {}\n\n{body}",
            body.len()
        )
    }

    fn unique_id(item: Option<Result<EslEvent, EslError>>) -> String {
        item.expect("the stream stays open")
            .expect("an event")
            .unique_id()
            .expect("the event is named")
            .to_string()
    }

    /// Writes `partial` behind a heartbeat and receives that: one write, so the
    /// reader has taken both and waits for the rest of `partial`.
    async fn leave_in_progress(server: &mut TcpStream, events: &mut EslEventStream, partial: &str) {
        write(server, &format!("{HEARTBEAT}{partial}")).await;
        let heartbeat = next_item(events).await;
        assert!(matches!(heartbeat, Some(Ok(_))), "{heartbeat:?}");
    }

    fn assert_refusal<T: std::fmt::Debug>(result: Result<T, EslError>, expected: ReexecRefusal) {
        match result {
            Err(EslError::ReexecRefused { cause }) => assert_eq!(cause, expected),
            other => panic!("expected {expected:?}, got {other:?}"),
        }
    }

    // qual:allow(unsafe) reason: "the fd handed over is raw, as exec() leaves it"
    fn adopt(client: EslClient, handoff: &ReexecHandoff) -> (EslClient, EslEventStream) {
        // The original is still registered with this process's reactor.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(handoff.fd()) }
            .try_clone_to_owned()
            .expect("dup the socket");
        std::mem::forget(client);
        let stream = std::net::TcpStream::from(fd);
        stream
            .set_nonblocking(true)
            .unwrap();
        let options = EslConnectOptions::new().with_owed_replies(handoff.owed_replies());
        EslClient::adopt_stream_with_options(
            TcpStream::from_std(stream).unwrap(),
            handoff.residual(),
            options,
        )
        .unwrap()
    }

    /// The rest of the body and the messages behind it arrive together: the
    /// reader takes the body alone, and the next process reads the others.
    #[tokio::test]
    async fn a_body_in_progress_is_finished_and_nothing_past_it_is_read() {
        // The second body takes several reads of the socket buffer.
        for padding in [0, 150_000] {
            let (mut server, client, mut events) = hand_driven_pair().await;
            let finished = event(&format!("{}finished", "x".repeat(padding)));
            let (start, rest) = finished.split_at(finished.len() - padding - 12);
            leave_in_progress(&mut server, &mut events, start).await;

            watch_reexec(&client);
            let behind = format!("{rest}{}{}", event("behind-1"), event("behind-2"));
            let (handoff, ()) = tokio::join!(client.teardown_for_reexec(), async {
                reexec_accepted(&client).await;
                write(&mut server, &behind).await;
            });
            let handoff = handoff.expect("the body arrived");
            assert_eq!(handoff.residual(), b"");
            assert!(unique_id(next_item(&mut events).await).ends_with("finished"));
            let end = next_item(&mut events).await;
            assert!(end.is_none(), "{end:?}");

            let (_client, mut events) = adopt(client, &handoff);
            assert_eq!(unique_id(next_item(&mut events).await), "behind-1");
            assert_eq!(unique_id(next_item(&mut events).await), "behind-2");
        }
    }

    /// What is wrong past the boundary is the next process's to find: it was
    /// never read here.
    #[tokio::test]
    async fn a_framing_fault_past_the_boundary_is_left_in_the_socket() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        let split = event("split");
        let (start, rest) = split.split_at(split.len() - 5);
        leave_in_progress(&mut server, &mut events, start).await;
        watch_reexec(&client);
        let behind = format!("{rest}Content-Type: text/garbage\n\n");
        let (handoff, ()) = tokio::join!(client.teardown_for_reexec(), async {
            reexec_accepted(&client).await;
            write(&mut server, &behind).await;
        });
        let handoff = handoff.expect("the body arrived");
        assert_eq!(unique_id(next_item(&mut events).await), "split");

        let (client, mut events) = adopt(client, &handoff);
        let end = next_item(&mut events).await;
        assert!(end.is_none(), "{end:?}");
        assert!(
            matches!(
                client.status(),
                ConnectionStatus::Disconnected(DisconnectReason::ProtocolError(_))
            ),
            "{:?}",
            client.status()
        );
    }

    /// A body the parser refuses ends the connection, and teardown says what it
    /// found.
    #[tokio::test]
    async fn a_body_the_parser_refuses_is_the_source_of_the_lost_reader() {
        use tokio::io::AsyncWriteExt;

        let options = EslConnectOptions::new().with_strict_header_utf8(true);
        let (mut server, client, mut events) = hand_driven_pair_with(options).await;
        let start = "Content-Type: text/event-plain\nContent-Length: 2\n\n";
        leave_in_progress(&mut server, &mut events, start).await;
        watch_reexec(&client);
        let (result, ()) = tokio::join!(client.teardown_for_reexec(), async {
            reexec_accepted(&client).await;
            server
                .write_all(b"\xff\xff")
                .await
                .unwrap();
        });
        let error = result.expect_err("the body is not UTF-8");
        assert!(
            matches!(
                error,
                EslError::ReexecReaderLost {
                    source: Some(_),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(
            matches!(
                client.status(),
                ConnectionStatus::Disconnected(DisconnectReason::ProtocolError(_))
            ),
            "{:?}",
            client.status()
        );
    }

    /// Headers that had not all arrived are the residual, completed there.
    #[tokio::test]
    async fn headers_in_progress_cross_as_the_residual() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        let split = event("split");
        let (start, rest) = split.split_at(20);
        leave_in_progress(&mut server, &mut events, start).await;

        let handoff = client
            .teardown_for_reexec()
            .await
            .expect("no body is in progress");
        assert_eq!(handoff.residual(), start.as_bytes());
        write(&mut server, rest).await;
        let end = next_item(&mut events).await;
        assert!(end.is_none(), "{end:?}");

        let (_client, mut events) = adopt(client, &handoff);
        assert_eq!(unique_id(next_item(&mut events).await), "split");
    }

    /// Of two replies owed, one is in progress: it comes out late here, and
    /// only the other is counted for the next process.
    #[tokio::test]
    async fn an_owed_reply_in_progress_is_not_counted_as_still_owed() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        for command in ["first", "second"] {
            let (timed_out, ()) = tokio::join!(
                client.api_with_timeout(command, Duration::from_millis(50)),
                read_command(&mut server)
            );
            assert!(
                matches!(timed_out, Err(EslError::CommandTimeout { .. })),
                "{timed_out:?}"
            );
        }
        let first = api_reply("first-reply");
        let (start, rest) = first.split_at(first.len() - 5);
        leave_in_progress(&mut server, &mut events, start).await;

        watch_reexec(&client);
        let behind = format!("{rest}{}", api_reply("second-reply"));
        let (handoff, ()) = tokio::join!(client.teardown_for_reexec(), async {
            reexec_accepted(&client).await;
            write(&mut server, &behind).await;
        });
        let handoff = handoff.expect("the reply arrived");
        assert_eq!(handoff.owed_replies(), 1);
        assert_late_reply(&mut events, 0, "first-reply").await;

        let (client, mut events) = adopt(client, &handoff);
        let (own, ()) = tokio::join!(client.api("own"), async {
            read_command(&mut server).await;
            write(&mut server, &api_reply("own-reply")).await;
        });
        assert_eq!(
            own.expect("the command is answered")
                .body(),
            Some("own-reply")
        );
        assert_late_reply(&mut events, 0, "second-reply").await;
    }

    /// The caller drops an accepted teardown while a body is in progress: the
    /// reader goes on, and another teardown can follow.
    #[tokio::test]
    async fn a_teardown_dropped_while_the_reader_waits_for_a_body_changes_nothing() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        let split = event("split");
        let (start, rest) = split.split_at(split.len() - 5);
        leave_in_progress(&mut server, &mut events, start).await;

        watch_reexec(&client);
        tokio::select! {
            biased;
            early = client.teardown_for_reexec() => panic!("the body is not complete: {early:?}"),
            () = reexec_accepted(&client) => {}
        }
        write(&mut server, &format!("{rest}{}", event("behind"))).await;
        assert_eq!(unique_id(next_item(&mut events).await), "split");
        assert_eq!(unique_id(next_item(&mut events).await), "behind");
        assert_eq!(client.status(), ConnectionStatus::Connected);
        let _handoff = client
            .teardown_for_reexec()
            .await
            .expect("another teardown can follow");
    }

    /// The caller is gone by the time the reader has its answer ready.
    #[tokio::test]
    async fn a_teardown_dropped_before_its_answer_changes_nothing() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        watch_reexec(&client);
        let mut teardown = Box::pin(client.teardown_for_reexec());
        assert!(poll!(teardown.as_mut()).is_pending());
        // The reader needs this lock to count the replies owed.
        let held = client
            .shared
            .pending_reply
            .lock()
            .await;
        reexec_accepted(&client).await;
        drop(teardown);
        drop(held);

        write(&mut server, &event("later")).await;
        assert_eq!(unique_id(next_item(&mut events).await), "later");
        assert_eq!(client.status(), ConnectionStatus::Connected);
        let _handoff = client
            .teardown_for_reexec()
            .await
            .expect("another teardown can follow");
    }

    /// Dropped once the reader has stopped, a teardown leaves a connection that
    /// is over and says so; its socket closes with the last client.
    #[tokio::test]
    async fn a_teardown_dropped_after_the_reader_stopped_ends_the_connection() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        let mut teardown = Box::pin(client.teardown_for_reexec());
        assert!(poll!(teardown.as_mut()).is_pending());
        let end = next_item(&mut events).await;
        assert!(end.is_none(), "{end:?}");
        drop(teardown);

        assert_eq!(
            client.status(),
            ConnectionStatus::Disconnected(DisconnectReason::ReexecTeardown)
        );
        let again = client
            .teardown_for_reexec()
            .await;
        assert!(
            matches!(again, Err(EslError::ReexecReaderLost { .. })),
            "{again:?}"
        );
        drop(client);
        let read = tokio::time::timeout(Duration::from_secs(5), server.read(&mut [0u8; 8]))
            .await
            .expect("the switch sees the socket close");
        assert_eq!(read.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_second_teardown_is_refused_while_the_first_runs() {
        let (_server, client, _events) = hand_driven_pair().await;
        let mut first = Box::pin(client.teardown_for_reexec());
        assert!(poll!(first.as_mut()).is_pending());
        assert_refusal(
            client
                .teardown_for_reexec()
                .await,
            ReexecRefusal::CommandInFlight,
        );
        let _handoff = first
            .await
            .expect("the first is not disturbed");
    }

    /// Without its stream the application cannot process what is queued:
    /// teardown ends the connection, as the next event would.
    #[tokio::test]
    async fn a_dropped_event_stream_fails_the_teardown() {
        // Dropped before the teardown, then while it waits for a body.
        for in_progress in [false, true] {
            let (mut server, client, mut events) = hand_driven_pair().await;
            let split = event("split");
            let (start, rest) = split.split_at(split.len() - 5);
            let result = if in_progress {
                leave_in_progress(&mut server, &mut events, start).await;
                watch_reexec(&client);
                let (result, ()) = tokio::join!(client.teardown_for_reexec(), async {
                    reexec_accepted(&client).await;
                    drop(events);
                    write(&mut server, rest).await;
                });
                result
            } else {
                drop(events);
                client
                    .teardown_for_reexec()
                    .await
            };
            assert!(
                matches!(result, Err(EslError::ReexecReaderLost { .. })),
                "{in_progress}: {result:?}"
            );
            assert_eq!(
                client.status(),
                ConnectionStatus::Disconnected(DisconnectReason::EventStreamDropped)
            );
        }
    }

    /// A clone disconnects while the reader waits for a body that never comes:
    /// the timeout must not be reported as a refusal, which reads as usable.
    #[tokio::test]
    async fn a_refusal_on_a_connection_that_ended_is_a_lost_reader() {
        let (mut server, client, mut events) = hand_driven_pair().await;
        leave_in_progress(
            &mut server,
            &mut events,
            "Content-Type: text/event-plain\nContent-Length: 4\n\n",
        )
        .await;
        watch_reexec(&client);
        tokio::time::pause();
        let (result, disconnected) = tokio::join!(client.teardown_for_reexec(), async {
            reexec_accepted(&client).await;
            client
                .disconnect()
                .await
        });
        tokio::time::resume();
        disconnected.expect("the shutdown succeeds");
        assert!(
            matches!(result, Err(EslError::ReexecReaderLost { .. })),
            "{result:?}"
        );
        assert_eq!(
            client.status(),
            ConnectionStatus::Disconnected(DisconnectReason::ClientRequested)
        );
    }

    /// The reader has not yet put the event it holds in the queue just read when
    /// the teardown comes: that is no longer a full queue.
    #[tokio::test]
    async fn a_teardown_right_after_the_queue_was_read_is_not_refused() {
        let options = EslConnectOptions::new()
            .with_event_queue_size(2)
            .with_event_overflow(EventOverflow::BlockFor(Duration::from_secs(30)));
        let (mut server, client, mut events) = hand_driven_pair_with(options).await;
        write(
            &mut server,
            &format!("{}{}{}", event("first"), event("second"), event("held")),
        )
        .await;
        while client.event_stall_count() == 0 {
            tokio::task::yield_now().await;
        }
        for expected in ["first", "second"] {
            // Ready at once, so the reader does not run in between.
            let item = futures_util::FutureExt::now_or_never(events.recv());
            assert_eq!(unique_id(item.expect("it is queued")), expected);
        }
        let _handoff = client
            .teardown_for_reexec()
            .await
            .expect("the queue has room");
        assert_eq!(unique_id(next_item(&mut events).await), "held");
    }

    /// A clone disconnects while teardown looks for a command in flight, and
    /// there is one.
    #[tokio::test]
    async fn a_command_in_flight_on_a_connection_that_ended_is_a_lost_reader() {
        let (mut server, client, _events) = hand_driven_pair().await;
        tokio::select! {
            biased;
            early = client.api("status") => panic!("no reply was sent: {early:?}"),
            () = read_command(&mut server) => {}
        }
        let held = client
            .shared
            .pending_reply
            .lock()
            .await;
        let mut teardown = Box::pin(client.teardown_for_reexec());
        assert!(poll!(teardown.as_mut()).is_pending());
        client
            .shared
            .publish_disconnect(DisconnectReason::ClientRequested);
        drop(held);
        let result = teardown.await;
        assert!(
            matches!(result, Err(EslError::ReexecReaderLost { .. })),
            "{result:?}"
        );

        // As a disconnect() closing the socket holds it.
        let _held = client
            .writer
            .lock()
            .await;
        let result = client
            .teardown_for_reexec()
            .await;
        assert!(
            matches!(result, Err(EslError::ReexecReaderLost { .. })),
            "{result:?}"
        );
    }

    /// A refused teardown takes nothing off the budget of the stall it came
    /// into, and starts no new one.
    #[tokio::test]
    async fn a_refusal_leaves_a_stall_the_budget_it_had_left() {
        let options = EslConnectOptions::new()
            .with_event_queue_size(1)
            .with_event_overflow(EventOverflow::BlockFor(Duration::from_secs(3)));
        let (mut server, client, _events) = hand_driven_pair_with(options).await;
        tokio::time::pause();
        write(
            &mut server,
            &format!("{}{}", event("queued"), event("held")),
        )
        .await;
        while client.event_stall_count() == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        for _ in 0..3 {
            assert_refusal(
                client
                    .teardown_for_reexec()
                    .await,
                ReexecRefusal::EventQueueFull,
            );
        }
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(client.dropped_event_count(), 0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(client.dropped_event_count(), 1);
        assert_eq!(client.event_stall_count(), 1);
    }

    /// Liveness does not end the connection while a teardown runs, and does
    /// again once that was refused.
    #[tokio::test]
    async fn liveness_is_checked_again_after_a_refusal() {
        let options = EslConnectOptions::new().with_event_queue_size(1);
        let (mut server, client, events) = hand_driven_pair_with(options).await;
        write(&mut server, HEARTBEAT).await;
        while events
            .rx
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
        tokio::time::pause();
        client.set_liveness_timeout(Duration::from_secs(3));
        let pause = LivenessPause::start(&client.shared);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(client.status(), ConnectionStatus::Connected);

        write(&mut server, &format!("{HEARTBEAT}{HEARTBEAT}")).await;
        while client.dropped_event_count() < 2 {
            tokio::task::yield_now().await;
        }
        drop(pause);
        assert_refusal(
            client
                .teardown_for_reexec()
                .await,
            ReexecRefusal::EventQueueFull,
        );
        assert_eq!(client.status(), ConnectionStatus::Connected);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(
            client.status(),
            ConnectionStatus::Disconnected(DisconnectReason::HeartbeatExpired)
        );
    }

    /// The switch closes after teardown has looked at the status and before it
    /// has asked the reader: nobody is left to answer, and it must not wait.
    #[tokio::test]
    async fn a_reader_that_ends_before_it_is_asked_is_a_lost_reader() {
        let (server, client, _events) = hand_driven_pair().await;
        let held = client
            .shared
            .pending_reply
            .lock()
            .await;
        let mut teardown = Box::pin(client.teardown_for_reexec());
        assert!(poll!(teardown.as_mut()).is_pending());
        drop(server);
        while client.is_connected() {
            tokio::task::yield_now().await;
        }
        drop(held);
        let result = tokio::time::timeout(Duration::from_secs(5), teardown)
            .await
            .expect("teardown returns");
        assert!(
            matches!(result, Err(EslError::ReexecReaderLost { .. })),
            "{result:?}"
        );
    }

    /// A request the reader never took is dropped with it, so the teardown
    /// waiting on it returns.
    #[tokio::test]
    async fn a_reader_that_ends_drops_the_request_left_for_it() {
        let slot = ReexecSlot::default();
        let (reply_to, outcome) = oneshot::channel();
        assert!(slot.post(reply_to));
        slot.close();
        assert!(outcome
            .await
            .is_err());
        let (reply_to, _outcome) = oneshot::channel();
        assert!(!slot.post(reply_to));
        assert!(slot
            .take()
            .is_none());
    }
}
