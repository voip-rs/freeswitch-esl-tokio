//! Commands an [`EslClient`] sends, and the event stream beside it.
//!
//! `resubscribe_from` never leaves a wanted event unsubscribed. Leaving `ALL`, it
//! removes every event type the new subscription does not name instead of sending
//! `nixevent ALL`, which clears the wanted ones too. The price is extra events, not
//! missing ones: the `CUSTOM` subclasses `ALL` registered, and any type this crate does
//! not list, keep arriving. A caller that wants an exact state takes `resubscribe` and
//! its loss window.

use std::borrow::Borrow;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep_until, Instant};
use tracing::{debug, info, warn};

use crate::{
    command::{BgApiOptions, DivertMode, EslCommand, EslResponse, ExecuteOptions},
    constants::{REPLY_COMMAND_NOT_FOUND, REPLY_NO_KEYWORDS, UNDEF_VALUE},
    error::{EslError, EslResult},
    event::{
        event_name_key, order_event_tokens, EslEvent, EslEventType, EventFormat, EventSubscription,
    },
    headers::EventHeader,
    protocol::EslMessage,
    LogLevel,
};

use super::{
    saturating_millis, stored_millis, AbandonedMidWrite, CommandTicket, ConnectionStatus,
    DisconnectReason, EslClient, EslEventStream, Liveness, ReplyReceiver, ReplyWait,
    TruncatedAuthReply,
};

pub(super) const ABANDONED_MID_WRITE: &str = "a command was dropped before it was fully written";
const WRITE_TIMED_OUT: &str = "a command was not fully written within the command timeout";

impl EslClient {
    /// Send a command and wait for the reply.
    ///
    /// The writer lock is held through the entire send-and-receive cycle to
    /// prevent concurrent commands from overwriting the pending reply slot
    /// (ESL is a sequential request/response protocol).
    ///
    /// Dropping the future once the command is written keeps correlation: its
    /// reply, still owed or already received, arrives on the event stream as
    /// [`EslError::LateReply`], as does that of a command that timed out. A
    /// `select!` that takes another branch drops it that way.
    /// Dropping it while the write is still pending leaves part of the command
    /// on the wire: the next command closes the connection and returns a
    /// connection error.
    ///
    /// The command timeout runs from the start of the write to the reply. A
    /// write it cuts short leaves the stream in the same state, so the
    /// connection is closed and commands queued behind it fail.
    ///
    /// Whatever the timeout, the command ends with a connection error once the
    /// connection status leaves [`Connected`](ConnectionStatus::Connected):
    /// a liveness expiry, a [`disconnect`](Self::disconnect) or a reader exit
    /// releases it, and the writer with it.
    pub async fn send_command(&self, command: EslCommand) -> EslResult<EslResponse> {
        self.send_command_waiting(command, ReplyWait::ConnectionDefault)
            .await
    }

    /// [`send_command`](Self::send_command) with its own timeout instead of the
    /// connection's [`set_command_timeout`](Self::set_command_timeout).
    ///
    /// `None` or [`Duration::ZERO`] waits for the reply however long it takes,
    /// as does a timeout too large to add to the current time.
    ///
    /// The timeout starts once this command holds the writer: time spent
    /// queued behind another command is not counted.
    pub async fn send_command_with_timeout(
        &self,
        command: EslCommand,
        reply_timeout: impl Into<Option<Duration>>,
    ) -> EslResult<EslResponse> {
        self.send_command_waiting(command, ReplyWait::per_call(reply_timeout.into()))
            .await
    }

    async fn send_command_waiting(
        &self,
        command: EslCommand,
        wait: ReplyWait,
    ) -> EslResult<EslResponse> {
        if !self.is_connected() {
            return Err(EslError::NotConnected);
        }

        let command_str = command.to_wire_format()?;
        debug!(">> {}", command.redact_wire(&command_str));

        // Lock writer -- serializes concurrent commands and holds through reply.
        let mut writer = self
            .writer
            .lock()
            .await;
        // The connection ended while this command queued, perhaps behind a
        // disconnect() or a write cut short: nothing may follow on the wire.
        if !self.is_connected() {
            return Err(EslError::ConnectionClosed);
        }

        // Set up reply channel
        let (tx, rx) = oneshot::channel();
        let (ticket, written_flag) = {
            let mut pending = self
                .shared
                .pending_reply
                .lock()
                .await;
            // Checked under the same lock fail_pending_reply takes: the entry
            // is_connected() snapshot can go stale while awaiting the writer
            // lock, and a waiter installed after the reader exited would never
            // be woken.
            if pending.reader_dead {
                return Err(EslError::ConnectionClosed);
            }
            match pending.install(tx) {
                Ok(installed) => installed,
                Err(AbandonedMidWrite) => {
                    drop(pending);
                    return Err(self
                        .close_unframeable(&mut writer, ABANDONED_MID_WRITE)
                        .await);
                }
            }
        };

        // Declared after the writer guard, so dropped before it: the reply is
        // reported before another command or a teardown can take the writer.
        let mut reply = ReplyReceiver {
            rx,
            ticket,
            shared: &self.shared,
        };

        let wait = match wait {
            ReplyWait::ConnectionDefault => match self
                .shared
                .command_timeout_ms
                .load(Ordering::Relaxed)
            {
                0 => None,
                ms => Some(Duration::from_millis(ms)),
            },
            ReplyWait::Unbounded => None,
            ReplyWait::For(wait) => Some(wait),
        };
        let deadline = wait.and_then(|wait| Instant::now().checked_add(wait));
        let timeout_ms = wait.map_or(0, saturating_millis);
        let expired = deadline_passed(deadline);
        tokio::pin!(expired);
        let ended = connection_ended(
            self.status_rx
                .clone(),
        );
        tokio::pin!(ended);

        let written = tokio::select! {
            biased;
            written = writer.write_all(command_str.as_bytes()) => written,
            () = &mut ended => {
                self.drop_unwritten_waiter().await;
                shutdown_after_partial_write(&mut writer).await;
                return Err(EslError::ConnectionClosed);
            }
            () = &mut expired => {
                self.drop_unwritten_waiter().await;
                return Err(self
                    .close_unframeable(&mut writer, WRITE_TIMED_OUT)
                    .await);
            }
        };
        if written.is_ok() {
            written_flag.store(true, Ordering::Release);
        }
        if let Err(e) = written {
            self.drop_unwritten_waiter()
                .await;
            self.close_after_partial_write(&mut writer, DisconnectReason::IoError(e.to_string()))
                .await;
            return Err(EslError::Io(e));
        }

        // Wait for reply from reader task (writer still locked)
        let message = tokio::select! {
            biased;
            received = &mut reply.rx => match received {
                Ok(message) => message,
                Err(e) => {
                    debug!("pending reply channel closed: {e}");
                    return Err(EslError::ConnectionClosed);
                }
            },
            () = &mut ended => match self.abandon_reply(&mut reply.rx).await {
                Ok(message) => message,
                Err(_) => return Err(EslError::ConnectionClosed),
            },
            () = &mut expired => match self.abandon_reply(&mut reply.rx).await {
                Ok(message) => message,
                Err(Some(ticket)) => return Err(EslError::CommandTimeout { timeout_ms, ticket }),
                Err(None) => return Err(EslError::ConnectionClosed),
            },
        };

        drop(writer);

        let response = EslResponse::from_message(message);
        debug!("Received response: success={}", response.is_success());
        Ok(response)
    }

    /// Gives up waiting for a written command's reply. `Err(Some)` is the
    /// ticket its reply stays owed under; `Ok` is the reply the reader handed
    /// over before the waiter could be taken back, `Err(None)` the reader's
    /// exit in that same window.
    async fn abandon_reply(
        &self,
        rx: &mut oneshot::Receiver<EslMessage>,
    ) -> Result<EslMessage, Option<CommandTicket>> {
        let mut pending = self
            .shared
            .pending_reply
            .lock()
            .await;
        if let Some(waiter) = pending
            .waiting
            .take()
        {
            pending
                .stale
                .push_back(waiter.ticket);
            return Err(Some(waiter.ticket));
        }
        drop(pending);
        rx.try_recv()
            .map_err(|e| {
                debug!("pending reply channel closed: {e}");
                None
            })
    }

    /// Clears the waiter of a command whose write did not complete: no reply
    /// can be counted on, and the connection is closed behind it. Moving it to
    /// `stale` instead would leave teardown a phantom command in flight.
    async fn drop_unwritten_waiter(&self) {
        self.shared
            .pending_reply
            .lock()
            .await
            .waiting = None;
    }

    /// Send a command and require a successful response, discarding the body.
    async fn send_command_ok(&self, command: EslCommand) -> EslResult<()> {
        self.send_command(command)
            .await?
            .into_result()
            .map(|_| ())
    }

    /// Execute API command synchronously.
    ///
    /// **Warning: this blocks the entire ESL socket.** FreeSWITCH processes
    /// `api` commands inline -- no events are delivered and no other commands
    /// can be sent on this connection until the command finishes. For commands
    /// that may take a long time (`originate`, `conference`, bulk operations),
    /// use [`bgapi`](Self::bgapi) instead so events keep flowing.
    ///
    /// [`EslResponse::api_result`] is the single check this needs. A command
    /// FreeSWITCH refuses (an `esl-allowed-api` gate) never runs, and is
    /// answered as a reply with no body; one that runs and fails reports in the
    /// body. `api_result` covers both. Use
    /// [`parse_api_body`](crate::parse_api_body) for `BACKGROUND_JOB` event
    /// bodies, which carry only the second kind.
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), freeswitch_esl_tokio::EslError> {
    /// let resp = client.api("status").await?;
    /// let status = resp.api_result()?;
    /// println!("{}", status);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn api(&self, command: &str) -> EslResult<EslResponse> {
        let cmd = EslCommand::Api {
            command: command.to_string(),
        };
        self.send_command(cmd)
            .await
    }

    /// [`api`](Self::api) with its own reply timeout; see
    /// [`send_command_with_timeout`](Self::send_command_with_timeout).
    pub async fn api_with_timeout(
        &self,
        command: &str,
        reply_timeout: impl Into<Option<Duration>>,
    ) -> EslResult<EslResponse> {
        let cmd = EslCommand::Api {
            command: command.to_string(),
        };
        self.send_command_with_timeout(cmd, reply_timeout)
            .await
    }

    /// Execute background API command.
    ///
    /// Returns immediately with a `Job-UUID` in the response. The actual result
    /// arrives later as a [`EslEventType::BackgroundJob`] event -- subscribe to it
    /// and correlate via [`HeaderLookup::job_uuid()`](crate::HeaderLookup::job_uuid) / [`EslResponse::job_uuid`]:
    ///
    /// Correlating is a correctness requirement, not a way to find your result
    /// faster. `BACKGROUND_JOB` is fired on the global event bus, so every ESL
    /// client on the switch receives every other client's job results -- including
    /// an operator's `fs_cli -x 'bgapi ...'`. An event loop that acts on any
    /// `BACKGROUND_JOB` it sees will act on results it never asked for, and
    /// "I only issue one at a time" does not make the ones you see yours.
    /// [`BgJobTracker`](crate::BgJobTracker) owns the bookkeeping.
    ///
    /// A result is not guaranteed to arrive at all: one that fires while no
    /// connection is up, or before the next one has subscribed, is gone. Pair
    /// correlation with a deadline of your own -- see
    /// [`BgJobTracker::retain`](crate::BgJobTracker::retain).
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), freeswitch_esl_tokio::EslError> {
    /// let resp = client.bgapi("originate user/1000 &park").await?;
    /// let job_uuid = resp.job_uuid().expect("bgapi returns Job-UUID header");
    /// // Match against event.job_uuid() in the event loop
    /// # Ok(())
    /// # }
    /// ```
    pub async fn bgapi(&self, command: &str) -> EslResult<EslResponse> {
        self.bgapi_with_options(command, BgApiOptions::default())
            .await
    }

    /// [`bgapi`](Self::bgapi) with a Job-UUID of your own, or its own timeout
    /// for the reply.
    ///
    /// A UUID known before the send identifies the job whatever becomes of the
    /// reply:
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), freeswitch_esl_tokio::EslError> {
    /// use freeswitch_esl_tokio::BgApiOptions;
    ///
    /// let options = BgApiOptions::new().with_job_uuid("nightly-status-0001")?;
    /// client.bgapi_with_options("status", options).await?.into_result()?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn bgapi_with_options(
        &self,
        command: &str,
        options: BgApiOptions,
    ) -> EslResult<EslResponse> {
        let wait = match options.timeout() {
            Some(timeout) => ReplyWait::per_call(Some(timeout)),
            None => ReplyWait::ConnectionDefault,
        };
        let cmd = EslCommand::BgApi {
            command: command.to_string(),
            job_uuid: options
                .job_uuid()
                .map(str::to_string),
        };
        self.send_command_waiting(cmd, wait)
            .await
    }

    /// Subscribe to all events.
    ///
    /// Convenience wrapper for `subscribe_events(format, &[EslEventType::All])`.
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), freeswitch_esl_tokio::EslError> {
    /// use freeswitch_esl_tokio::EventFormat;
    /// client.subscribe_all_events(EventFormat::Plain).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_all_events(&self, format: EventFormat) -> EslResult<()> {
        self.subscribe_events(format, &[EslEventType::All])
            .await
    }

    /// Subscribe to events by typed enum variants.
    ///
    /// To subscribe to all events, use
    /// [`subscribe_all_events`](Self::subscribe_all_events).
    ///
    /// One token the login's `esl-allowed-events` refuses fails the whole
    /// command with `-ERR permission denied`, yet the tokens the switch applied
    /// before it stay subscribed, and so does the format. On a connection with
    /// no earlier successful subscription they deliver nothing until the next
    /// one succeeds. A [`CommandFailed`](EslError::CommandFailed) is no proof
    /// that nothing changed: send an event the login may lack in its own call.
    ///
    /// The order of `events` is not load-bearing: `CUSTOM` is emitted last
    /// whatever position it was given in.
    ///
    /// `EslEventType::Custom` on its own delivers **nothing**: FreeSWITCH gates
    /// custom events on the listener's subclass hash, and only `All` populates
    /// that wholesale. Name the subclasses you want on an
    /// [`EventSubscription`] and pass it to
    /// [`apply_subscription`](Self::apply_subscription):
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), Box<dyn std::error::Error>> {
    /// use freeswitch_esl_tokio::{EventFormat, EventSubscription};
    /// let sub = EventSubscription::new(EventFormat::Plain)
    ///     .with_custom_subclass("sofia::register")?
    ///     .with_custom_subclass("sofia::unregister")?;
    /// client.apply_subscription(&sub).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_events<T: Borrow<EslEventType>>(
        &self,
        format: EventFormat,
        events: impl IntoIterator<Item = T>,
    ) -> EslResult<()> {
        let sub = EventSubscription::new(format).with_events(events);
        self.send_subscription_events(&sub)
            .await?;
        info!("Subscribed to events with format {:?}", format);
        Ok(())
    }

    /// Send the ESL `event` command for a subscription.
    ///
    /// Does nothing if the subscription has no events, raw events, or custom
    /// subclasses. Delegates ALL-collapse to [`EventSubscription::to_event_string`].
    async fn send_subscription_events(&self, sub: &EventSubscription) -> EslResult<()> {
        if let Some(events_str) = sub.to_event_string() {
            let cmd = EslCommand::Events {
                format: sub.format(),
                events: events_str,
            };
            self.send_command_ok(cmd)
                .await?;
        }
        Ok(())
    }

    /// Send ESL `filter` commands for each (header, value) pair.
    async fn apply_filters<'a>(
        &self,
        filters: impl IntoIterator<Item = &'a (String, String)>,
    ) -> EslResult<()> {
        for (header, value) in filters {
            self.filter_raw(header, value)
                .await?;
        }
        Ok(())
    }

    /// Subscribe to events using a raw event name string, sent verbatim.
    ///
    /// Prefer [`EventSubscription`]: its
    /// `custom_subclass()` covers `CUSTOM` subclasses and its `event_raw()`
    /// covers event types not yet in [`EslEventType`], and it orders the token
    /// list correctly. This method exists for a list neither can express.
    ///
    /// `CUSTOM` must come last: FreeSWITCH reads every token after it as a
    /// subclass name, so an event type placed after it is never subscribed and
    /// the command still returns `+OK`. Nothing here checks that — the
    /// event-type/subclass distinction is gone once the list is one flat
    /// string, so the detectable case comes back as a [`SwallowedEventTypes`].
    ///
    /// A refused token leaves the ones before it subscribed; see
    /// [`subscribe_events`](Self::subscribe_events).
    ///
    /// ```rust,no_run
    /// # async fn example(client: &freeswitch_esl_tokio::EslClient) -> Result<(), Box<dyn std::error::Error>> {
    /// use freeswitch_esl_tokio::EventFormat;
    /// client
    ///     .subscribe_events_raw(EventFormat::Plain, "HEARTBEAT CUSTOM sofia::register")
    ///     .await?
    ///     .into_result()?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_events_raw(
        &self,
        format: EventFormat,
        events: &str,
    ) -> EslResult<SwallowedEventTypes> {
        let cmd = EslCommand::Events {
            format,
            events: events.to_string(),
        };

        self.send_command_ok(cmd)
            .await?;
        info!(
            "Subscribed to raw events '{}' with format {:?}",
            events, format
        );
        Ok(SwallowedEventTypes::of(events))
    }

    /// Set event filter using a typed [`EventHeader`].
    pub async fn filter(&self, header: EventHeader, value: &str) -> EslResult<()> {
        self.filter_raw(header.as_str(), value)
            .await
    }

    /// Set event filter using a raw header name string.
    ///
    /// Prefer [`filter`](Self::filter) when the header has an [`EventHeader`]
    /// variant. Use this only for headers not yet covered by the typed enum.
    pub async fn filter_raw(&self, header: &str, value: &str) -> EslResult<()> {
        let cmd = EslCommand::Filter {
            header: header.to_string(),
            value: value.to_string(),
        };

        self.send_command_ok(cmd)
            .await?;
        debug!("Set event filter: {} = {}", header, value);
        Ok(())
    }

    /// Apply an [`EventSubscription`] by sending its filters and event command.
    ///
    /// Sends each filter via [`filter_raw`](Self::filter_raw), then subscribes
    /// to the configured events. Does nothing if the subscription is empty.
    ///
    /// FreeSWITCH's `event` command is additive and idempotent -- subscribing
    /// to an event type that is already subscribed is a no-op (the server
    /// stores subscriptions as a boolean-per-type array). It is safe to call
    /// this on a connection that already has subscriptions; new types are
    /// added, existing ones are unaffected.
    ///
    /// The caller retains ownership of the subscription for use during
    /// reconnection.
    ///
    /// The events go out as one command, so a refused token leaves the ones
    /// before it subscribed; see [`subscribe_events`](Self::subscribe_events).
    pub async fn apply_subscription(&self, sub: &EventSubscription) -> EslResult<()> {
        self.apply_filters(sub.filters())
            .await?;
        self.send_subscription_events(sub)
            .await
    }

    /// Replace the current subscription with a new one.
    ///
    /// The sequence is:
    ///
    /// 1. Send the new `event` command (additive -- no events are lost yet)
    /// 2. Clear all filters and re-add the new ones
    /// 3. `noevents` + re-send `event` to remove stale event types
    ///
    /// **Step 3 introduces a hard event-loss window.** `noevents` unsubscribes
    /// from all events; any events that arrive between `noevents` and the
    /// subsequent `event` command are permanently lost. Between steps 2 and 3
    /// there is also a brief window where stale event types from the old
    /// subscription may be delivered (extra events, not missing events).
    ///
    /// For loss-free subscription changes use
    /// [`resubscribe_from`](Self::resubscribe_from), which diffs old and new
    /// and uses `nixevent` to remove only the delta — new types are subscribed
    /// before old ones are removed, so no desired event type is ever
    /// unsubscribed.
    ///
    /// Each step returns its error at once. One that fails at the last leaves
    /// nothing subscribed: `noevents` has already gone through.
    pub async fn resubscribe(&self, sub: &EventSubscription) -> EslResult<()> {
        // Step 1: add new event types (additive, no gap yet)
        self.send_subscription_events(sub)
            .await?;

        // Step 2: replace filters
        self.filter_delete_all()
            .await?;
        self.apply_filters(sub.filters())
            .await?;

        // Step 3: clear stale event types and re-apply (loss window: see doc)
        self.noevents()
            .await?;
        self.send_subscription_events(sub)
            .await
    }

    /// Replace the current subscription using a diff against the old one.
    ///
    /// Adds what `new` names and `old` does not, then removes the rest, so an
    /// event both let through is delivered the whole time:
    ///
    /// 1. `event` with everything in `new` (additive)
    /// 2. `filter` for each filter only `new` has, then `filter delete` for each
    ///    only `old` has; a `new` without filters clears every one at once
    /// 3. `nixevent` for the event types and custom subclasses only `old` has
    ///
    /// Two cases do not end, or do not start, with exactly what `new` names:
    ///
    /// - Leaving [`EslEventType::All`], the `CUSTOM` subclasses it registered
    ///   keep arriving, as does any event type this crate does not list.
    /// - Going from no filter to several, the first one added narrows the stream
    ///   to its own matches until the others are in.
    ///
    /// The caller must provide the old subscription that was previously
    /// applied. If it doesn't match what the server actually has (e.g. after a
    /// reconnection), use [`resubscribe`](Self::resubscribe) instead. A filter
    /// in neither subscription stays, unless `new` has none and `old` had some.
    ///
    /// A refused token in step 1 leaves the ones before it subscribed and
    /// skips the later steps; see [`subscribe_events`](Self::subscribe_events).
    pub async fn resubscribe_from(
        &self,
        old: &EventSubscription,
        new: &EventSubscription,
    ) -> EslResult<()> {
        self.send_subscription_events(new)
            .await?;

        self.replace_filters(old.filters(), new.filters())
            .await?;

        match removed_event_tokens(old, new) {
            Some(removed) => none_known_is_removed(
                self.send_nixevent(removed)
                    .await,
            ),
            None => Ok(()),
        }
    }

    async fn replace_filters(
        &self,
        old: &[(String, String)],
        new: &[(String, String)],
    ) -> EslResult<()> {
        // Deleted one by one, the filters not yet gone would drop events that
        // no filter at all lets through.
        if new.is_empty() && !old.is_empty() {
            return self
                .filter_delete_all()
                .await;
        }
        self.apply_filters(filters_only_in(new, old))
            .await?;
        for (header, value) in filters_only_in(old, new) {
            self.filter_delete_raw(header, Some(value))
                .await?;
        }
        Ok(())
    }

    /// Execute application on channel.
    pub async fn execute(
        &self,
        app: &str,
        args: Option<&str>,
        uuid: Option<&str>,
    ) -> EslResult<EslResponse> {
        self.execute_with_options(app, args, uuid, ExecuteOptions::default())
            .await
    }

    /// Execute application on channel with custom options.
    ///
    /// See [`ExecuteOptions`] for available flags (`event-lock`, `async`, `loops`).
    pub async fn execute_with_options(
        &self,
        app: &str,
        args: Option<&str>,
        uuid: Option<&str>,
        options: ExecuteOptions,
    ) -> EslResult<EslResponse> {
        let cmd = EslCommand::Execute {
            app: app.to_string(),
            args: args.map(|s| s.to_string()),
            uuid: uuid.map(|s| s.to_string()),
            options,
        };
        self.send_command(cmd)
            .await
    }

    /// Send message to channel
    pub async fn sendmsg(&self, uuid: Option<&str>, event: EslEvent) -> EslResult<EslResponse> {
        let cmd = EslCommand::SendMsg {
            uuid: uuid.map(|s| s.to_string()),
            event,
        };
        self.send_command(cmd)
            .await
    }

    /// Fire an event into FreeSWITCH's event bus.
    ///
    /// Headers and body from the event are sent as-is (not percent-encoded),
    /// except `Content-Length`, which is written from the body.
    /// If the event has a `unique-id` header, FreeSWITCH also queues it
    /// directly to that session.
    pub async fn sendevent(&self, event: EslEvent) -> EslResult<EslResponse> {
        self.send_command(EslCommand::SendEvent { event })
            .await
    }

    /// Subscribe to session events (outbound mode, no UUID needed).
    ///
    /// Subscribes to all channel-related events for the attached session.
    /// In outbound mode, FreeSWITCH already knows the session UUID.
    pub async fn myevents(&self, format: EventFormat) -> EslResult<()> {
        let cmd = EslCommand::MyEvents { format, uuid: None };
        self.send_command_ok(cmd)
            .await
    }

    /// Subscribe to session events for a specific UUID (inbound mode).
    ///
    /// Subscribes to all channel-related events for the given session UUID.
    /// Use this in inbound mode where no session is attached to the socket.
    pub async fn myevents_uuid(&self, uuid: &str, format: EventFormat) -> EslResult<()> {
        let cmd = EslCommand::MyEvents {
            format,
            uuid: Some(uuid.to_string()),
        };
        self.send_command_ok(cmd)
            .await
    }

    /// Keep the socket open after the channel hangs up (outbound mode).
    ///
    /// Without linger, the socket closes immediately on hangup. With linger,
    /// FreeSWITCH sends a `text/disconnect-notice` with `Content-Disposition: linger`
    /// and keeps the socket open so the client can drain remaining events.
    ///
    /// Pass `None` for indefinite linger, or `Some(Duration)` for a timeout in
    /// whole seconds, a non-zero one under a second counting as one; one past
    /// `i32::MAX` seconds is refused with [`EslError::SecondsOutOfRange`].
    pub async fn linger(&self, timeout: Option<Duration>) -> EslResult<()> {
        self.send_command_ok(EslCommand::Linger { timeout })
            .await
    }

    /// Cancel linger mode (outbound mode).
    ///
    /// Only effective before the channel hangs up. After the disconnect notice
    /// has been sent, it's too late to cancel.
    pub async fn nolinger(&self) -> EslResult<()> {
        self.send_command_ok(EslCommand::NoLinger)
            .await
    }

    /// Resume dialplan execution when the socket disconnects (outbound mode).
    ///
    /// Without resume, the channel is hung up when the socket application exits.
    /// With resume, FreeSWITCH continues dialplan execution from where it left off.
    pub async fn resume(&self) -> EslResult<()> {
        self.send_command_ok(EslCommand::Resume)
            .await
    }

    /// Establish the outbound session by sending `connect` and receiving channel data.
    ///
    /// In outbound mode, this **must** be the first command sent after
    /// [`accept_outbound`](Self::accept_outbound). FreeSWITCH replies with a
    /// `command/reply` containing all channel variables for the session.
    ///
    /// The returned [`EslResponse`] contains the channel data as headers.
    /// Use [`EslResponse::header()`] to read individual channel variables
    /// (e.g., `Caller-Caller-ID-Number`, `Channel-Name`).
    pub async fn connect_session(&self) -> EslResult<EslResponse> {
        self.send_command(EslCommand::Connect)
            .await
    }

    /// Unsubscribe from specific events by typed enum variants.
    ///
    /// The inverse of [`subscribe_events`](Self::subscribe_events). Accepts
    /// multiple event types to unsubscribe from at once. As with subscribing,
    /// the order of `events` is not load-bearing and an empty list sends
    /// nothing.
    pub async fn nixevent<T: Borrow<EslEventType>>(
        &self,
        events: impl IntoIterator<Item = T>,
    ) -> EslResult<()> {
        let names: Vec<&str> = events
            .into_iter()
            .map(|e| {
                e.borrow()
                    .as_str()
            })
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let s = order_event_tokens(names, []).join(" ");
        self.send_nixevent(s)
            .await
    }

    /// Unsubscribe from events using a raw event name string, sent verbatim.
    ///
    /// Prefer [`nixevent`](Self::nixevent) when all event types have
    /// [`EslEventType`] variants. Use this only for `CUSTOM` subclasses or
    /// event types not yet covered by the typed enum.
    ///
    /// Carries the same terminal-`CUSTOM` rule and the same absence of a check
    /// as [`subscribe_events_raw`](Self::subscribe_events_raw), and reports the
    /// same [`SwallowedEventTypes`].
    pub async fn nixevent_raw(&self, events: &str) -> EslResult<SwallowedEventTypes> {
        self.send_nixevent(events.to_string())
            .await?;
        Ok(SwallowedEventTypes::of(events))
    }

    /// `nixevent` for a list built here, whose subclass tokens are subclasses
    /// whatever they are named.
    async fn send_nixevent(&self, events: String) -> EslResult<()> {
        self.send_command_ok(EslCommand::NixEvent { events })
            .await
    }

    /// Unsubscribe from all events.
    ///
    /// Clears all event subscriptions. The server flushes any queued events.
    pub async fn noevents(&self) -> EslResult<()> {
        self.send_command_ok(EslCommand::NoEvents)
            .await
    }

    /// Remove an event filter for a typed [`EventHeader`].
    ///
    /// Without a value, removes all filters for the given header.
    /// With a value, removes only the filter matching that header+value pair.
    pub async fn filter_delete(&self, header: EventHeader, value: Option<&str>) -> EslResult<()> {
        self.filter_delete_raw(header.as_str(), value)
            .await
    }

    /// Remove an event filter using a raw header name string.
    ///
    /// Prefer [`filter_delete`](Self::filter_delete) when the header has an
    /// [`EventHeader`] variant. Use this only for headers not yet covered by
    /// the typed enum.
    ///
    /// Without a value, removes all filters for the given header.
    /// With a value, removes only the filter matching that header+value pair.
    /// A header spelled `all` in any case is refused with
    /// [`FilterDeleteAllHeader`](EslError::FilterDeleteAllHeader); use
    /// [`filter_delete_all`](Self::filter_delete_all).
    pub async fn filter_delete_raw(&self, header: &str, value: Option<&str>) -> EslResult<()> {
        let cmd = EslCommand::FilterDelete {
            header: header.to_string(),
            value: value.map(|v| v.to_string()),
        };
        self.send_command_ok(cmd)
            .await
    }

    /// Remove all event filters.
    pub async fn filter_delete_all(&self) -> EslResult<()> {
        self.send_command_ok(EslCommand::FilterDeleteAll)
            .await
    }

    /// Redirect session events to the ESL connection (outbound mode).
    pub async fn divert_events(&self, mode: DivertMode) -> EslResult<()> {
        self.send_command_ok(EslCommand::DivertEvents { mode })
            .await
    }

    /// Read a channel variable (outbound mode).
    ///
    /// **Protocol quirk:** Unlike every other ESL command, `getvar` returns
    /// the raw variable value directly in `Reply-Text` with no `+OK`/`-ERR`
    /// prefix. This method hands back that text verbatim; do not use
    /// `into_result()` on the response -- it would misclassify the bare value as
    /// [`UnexpectedReply`](crate::EslError::UnexpectedReply).
    ///
    /// An unset variable produces an empty reply, which `mod_event_socket` then
    /// overwrites with its `-ERR`-prefixed filler for a reply nothing wrote to.
    /// It reads like a failure and is not one, so
    /// [`getvar`](Self::getvar) is the accessor to prefer.
    pub async fn getvar_raw(&self, name: &str) -> EslResult<String> {
        let cmd = EslCommand::GetVar {
            name: name.to_string(),
        };
        let response = self
            .send_command(cmd)
            .await?;
        response
            .reply_text()
            .map(|s| s.to_string())
            .ok_or_else(|| EslError::protocol_error("getvar response missing Reply-Text header"))
    }

    /// Read a channel variable, distinguishing "unset" from a present value.
    ///
    /// A missing variable has three spellings and none of them is a value:
    /// the literal `_undef_`, an empty `Reply-Text`, and the filler
    /// `mod_event_socket` writes over a reply a command left empty. All three
    /// normalize to `Ok(None)`.
    ///
    /// That filler is spelled like an unrecognised command, and on this command
    /// it cannot be told apart from one -- `getvar` is only reachable on a
    /// session, so an inbound connection sending it gets the same answer as an
    /// outbound one reading an unset variable.
    pub async fn getvar(&self, name: &str) -> EslResult<Option<String>> {
        let value = self
            .getvar_raw(name)
            .await?;
        Ok((!getvar_is_unset(&value)).then_some(value))
    }

    /// Enable FreeSWITCH log forwarding at the given level.
    ///
    /// Log messages stream as events with `Content-Type: log/data`.
    ///
    /// ```rust,no_run
    /// # use freeswitch_esl_tokio::{EslClient, EslError, LogLevel};
    /// # async fn run(client: EslClient) -> Result<(), EslError> {
    /// client.log(LogLevel::Warning).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn log(&self, level: LogLevel) -> EslResult<EslResponse> {
        self.send_command(EslCommand::Log { level })
            .await
    }

    /// Disable log forwarding.
    pub async fn nolog(&self) -> EslResult<EslResponse> {
        self.send_command(EslCommand::NoLog)
            .await
    }

    /// Send a no-op command (keepalive).
    pub async fn noop(&self) -> EslResult<EslResponse> {
        self.send_command(EslCommand::NoOp)
            .await
    }

    /// Send the `exit` command to gracefully close the ESL session.
    ///
    /// Unlike [`disconnect()`](Self::disconnect) which shuts down the TCP
    /// write half immediately, this sends the ESL `exit` command and waits
    /// for the server's reply before the connection closes.
    pub async fn exit(&self) -> EslResult<EslResponse> {
        self.send_command(EslCommand::Exit)
            .await
    }

    /// Whether this is an inbound (client→FreeSWITCH) or outbound
    /// (FreeSWITCH→client) connection.
    pub fn connection_mode(&self) -> super::ConnectionMode {
        self.shared
            .mode
    }

    /// Authentication response from the inbound connect handshake.
    ///
    /// For `userauth`, contains `Allowed-Events`, `Allowed-API`, and
    /// `Allowed-LOG` headers describing the user's access policy, unless
    /// [`auth_truncation`](Self::auth_truncation) says the switch cut them.
    /// Returns `None` for outbound connections (no auth handshake).
    pub fn auth_response(&self) -> Option<&EslResponse> {
        self.shared
            .auth
            .as_ref()
            .map(|auth| &auth.response)
    }

    /// The `userauth` reply, if the switch cut it to fit its 512-byte buffer.
    ///
    /// The session is authenticated and fully usable, but
    /// [`auth_response`](Self::auth_response) may give `Allowed-Events` or
    /// `Allowed-API` cut short, and lack `Allowed-API` or `Allowed-LOG`: do not
    /// read a permission's absence there as a denial. The remedy is on the
    /// switch: shorten the user's `esl-allowed-events` list. Until then every
    /// connect takes its whole connect timeout, since the end of the reply never
    /// comes.
    ///
    /// ```rust,no_run
    /// # fn example(client: &freeswitch_esl_tokio::EslClient) {
    /// if let Some(truncation) = client.auth_truncation() {
    ///     eprintln!("shorten esl-allowed-events: {truncation}");
    /// }
    /// # }
    /// ```
    ///
    /// `None` when the reply came whole, and on a connection that did not
    /// authenticate here: outbound, or adopted after a re-exec.
    pub fn auth_truncation(&self) -> Option<&TruncatedAuthReply> {
        self.shared
            .auth
            .as_ref()?
            .truncation
            .as_ref()
    }

    /// Number of events dropped due to a full event queue, reported or not yet
    /// as [`EslError::QueueFull`].
    pub fn dropped_event_count(&self) -> u64 {
        self.shared
            .dropped_events()
    }

    /// Dispatches that had to wait for event-queue capacity.
    ///
    /// Zero under [`EventOverflow::DropIncoming`](super::EventOverflow).
    pub fn event_stall_count(&self) -> u64 {
        self.shared
            .event_stall_count
            .load(Ordering::Relaxed)
    }

    /// Time the reader has spent waiting for event-queue capacity.
    ///
    /// Read beside [`event_stall_count`](Self::event_stall_count): one long
    /// stall and many short ones are the same total and different problems.
    pub fn event_stall_duration(&self) -> Duration {
        Duration::from_nanos(
            self.shared
                .event_stall_nanos
                .load(Ordering::Relaxed),
        )
    }

    /// Set liveness timeout. Any inbound TCP traffic resets the timer.
    /// `None` or [`Duration::ZERO`] disables it, the default. A non-zero timeout
    /// is kept to the millisecond, rounded up, and expiry is checked on the
    /// reader's read-timeout tick.
    ///
    /// Idle time counts from this call or from the last traffic, whichever is
    /// later, so a connection already idle gets the whole timeout. Each call
    /// starts it over.
    ///
    /// The library never sends keepalives on its own -- the timer is fed only
    /// by traffic the server pushes. On a busy connection, ordinary event
    /// traffic keeps it alive. On an **idle** connection you must arrange the
    /// traffic yourself, typically by subscribing to [`EslEventType::Heartbeat`]
    /// (`subscribe_events(.., &[EslEventType::Heartbeat])`); FreeSWITCH then
    /// emits a `HEARTBEAT` every ~20s.
    ///
    /// If that subscription is **denied** -- a permission-restricted user
    /// (`esl-allowed-events` without `HEARTBEAT`) gets `-ERR permission denied`,
    /// detectable via [`EslError::is_permission_denied`] -- the subscribe call
    /// returns a recoverable error and the connection stays usable, but no
    /// heartbeats arrive. Do not enable this timeout for such a connection, or
    /// it will trip on idle while the socket is perfectly healthy. See
    /// `examples/reconnecting_client.rs` for the gated pattern.
    ///
    /// [`EslError::is_permission_denied`]: crate::EslError::is_permission_denied
    pub fn set_liveness_timeout(&self, timeout: impl Into<Option<Duration>>) {
        let armed = timeout
            .into()
            .filter(|timeout| !timeout.is_zero())
            .map(|timeout| Liveness {
                threshold: Duration::from_millis(stored_millis(timeout)),
                armed_at: Instant::now(),
            });
        *self
            .shared
            .liveness() = armed;
    }

    /// Set command response timeout (default: 5 seconds).
    ///
    /// Applies to `send_command()`, `api()`, `bgapi()`, `subscribe_events()`,
    /// and all other methods that send a command and await a reply.
    ///
    /// `None` or [`Duration::ZERO`] removes the timeout: a command then waits
    /// for its reply until the connection ends, as described on
    /// [`send_command`](Self::send_command). A non-zero timeout is kept to the
    /// millisecond, rounded up.
    ///
    /// If increased for long-running `api()` calls, also increase or disable
    /// the liveness timeout -- `api` blocks the socket, starving the liveness timer.
    ///
    /// Raise it on an outbound socket that drives applications. In static mode
    /// a `sendmsg` reply arrives only once the application has returned, so the
    /// default bounds a prompt rather than a round trip and any real
    /// `play_and_get_digits` outlives it. See
    /// [outbound-esl-quirks.md](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md).
    pub fn set_command_timeout(&self, timeout: impl Into<Option<Duration>>) {
        let ms = timeout
            .into()
            .map_or(0, stored_millis);
        self.shared
            .command_timeout_ms
            .store(ms, Ordering::Relaxed);
    }

    /// Whether the connection is alive (not yet disconnected).
    pub fn is_connected(&self) -> bool {
        matches!(
            *self
                .status_rx
                .borrow(),
            ConnectionStatus::Connected
        )
    }

    /// Current connection status snapshot.
    pub fn status(&self) -> ConnectionStatus {
        self.status_rx
            .borrow()
            .clone()
    }

    /// Disconnect from FreeSWITCH by shutting down the write half.
    ///
    /// Sets the connection status to [`crate::DisconnectReason::ClientRequested`]
    /// before closing the socket, so callers can distinguish client-initiated
    /// disconnects from server-initiated ones. A command in flight sees the
    /// status change and gives up the writer, failing with a connection error.
    /// The event stream goes on until the peer closes its side in turn.
    ///
    /// On a connection that had already ended the status keeps its reason and
    /// the socket is shut down all the same. The one exception is a re-exec
    /// teardown: the socket belongs to the next process, and this returns `Ok`
    /// without touching it.
    ///
    /// Returns [`EslError::Io`] when the shutdown itself fails. A repeated call,
    /// or one on a socket the peer has already closed, is `Ok`.
    pub async fn disconnect(&self) -> EslResult<()> {
        info!("Client requested disconnect");
        self.shared
            .publish_disconnect(DisconnectReason::ClientRequested);
        let mut writer = self
            .writer
            .lock()
            .await;
        // Read once the writer is held: a teardown publishes before it lets go.
        #[cfg(unix)]
        if self.status() == ConnectionStatus::Disconnected(DisconnectReason::ReexecTeardown) {
            return Ok(());
        }
        writer
            .shutdown()
            .await
            .map_err(EslError::Io)?;
        Ok(())
    }

    /// Closes a connection a partial write left unframeable, and returns the
    /// error the command reports.
    async fn close_unframeable(&self, writer: &mut OwnedWriteHalf, reason: &str) -> EslError {
        self.close_after_partial_write(writer, DisconnectReason::ProtocolError(reason.into()))
            .await;
        EslError::protocol_error(reason)
    }

    pub(super) async fn close_after_partial_write(
        &self,
        writer: &mut OwnedWriteHalf,
        reason: DisconnectReason,
    ) {
        warn!("{reason}; closing the connection");
        self.shared
            .publish_disconnect(reason);
        shutdown_after_partial_write(writer).await;
    }
}

/// Resolves at `deadline`, or never without one.
async fn deadline_passed(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Resolves once the status leaves `Connected`.
async fn connection_ended(mut status: watch::Receiver<ConnectionStatus>) {
    // The sender lives in SharedState, which this client holds.
    if status
        .wait_for(|status| !matches!(status, ConnectionStatus::Connected))
        .await
        .is_err()
    {
        debug!("status sender dropped");
    }
}

/// The write half is past use once a command is cut short mid-write.
async fn shutdown_after_partial_write(writer: &mut OwnedWriteHalf) {
    if let Err(e) = writer
        .shutdown()
        .await
    {
        debug!("shutdown after a partial write failed: {e}");
    }
}

impl EslEventStream {
    /// Receive the next event, or `None` once the connection has ended and
    /// everything it left was received; it stays `None` after that.
    ///
    /// Besides events, in the order they arrived, it returns:
    ///
    /// - [`EslError::QueueFull`] at the next call after events were dropped
    ///   because the application was not draining them fast enough, with the
    ///   number dropped since the last report. While an item is queued, one is
    ///   returned before the next report.
    /// - [`EslError::UnsolicitedReply`] for a command reply no command was
    ///   waiting for, and [`EslError::LateReply`] for one whose command timed
    ///   out or was dropped. They come ahead of events already queued.
    /// - Parse errors from the reader task, in the place of their event.
    ///
    /// The session stays up after each of these.
    ///
    /// Cancel safe: dropping the future loses no event and no report.
    ///
    /// Matching `Some(Ok(event))` in a `while let` ends the loop on a parse
    /// error as well as on disconnect, with nothing to tell the two apart; use
    /// [`try_next`](Self::try_next) to propagate it instead.
    pub async fn recv(&mut self) -> Option<Result<EslEvent, EslError>> {
        loop {
            if let Some(reply) = self
                .shared
                .side_lane
                .pop_reply()
            {
                return Some(Err(reply));
            }
            // Reading a QueueFull frees no slot: one after another would starve
            // the consumer of the events still queued.
            let may_report = !self.queue_full_returned
                || self
                    .rx
                    .is_empty();
            if may_report {
                if let Some(report) = self
                    .shared
                    .side_lane
                    .take_drops(
                        self.shared
                            .dropped_events(),
                    )
                {
                    self.queue_full_returned = true;
                    return Some(Err(report));
                }
            }
            tokio::select! {
                biased;
                item = self.rx.recv() => {
                    if item.is_none() {
                        return self
                            .shared
                            .side_lane
                            .take_last(self.shared.dropped_events())
                            .map(Err);
                    }
                    self.queue_full_returned = false;
                    return item;
                }
                () = self.shared.side_lane.changed() => {}
            }
        }
    }

    /// The `?`-friendly form of [`recv`](Self::recv): `Ok(None)` is end of
    /// stream, `Err` a reader fault that `recv` would have hidden behind the
    /// same loop exit.
    pub async fn try_next(&mut self) -> EslResult<Option<EslEvent>> {
        self.recv()
            .await
            .transpose()
    }

    /// Whether the connection is alive (not yet disconnected).
    pub fn is_connected(&self) -> bool {
        matches!(
            *self
                .status_rx
                .borrow(),
            ConnectionStatus::Connected
        )
    }

    /// Current connection status snapshot.
    pub fn status(&self) -> ConnectionStatus {
        self.status_rx
            .borrow()
            .clone()
    }
}

impl Drop for EslEventStream {
    fn drop(&mut self) {
        self.shared
            .side_lane
            .close();
    }
}

/// Event-type names a raw `event` or `nixevent` list placed after `CUSTOM`,
/// which the switch read as subclass names while answering `+OK`.
///
/// Empty for a well-ordered list. Filled by
/// [`swallowed_event_types`](freeswitch_types::event::swallowed_event_types),
/// which cannot tell a subclass genuinely named like an event type from the
/// mistake; a caller who means one reads past it, anyone else checks
/// [`is_empty`](Self::is_empty) or `?`s [`into_result`](Self::into_result).
#[must_use = "an event type after CUSTOM is read as a subclass name; check is_empty() or into_result()"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwallowedEventTypes {
    events: String,
    swallowed: Vec<String>,
}

impl SwallowedEventTypes {
    fn of(events: &str) -> Self {
        Self {
            swallowed: freeswitch_types::event::swallowed_event_types(events)
                .into_iter()
                .map(str::to_string)
                .collect(),
            events: events.to_string(),
        }
    }

    /// Whether every event type in the list was taken as one.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.swallowed
            .is_empty()
    }

    /// The swallowed event-type names, in list order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.swallowed
            .iter()
            .map(String::as_str)
    }

    /// The token list as sent.
    pub fn events(&self) -> &str {
        &self.events
    }

    /// `Ok` when nothing was swallowed, else this report as the error.
    pub fn into_result(self) -> Result<(), Self> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self)
        }
    }
}

impl std::fmt::Display for SwallowedEventTypes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_empty() {
            return write!(f, "no event type follows CUSTOM in {:?}", self.events);
        }
        write!(
            f,
            "{} event type(s) after CUSTOM in {:?} read as subclass names: {}",
            self.swallowed
                .len(),
            self.events,
            self.swallowed
                .join(", ")
        )
    }
}

impl std::error::Error for SwallowedEventTypes {}

/// The `nixevent` list that leaves `new` subscribed after `old`, or `None` when
/// `old` holds nothing `new` lacks.
fn removed_event_tokens(old: &EventSubscription, new: &EventSubscription) -> Option<String> {
    let all = EslEventType::All.as_str();
    let mut kept: HashSet<String> = event_names(new)
        .map(event_name_key)
        .collect();
    if kept.contains(all) {
        return None;
    }

    // `nixevent ALL` clears the wanted types too, and `CUSTOM` only marks where
    // the subclasses start.
    kept.extend([EslEventType::All, EslEventType::Custom].map(|t| t.to_string()));
    let left_all = event_names(old).any(|name| event_name_key(name) == all);
    let every_type: &[EslEventType] = if left_all { EslEventType::ALL } else { &[] };
    let types = every_type
        .iter()
        .map(|event| -> &str { event.as_str() })
        .chain(event_names(old))
        .filter(|name| kept.insert(event_name_key(name)));

    let mut kept_subclasses: HashSet<&str> = new
        .custom_subclasses()
        .iter()
        .map(String::as_str)
        .collect();
    let subclasses = old
        .custom_subclasses()
        .iter()
        .map(String::as_str)
        .filter(|subclass| kept_subclasses.insert(subclass));

    let tokens = order_event_tokens(types, subclasses);
    (!tokens.is_empty()).then(|| tokens.join(" "))
}

fn event_names(sub: &EventSubscription) -> impl Iterator<Item = &str> {
    sub.events()
        .iter()
        .map(|event| -> &str { event.as_str() })
        .chain(
            sub.events_raw()
                .iter()
                .map(String::as_str),
        )
}

/// The filters of `list` that `other` lacks: the switch folds the case of the
/// header and compares the value exactly when it deletes one.
fn filters_only_in<'a>(
    list: &'a [(String, String)],
    other: &'a [(String, String)],
) -> impl Iterator<Item = &'a (String, String)> {
    let key = |(header, value): &'a (String, String)| (header.to_ascii_lowercase(), value.as_str());
    let mut seen: HashSet<_> = other
        .iter()
        .map(key)
        .collect();
    list.iter()
        .filter(move |filter| seen.insert(key(filter)))
}

/// A switch that knows none of the names a removal lists never subscribed them.
fn none_known_is_removed(removal: EslResult<()>) -> EslResult<()> {
    match removal {
        Err(EslError::CommandFailed { reply_text, .. }) if reply_text == REPLY_NO_KEYWORDS => {
            debug!("nixevent named no event type this switch has");
            Ok(())
        }
        other => other,
    }
}

/// Whether a `getvar` reply means the variable is not set.
fn getvar_is_unset(reply: &str) -> bool {
    reply.is_empty() || reply == UNDEF_VALUE || reply == REPLY_COMMAND_NOT_FOUND
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getvar_unset_covers_the_empty_reply_filler() {
        assert!(getvar_is_unset(""));
        assert!(getvar_is_unset(UNDEF_VALUE));
        assert!(getvar_is_unset(REPLY_COMMAND_NOT_FOUND));
        assert!(!getvar_is_unset("sofia/internal/1000@example.com"));
    }
}
