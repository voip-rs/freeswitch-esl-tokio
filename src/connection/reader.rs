//! The task that reads the socket, and where each message goes.
//!
//! The event queue holds events only. A dropped-event report and a reply nobody
//! waited for travel beside it, so neither takes the slot of an event nor is
//! lost when the queue is full. The report therefore says how many events are
//! missing, not where.
//!
//! A full queue drops the arriving event and counts it. A caller may have the
//! reader wait instead, for a budget that covers one stall: once it runs out,
//! events are dropped without waiting until one fits again. An unbounded wait is
//! refused, because the switch gives up on a blocked write and truncates the
//! event on the wire. Waiting is sound only on a connection that sends no
//! commands, since the same loop delivers their replies.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::tcp::OwnedReadHalf;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::{
    command::EslResponse,
    constants::{CONTENT_TYPE_LOG_DATA, HEADER_CONTENT_TYPE, READER_TICK_MS, SOCKET_BUF_SIZE},
    error::EslError,
    event::{EslEvent, EventFormat},
    protocol::{EslMessage, EslParser, MessageType},
    HeaderLookup,
};

#[cfg(unix)]
use crate::error::ReexecRefusal;

use super::reexec::ReexecReader;
#[cfg(unix)]
use super::reexec::{ReexecOutcome, Stopped};
use super::{late_reply, read_into_parser, DisconnectReason, EventOverflow, ReadStep, SharedState};

type QueueItem = Result<EslEvent, EslError>;

/// The event queue as the reader fills it: the overflow policy, where the
/// current overflow stands, and the teardown a full queue refuses.
struct EventSink<'a> {
    tx: &'a mpsc::Sender<QueueItem>,
    overflow: EventOverflow,
    /// The current overflow is in the log already.
    overflow_warned: bool,
    /// A wait ran out its budget and no item has fitted since.
    gave_up: bool,
    /// Time spent waiting for capacity, not yet taken off the idle time.
    stalled: Duration,
    /// The slot of the message a teardown is waiting for.
    reserved: Option<mpsc::Permit<'a, QueueItem>>,
    reexec: &'a mut ReexecReader,
}

impl EventSink<'_> {
    /// Queues `item`, or says why it did not go in.
    fn try_send(&mut self, item: QueueItem) -> Option<TrySendError<QueueItem>> {
        self.note_queue_level();
        let refused = match self
            .reserved
            .take()
        {
            // A permit would drop the item without a word.
            Some(_)
                if self
                    .tx
                    .is_closed() =>
            {
                Some(TrySendError::Closed(item))
            }
            Some(permit) => {
                permit.send(item);
                None
            }
            None => self
                .tx
                .try_send(item)
                .err(),
        };
        if refused.is_none() {
            self.gave_up = false;
        }
        refused
    }

    /// A queue drained to half its size, or a queue of one drained empty, ends
    /// the overflow before it. Read ahead of every send and reservation, the
    /// two things that fill the queue again.
    fn note_queue_level(&mut self) {
        let size = self
            .tx
            .max_capacity();
        let free = self
            .tx
            .capacity();
        if size - free <= size / 2 {
            self.overflow_warned = false;
        }
    }

    /// Counts one item the full queue had no room for.
    fn count_drop(&mut self, shared: &SharedState) {
        shared.count_dropped_event();
        if !std::mem::replace(&mut self.overflow_warned, true) {
            warn!("Event queue full, dropping events until the consumer catches up; dropped_event_count() keeps the total");
        }
    }
}

/// Hands one event (or error) to the application, returning `false` once the
/// receiver is gone.
///
/// Under [`EventOverflow::BlockFor`] a full channel parks here until capacity
/// or the end of the stall's budget; every other outcome drops the item and
/// counts it.
#[must_use]
async fn dispatch_event(sink: &mut EventSink<'_>, shared: &SharedState, item: QueueItem) -> bool {
    let item = match sink.try_send(item) {
        None => return true,
        Some(TrySendError::Closed(_)) => return false,
        Some(TrySendError::Full(item)) => item,
    };

    let budget = match sink.overflow {
        EventOverflow::BlockFor(budget) if !sink.gave_up => budget,
        _ => {
            sink.count_drop(shared);
            return true;
        }
    };

    // Counted before the wait, so a consumer can see it is stalled right now
    // rather than only once the reader is moving again.
    shared
        .event_stall_count
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let started = Instant::now();
    let waited = wait_for_capacity(sink, shared, budget, item).await;
    let elapsed = started.elapsed();
    sink.stalled += elapsed;
    record_stall(shared, elapsed);
    match waited {
        WaitOutcome::Sent => true,
        WaitOutcome::Closed => false,
        WaitOutcome::GaveUp => {
            sink.gave_up = true;
            sink.count_drop(shared);
            true
        }
    }
}

enum WaitOutcome {
    Sent,
    Closed,
    GaveUp,
}

/// Waits for queue capacity within the budget, refusing any re-exec meanwhile:
/// a wait means that the queue is full.
async fn wait_for_capacity(
    sink: &mut EventSink<'_>,
    shared: &SharedState,
    budget: Duration,
    item: QueueItem,
) -> WaitOutcome {
    let reserve = sink
        .tx
        .reserve();
    tokio::pin!(reserve);
    let expired = tokio::time::sleep(budget);
    tokio::pin!(expired);

    loop {
        tokio::select! {
            // Capacity first: a consumer that has just read the queue may be
            // asking for the teardown again.
            biased;
            permit = &mut reserve => return match permit {
                Ok(permit) => {
                    permit.send(item);
                    WaitOutcome::Sent
                }
                Err(_) => WaitOutcome::Closed,
            },
            () = sink.reexec.requested(shared) => sink.reexec.refuse_full_queue(),
            () = &mut expired => return WaitOutcome::GaveUp,
        }
    }
}

fn record_stall(shared: &SharedState, elapsed: Duration) {
    use std::sync::atomic::Ordering;

    shared
        .event_stall_nanos
        .fetch_add(
            elapsed
                .as_nanos()
                .min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
}

/// Hands one error to the application without ever waiting for capacity.
///
/// The reader's last deliveries go out here: `reader_loop` publishes the
/// disconnect status only once the loop has returned, so waiting would leave
/// the connection reading as live with nothing left to revive it.
fn dispatch_notice(sink: &mut EventSink<'_>, shared: &SharedState, item: QueueItem) -> bool {
    match sink.try_send(item) {
        None => true,
        Some(TrySendError::Closed(_)) => false,
        Some(TrySendError::Full(_)) => {
            sink.count_drop(shared);
            true
        }
    }
}

/// Background reader loop
pub(super) async fn reader_loop(
    reader: OwnedReadHalf,
    parser: EslParser,
    shared: Arc<SharedState>,
    event_tx: mpsc::Sender<QueueItem>,
    overflow: EventOverflow,
) {
    let mut reexec = ReexecReader::default();
    let result = std::panic::AssertUnwindSafe(reader_loop_inner(
        reader,
        parser,
        shared.clone(),
        &event_tx,
        overflow,
        &mut reexec,
    ));
    let reason = match futures_util::FutureExt::catch_unwind(result).await {
        Ok(reason) => reason,
        Err(payload) => {
            let reason = describe_panic(payload.as_ref());
            tracing::error!("{reason}");
            DisconnectReason::IoError(reason)
        }
    };
    // `event_tx` and `reexec` are still alive here: a consumer or a teardown
    // that sees them dropped must find the status already published.
    shared.publish_disconnect(reason);
    drop(reexec);
    #[cfg(unix)]
    shared
        .reexec
        .close();
    #[cfg(test)]
    run_test_hook(&shared.after_reexec_report);
    fail_pending_reply(&shared).await;
}

/// `panic!` carries a `&'static str` for a literal message and a `String` for a
/// formatted one; `panic_any` can carry anything else.
fn describe_panic(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("reader task panicked: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("reader task panicked: {message}")
    } else {
        "reader task panicked with a non-string payload".to_string()
    }
}

/// Fail the in-flight waiter: dropping its `oneshot::Sender` resolves
/// `send_command` to `ConnectionClosed` rather than its full command timeout.
///
/// `reader_dead` is set under the same lock so a later install fails fast
/// instead of waiting on a task that is gone.
async fn fail_pending_reply(shared: &SharedState) {
    let mut pending = shared
        .pending_reply
        .lock()
        .await;
    pending.reader_dead = true;
    if pending
        .waiting
        .take()
        .is_some()
    {
        debug!("Failing in-flight command waiter: reader loop exited");
    }
    pending.forget_owed();
}

/// Pick the body format from `Content-Type`, parse the event, hand it over.
///
/// `Break` ends the reader loop, which here only happens once the consumer has
/// dropped the stream.
async fn dispatch_parsed_event(
    message: EslMessage,
    parser: &EslParser,
    shared: &SharedState,
    sink: &mut EventSink<'_>,
) -> ControlFlow<DisconnectReason> {
    let ct = message
        .headers
        .header_str(HEADER_CONTENT_TYPE);

    // log/data uses single-level framing handled inside parse_event.
    let format = if ct == Some(CONTENT_TYPE_LOG_DATA) {
        EventFormat::Plain
    } else {
        match ct.map(EventFormat::from_content_type) {
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                warn!("Unknown event content type: {}", e);
                if !dispatch_notice(
                    sink,
                    shared,
                    Err(EslError::InvalidEventFormat {
                        format: e
                            .0
                            .clone(),
                    }),
                ) {
                    debug!("Event channel closed, reader exiting");
                    return ControlFlow::Break(DisconnectReason::EventStreamDropped);
                }
                return ControlFlow::Continue(());
            }
            None => EventFormat::Plain,
        }
    };

    let event_result = parser.parse_event(message, format);
    if !dispatch_event(sink, shared, event_result).await {
        debug!("Event channel closed, reader exiting");
        return ControlFlow::Break(DisconnectReason::EventStreamDropped);
    }
    ControlFlow::Continue(())
}

/// Routes one parsed message to the event channel or to the waiting command.
///
/// `Break` ends the reader loop, carrying the same reason its exits return.
async fn dispatch_message(
    message: EslMessage,
    parser: &EslParser,
    shared: &SharedState,
    sink: &mut EventSink<'_>,
) -> ControlFlow<DisconnectReason> {
    match message.message_type {
        MessageType::Event => return dispatch_parsed_event(message, parser, shared, sink).await,
        MessageType::CommandReply | MessageType::ApiResponse => {
            #[cfg(test)]
            run_test_hook(&shared.before_reply_lock);
            let mut pending = shared
                .pending_reply
                .lock()
                .await;
            let report = if let Some(ticket) = pending.take_owed() {
                late_reply(ticket, message)
            } else if let Some(waiter) = pending
                .waiting
                .take()
            {
                // Fails only when the command's future was dropped mid-wait.
                match waiter
                    .tx
                    .send(message)
                {
                    Ok(()) => return ControlFlow::Continue(()),
                    Err(message) => late_reply(waiter.ticket, message),
                }
            } else {
                EslError::UnsolicitedReply {
                    response: Box::new(EslResponse::from_message(message)),
                }
            };
            drop(pending);
            if !shared.report_stray_reply(report) {
                debug!("Event stream dropped, reader exiting");
                return ControlFlow::Break(DisconnectReason::EventStreamDropped);
            }
            ControlFlow::Continue(())
        }
        MessageType::Disconnect => {
            let disposition = message
                .headers
                .header_str("Content-Disposition");
            if disposition == Some("linger") {
                debug!("Received disconnect notice with linger disposition, ignoring");
                return ControlFlow::Continue(());
            }
            let controlled_session_uuid = message
                .headers
                .header_str("Controlled-Session-UUID")
                .map(str::to_string);
            info!("Received disconnect notice from server");
            ControlFlow::Break(DisconnectReason::ServerNotice {
                controlled_session_uuid,
                body: message.body,
            })
        }
        MessageType::RudeRejection => {
            let reason = message
                .body
                .unwrap_or_else(|| "rude-rejection without body".to_string());
            warn!("Rude rejection from server: {}", reason);
            if !dispatch_notice(
                sink,
                shared,
                Err(EslError::AccessDenied {
                    reason: reason.clone(),
                }),
            ) {
                debug!("Event channel closed before the rude rejection was delivered");
            }
            ControlFlow::Break(DisconnectReason::AccessDenied(reason))
        }
        MessageType::AuthRequest => {
            // Post-authentication it means FreeSWITCH and the client are out of
            // sync, so the session cannot be trusted to continue.
            let reason = "unsolicited auth/request received after authentication".to_string();
            warn!("{reason}");
            if !dispatch_notice(sink, shared, Err(EslError::protocol_error(reason.clone()))) {
                debug!("Event channel closed before the desync error was delivered");
            }
            ControlFlow::Break(DisconnectReason::ProtocolError(reason))
        }
    }
}

/// How a connection ended while a teardown waited for the reader.
#[cfg(unix)]
struct ReexecLost {
    reason: DisconnectReason,
    failure: &'static str,
    source: Option<EslError>,
}

/// Publishes the reason, then answers the teardown, whose caller must find the
/// status already set.
#[cfg(unix)]
fn lose_reexec(
    shared: &SharedState,
    reexec: &mut ReexecReader,
    lost: ReexecLost,
) -> DisconnectReason {
    shared.publish_disconnect(
        lost.reason
            .clone(),
    );
    let answered = reexec.answer(ReexecOutcome::Lost(EslError::ReexecReaderLost {
        reason: lost
            .failure
            .into(),
        source: lost
            .source
            .map(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
    }));
    #[cfg(test)]
    run_test_hook(&shared.after_reexec_report);
    if !answered {
        debug!("Re-exec caller gone before the failure was delivered");
    }
    lost.reason
}

/// Where the wait for the end of the message in progress led.
#[cfg(unix)]
enum Boundary {
    Reached,
    TimedOut,
    CallerGone,
    Lost(ReexecLost),
}

/// Answers a teardown: `Break` when the reader stops for it, or when the
/// connection ended, `Continue` when it goes on reading with nothing lost.
#[cfg(unix)]
async fn stop_for_reexec(
    shared: &SharedState,
    reader: &mut OwnedReadHalf,
    parser: &mut EslParser,
    read_buffer: &mut [u8],
    sink: &mut EventSink<'_>,
    last_recv: &mut Instant,
) -> ControlFlow<DisconnectReason> {
    sink.note_queue_level();
    match sink
        .tx
        .try_reserve()
    {
        Ok(permit) => sink.reserved = Some(permit),
        Err(TrySendError::Full(())) => {
            sink.reexec
                .refuse_full_queue();
            return ControlFlow::Continue(());
        }
        Err(TrySendError::Closed(())) => {
            let lost = ReexecLost {
                reason: DisconnectReason::EventStreamDropped,
                failure: "the event stream was dropped",
                source: None,
            };
            return ControlFlow::Break(lose_reexec(shared, sink.reexec, lost));
        }
    }
    #[cfg(test)]
    run_test_hook(&shared.reexec_accepted);

    let boundary = finish_message(shared, reader, parser, read_buffer, sink, last_recv).await;
    // Released before the answer: the caller may look at the queue next.
    sink.reserved = None;
    match boundary {
        Boundary::Reached => {}
        Boundary::TimedOut => {
            sink.reexec
                .refuse(ReexecRefusal::BoundaryTimeout);
            return ControlFlow::Continue(());
        }
        Boundary::CallerGone => {
            debug!("Re-exec teardown dropped before the message in progress ended");
            return ControlFlow::Continue(());
        }
        Boundary::Lost(lost) => return ControlFlow::Break(lose_reexec(shared, sink.reexec, lost)),
    }

    let residual = parser
        .remaining_bytes()
        .to_vec();
    let owed_replies = shared
        .pending_reply
        .lock()
        .await
        .owed_count();
    debug!(
        "Stopping for re-exec, {} residual bytes, {owed_replies} replies owed",
        residual.len()
    );
    let stopped = Stopped {
        residual,
        owed_replies,
    };
    if sink
        .reexec
        .answer(ReexecOutcome::Stopped(stopped))
    {
        ControlFlow::Break(DisconnectReason::ReexecTeardown)
    } else {
        debug!("Re-exec teardown dropped before the reader stopped");
        ControlFlow::Continue(())
    }
}

/// Receives the rest of the body in progress, if there is one, and dispatches
/// its message, taking no byte past it off the socket.
#[cfg(unix)]
async fn finish_message(
    shared: &SharedState,
    reader: &mut OwnedReadHalf,
    parser: &mut EslParser,
    read_buffer: &mut [u8],
    sink: &mut EventSink<'_>,
    last_recv: &mut Instant,
) -> Boundary {
    use crate::constants::REEXEC_BOUNDARY_TIMEOUT_MS;

    let deadline = Instant::now() + Duration::from_millis(REEXEC_BOUNDARY_TIMEOUT_MS);
    // Needs no complete message buffered: a read of zero bytes is taken for EOF.
    while let Some(missing) = parser.missing_body_bytes() {
        let wanted = missing.min(read_buffer.len());
        let left = deadline.saturating_duration_since(Instant::now());
        let step = tokio::select! {
            biased;
            () = sink.reexec.caller_gone() => return Boundary::CallerGone,
            step = read_into_parser(reader, parser, &mut read_buffer[..wanted], left) => step,
        };
        match step {
            Ok(ReadStep::Fed) => *last_recv = Instant::now(),
            Ok(ReadStep::Idle) => return Boundary::TimedOut,
            Ok(ReadStep::Eof) => {
                info!("Connection closed (EOF) while finishing a message for re-exec");
                return Boundary::Lost(ReexecLost {
                    reason: DisconnectReason::ConnectionClosed,
                    failure: "the connection closed before the message in progress ended",
                    source: None,
                });
            }
            Err(e) => return Boundary::Lost(broken_stream(e)),
        }
        let message = match parser.parse_message() {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(e) => return Boundary::Lost(broken_stream(e)),
        };
        if let ControlFlow::Break(reason) = dispatch_message(message, parser, shared, sink).await {
            return Boundary::Lost(ReexecLost {
                reason,
                failure: "the message in progress ended the connection",
                source: None,
            });
        }
    }
    Boundary::Reached
}

#[cfg(unix)]
fn broken_stream(error: EslError) -> ReexecLost {
    warn!(
        "Re-exec failed while finishing a message: {}",
        error.display_chain()
    );
    ReexecLost {
        reason: read_failure_reason(&error),
        failure: "the message in progress could not be read",
        source: Some(error),
    }
}

/// The reason a failed socket read or parser feed ends the reader with.
fn read_failure_reason(error: &EslError) -> DisconnectReason {
    match error {
        EslError::Io(e) => DisconnectReason::IoError(e.to_string()),
        e => DisconnectReason::ProtocolError(
            e.display_chain()
                .to_string(),
        ),
    }
}

#[cfg(test)]
pub(super) fn run_test_hook(seam: &std::sync::Mutex<Option<fn()>>) {
    let hook = seam
        .lock()
        .expect("test seam lock")
        .take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Traffic-idle check for the read-timeout tick; a zero threshold disables it.
fn liveness_expired(shared: &SharedState, last_recv: Instant) -> bool {
    use std::sync::atomic::Ordering;

    #[cfg(unix)]
    if shared
        .liveness_paused
        .load(Ordering::Relaxed)
    {
        return false;
    }
    let threshold_ms = shared
        .liveness_timeout_ms
        .load(Ordering::Relaxed);
    if threshold_ms == 0 {
        return false;
    }
    let elapsed = last_recv.elapsed();
    if elapsed <= Duration::from_millis(threshold_ms) {
        return false;
    }
    warn!(
        "Liveness timeout: {}ms without traffic (threshold {}ms)",
        elapsed.as_millis(),
        threshold_ms
    );
    true
}

/// Returns the reason its caller publishes.
async fn reader_loop_inner(
    mut reader: OwnedReadHalf,
    mut parser: EslParser,
    shared: Arc<SharedState>,
    event_tx: &mpsc::Sender<QueueItem>,
    overflow: EventOverflow,
    reexec: &mut ReexecReader,
) -> DisconnectReason {
    let mut read_buffer = [0u8; SOCKET_BUF_SIZE];
    let mut last_recv = Instant::now();
    let mut sink = EventSink {
        tx: event_tx,
        overflow,
        overflow_warned: false,
        gave_up: false,
        stalled: Duration::ZERO,
        reserved: None,
        reexec,
    };

    loop {
        // Try to parse a complete message from buffered data first
        match parser.parse_message() {
            Ok(Some(message)) => {
                #[cfg(test)]
                run_test_hook(&shared.induced_panic);
                let flow = dispatch_message(message, &parser, &shared, &mut sink).await;
                // A stall reads nothing, but the peer never stopped sending.
                last_recv += std::mem::take(&mut sink.stalled);
                match flow {
                    ControlFlow::Continue(()) => continue,
                    ControlFlow::Break(reason) => return reason,
                }
            }
            Ok(None) => {
                // Need more data from socket
            }
            Err(e) => {
                let reason = e
                    .display_chain()
                    .to_string();
                warn!("Parser error: {}", reason);
                return DisconnectReason::ProtocolError(reason);
            }
        }

        let tick = Duration::from_millis(READER_TICK_MS);
        let read_result = tokio::select! {
            biased;
            () = sink.reexec.requested(&shared) => None,
            result = read_into_parser(&mut reader, &mut parser, &mut read_buffer, tick) => {
                Some(result)
            }
        };
        let Some(read_result) = read_result else {
            #[cfg(unix)]
            if let ControlFlow::Break(reason) = stop_for_reexec(
                &shared,
                &mut reader,
                &mut parser,
                &mut read_buffer,
                &mut sink,
                &mut last_recv,
            )
            .await
            {
                return reason;
            }
            continue;
        };

        match read_result {
            Ok(ReadStep::Fed) => last_recv = Instant::now(),
            Ok(ReadStep::Eof) => {
                info!("Connection closed (EOF)");
                return DisconnectReason::ConnectionClosed;
            }
            Ok(ReadStep::Idle) => {
                if liveness_expired(&shared, last_recv) {
                    return DisconnectReason::HeartbeatExpired;
                }
            }
            Err(e) => {
                warn!("Read error: {}", e.display_chain());
                return read_failure_reason(&e);
            }
        }
    }
}
