//! Channel state tracker -- reference example for ESL channel lifecycle monitoring.
//!
//! Demonstrates [`HeaderLookup`] -- the shared trait for typed header access from
//! any key-value store. `TrackedChannel` implements three methods
//! (`header_str`, `variable_str`, `sip_header_rows_str`) and gets all typed accessors for free:
//! `channel_state()`, `call_state()`, `call_direction()`, `hangup_cause()`,
//! `timetable()`, etc.
//!
//! A channel is sighted before it is readable. A row in `show channels as
//! json`, or an event naming a channel this connection has not seen, gives up a
//! UUID and nothing else; the channel becomes readable at its CHANNEL_CREATE,
//! either the one on the wire or the snapshot a `uuid_dump` returns. So
//! `uuids()` answers from the first moment and `get()` answers `None` until the
//! data lands.
//!
//! That listing is the only way to enumerate live channels, and this reads one
//! field out of it. Everything else comes from the dump, which is a serialized
//! event and needs no column-to-header translation.
//!
//! The listing and uuid_dump go out over bgapi so they never block event
//! processing -- results arrive as BACKGROUND_JOB events matched by Job-UUID.
//!
//! A channel waiting for its dump keeps the events received meanwhile and applies
//! them on top of it, since they can be newer than the snapshot.
//!
//! [`EslError::QueueFull`] means events are missing, so the channels are listed
//! again: unlisted ones are retired and listed ones are dumped again.
//!
//! Usage: RUST_LOG=info cargo run --example channel_tracker

use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Write};
use std::time::{Duration, Instant};

mod common;

use freeswitch_esl_tokio::variables::SofiaVariable;
use freeswitch_esl_tokio::{
    parse_channel_dump, BgJobResult, BgJobTracker, CallState, ChannelState, EslClient, EslError,
    EslEvent, EslEventType, EslHeaders, EslResult, EventFormat, EventHeader, HeaderLookup,
    RowError, SipHeaderRows,
};
use tracing::{debug, error, info, warn};

/// How long a job may stay in flight before it is asked for again. A
/// BACKGROUND_JOB dropped on a full queue, or fired while no connection was up,
/// never arrives and never times out on its own.
const JOB_DEADLINE: Duration = Duration::from_secs(30);

/// The previous key a CHANNEL_UUID event renames away from. Not an
/// [`EventHeader`] variant, so it is read by name.
const OLD_UNIQUE_ID: &str = "Old-Unique-ID";

/// First `n` characters of a wire value. Counted in characters, not bytes: a
/// value that decoded lossily carries replacement characters a byte slice splits.
fn truncate_chars(value: &str, n: usize) -> String {
    value
        .chars()
        .take(n)
        .collect()
}

fn short_uuid(uuid: &str) -> String {
    truncate_chars(uuid, 8)
}

fn display_or<T: Display, E: Display>(result: Result<Option<T>, E>) -> String {
    match result {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => "-".into(),
        Err(e) => {
            warn!("parse error: {e}");
            "!ERR".into()
        }
    }
}

/// The live UUIDs, which is all this listing is read for. A row without that
/// field is a broken contract, not a row to skip past.
fn listed_uuids(body: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let json: serde_json::Value = serde_json::from_str(body)?;
    let Some(rows) = json
        .get("rows")
        .and_then(|v| v.as_array())
    else {
        // An empty result carries a row count and no rows key at all.
        return Ok(Vec::new());
    };
    rows.iter()
        .map(|row| {
            row.get("uuid")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| "a listed channel carried no uuid".into())
        })
        .collect()
}

/// Whether this event carries the channel's data, or promises the event that
/// will: the state machine fires CS_INIT in the same iteration that goes on to
/// fire CHANNEL_CREATE.
fn describes_channel(event: &EslEvent, event_type: EslEventType) -> bool {
    match event_type {
        EslEventType::ChannelCreate | EslEventType::ChannelUuid => true,
        EslEventType::ChannelState => {
            matches!(event.channel_state(), Ok(Some(ChannelState::CsInit)))
        }
        _ => false,
    }
}

/// bgapi context: what was asked for, and when.
#[derive(Clone)]
enum Job {
    Dump { uuid: String, sent: Instant },
    Listing { sent: Instant },
}

impl Job {
    fn sent(&self) -> Instant {
        match self {
            Job::Dump { sent, .. } | Job::Listing { sent } => *sent,
        }
    }

    fn is_dump_of(&self, channel: &str) -> bool {
        matches!(self, Job::Dump { uuid, .. } if uuid == channel)
    }
}

/// All event headers and uuid_dump variables accumulated over the channel's
/// lifetime, in an [`EslHeaders`] so a header resolves in any casing.
///
/// Implements [`HeaderLookup`] to get all typed accessors (`channel_state()`,
/// `call_direction()`, `hangup_cause()`, `timetable()`, etc.) from just three
/// methods. Use `header(EventHeader::X)` for known headers, `header_str("X")`
/// for arbitrary header names, and `variable_str("x")` for channel variables.
struct TrackedChannel {
    data: EslHeaders,
}

// HeaderLookup requires the SIP row trait, which is what sip-header's typed
// accessors (`call_info()`, ...) read. EslHeaders implements both.
impl SipHeaderRows for TrackedChannel {
    fn sip_header_rows_str<'a>(&'a self, name: &str) -> Result<Vec<&'a str>, RowError> {
        self.data
            .sip_header_rows_str(name)
    }
}

impl HeaderLookup for TrackedChannel {
    fn header_str(&self, name: &str) -> Option<&str> {
        self.data
            .header_str(name)
    }

    fn variable_str(&self, name: &str) -> Option<&str> {
        self.data
            .variable_str(name)
    }
}

impl TrackedChannel {
    fn new() -> Self {
        Self {
            data: EslHeaders::new(),
        }
    }

    /// Merge all event headers into the data map.
    fn update_from_event(&mut self, event: &EslEvent) {
        for (key, value) in event
            .headers()
            .iter()
        {
            self.data
                .insert(key.to_string(), value.to_string());
        }
        // The unbridge still names the leg it is leaving.
        if event.is_event_type(EslEventType::ChannelUnbridge) {
            self.data
                .remove(EventHeader::OtherLegUniqueId.as_str());
        }
    }

    fn format_fields(&self) -> (String, String, String, &str, &str) {
        (
            display_or(self.channel_state()),
            display_or(self.call_state()),
            display_or(self.call_direction()),
            self.caller_id_number()
                .unwrap_or("-"),
            self.channel_name()
                .unwrap_or("-"),
        )
    }
}

#[derive(Default)]
struct Channel {
    /// `None` is a sighting: a state event or a listing row named the channel
    /// and nothing describing it has arrived.
    data: Option<TrackedChannel>,
    /// The events received since its dump was asked for, `None` when no dump is
    /// due. A dump that never arrives is swept, which starts this over.
    kept: Option<Vec<EslEvent>>,
}

/// A listing in flight.
struct Listing {
    /// The channels tracked when it was asked for. A newer one is not expected
    /// in it.
    known: HashSet<String>,
    /// Events were lost after it was asked for, so it has to be repeated.
    repeat: bool,
}

struct ChannelTracker {
    channels: HashMap<String, Channel>,
    listing: Option<Listing>,
}

impl ChannelTracker {
    fn new() -> Self {
        Self {
            channels: HashMap::new(),
            listing: None,
        }
    }

    /// Every channel key, readable or not. A consumer iterating channels has
    /// this from the moment the listing lands.
    fn uuids(&self) -> impl Iterator<Item = &str> {
        self.channels
            .keys()
            .map(|k| k.as_str())
    }

    /// The channel's data, or `None` while it is still awaiting its dump. A
    /// consumer wanting an attribute of a channel it just saw listed waits for
    /// that dump rather than reading a half-populated one.
    fn get(&self, uuid: &str) -> Option<&TrackedChannel> {
        self.channels
            .get(uuid)?
            .data
            .as_ref()
    }

    fn is_dump_due(&self, uuid: &str) -> bool {
        self.channels
            .get(uuid)
            .is_some_and(|ch| {
                ch.kept
                    .is_some()
            })
    }

    /// Record a UUID with nothing behind it yet.
    fn sight(&mut self, uuid: &str) {
        self.channels
            .entry(uuid.to_string())
            .or_default();
    }

    /// A dump is being asked for: keep events from here on. What was kept for
    /// an earlier request is older than the snapshot to come.
    fn await_dump(&mut self, uuid: &str) {
        self.channels
            .entry(uuid.to_string())
            .or_default()
            .kept = Some(Vec::new());
    }

    /// The dump will not come. A channel with nothing else to read is dropped.
    fn dump_unavailable(&mut self, uuid: &str) {
        match self
            .channels
            .get_mut(uuid)
        {
            Some(ch)
                if ch
                    .data
                    .is_some() =>
            {
                ch.kept = None;
            }
            _ => self.forget(uuid),
        }
    }

    fn forget(&mut self, uuid: &str) {
        self.channels
            .remove(uuid);
    }

    /// Whether to send a listing now. While one is in flight, this only marks it
    /// to be repeated.
    fn begin_listing(&mut self) -> bool {
        if let Some(listing) = &mut self.listing {
            listing.repeat = true;
            return false;
        }
        self.listing = Some(Listing {
            known: self
                .channels
                .keys()
                .cloned()
                .collect(),
            repeat: false,
        });
        true
    }

    fn abandon_listing(&mut self) {
        self.listing = None;
    }

    /// Retire what the listing no longer names and sight what it adds. The
    /// caller asks for a dump of every listed channel, and lists again when this
    /// returns `true`.
    fn apply_listing(&mut self, listed: &[String]) -> bool {
        let Some(listing) = self
            .listing
            .take()
        else {
            return false;
        };
        let live: HashSet<&str> = listed
            .iter()
            .map(String::as_str)
            .collect();
        for uuid in &listing.known {
            // One retired while the listing was in flight is already gone.
            if !live.contains(uuid.as_str())
                && self
                    .channels
                    .contains_key(uuid)
            {
                self.retire(uuid, "UNLISTED");
            }
        }
        for uuid in listed {
            self.sight(uuid);
        }
        listing.repeat
    }

    /// The channel's data, promoting a sighting and creating a key that was
    /// never sighted. Merging rather than replacing: a CHANNEL_CREATE can
    /// arrive after events that already named the channel.
    fn tracked_mut(&mut self, uuid: &str) -> &mut TrackedChannel {
        self.channels
            .entry(uuid.to_string())
            .or_default()
            .data
            .get_or_insert_with(TrackedChannel::new)
    }

    /// Merge into a readable channel. One still awaiting its first dump has
    /// nothing to merge into; the event is among those kept for it.
    fn update_channel(&mut self, uuid: &str, event: &EslEvent) {
        if let Some(ch) = self
            .channels
            .get_mut(uuid)
            .and_then(|ch| {
                ch.data
                    .as_mut()
            })
        {
            ch.update_from_event(event);
        }
    }

    /// Replace the channel's data with a `uuid_dump` result, then apply the
    /// events kept while it was in flight.
    fn apply_dump(&mut self, uuid: &str, result: &BgJobResult<'_>) {
        if !self
            .channels
            .contains_key(uuid)
        {
            // Retired while its dump was in flight.
            return;
        }

        let body = match result.parse_body() {
            Ok(body) => body,
            // A channel that hung up between the listing and its dump answers
            // `-ERR No such channel!`, which is routine, not a fault.
            Err(EslError::CommandFailed { reply_text, .. }) => {
                debug!("uuid_dump {} answered {reply_text}", short_uuid(uuid));
                self.forget(uuid);
                return;
            }
            Err(e) => {
                warn!(
                    "uuid_dump {} carried no result: {}",
                    short_uuid(uuid),
                    e.display_chain()
                );
                self.dump_unavailable(uuid);
                return;
            }
        };

        let event = match parse_channel_dump(body) {
            Ok(event) => event,
            Err(e) => {
                warn!(
                    "uuid_dump {} did not parse: {}",
                    short_uuid(uuid),
                    e.display_chain()
                );
                self.dump_unavailable(uuid);
                return;
            }
        };

        // Values that did not decode as UTF-8 are still merged (lossily); the
        // signal names which keys, so it must not be dropped silently.
        let lossy = event.lossy_values();
        if !lossy.is_empty() {
            warn!("uuid_dump {} decoded lossily: {lossy}", short_uuid(uuid));
        }

        if event.unique_id() != Some(uuid) {
            warn!(
                "uuid_dump {} answered for another channel",
                short_uuid(uuid)
            );
            self.dump_unavailable(uuid);
            return;
        }

        // A dump is a serialized CHANNEL_DATA event, so its keys went through
        // the same normalisation as the live events applied on top of it.
        let mut channel = TrackedChannel::new();
        channel.update_from_event(&event);
        let entry = self
            .channels
            .entry(uuid.to_string())
            .or_default();
        for kept in entry
            .kept
            .take()
            .unwrap_or_default()
        {
            channel.update_from_event(&kept);
        }
        entry.data = Some(channel);
        self.print_channel_event(uuid, EslEventType::ChannelData);
    }

    /// Returns a UUID whose dump the caller should request.
    fn process_event(&mut self, event: &EslEvent) -> Option<String> {
        let event_type = event.event_type()?;
        let uuid = event
            .unique_id()?
            .to_string();

        if event_type == EslEventType::ChannelState && self.retire_if_terminal(event, &uuid) {
            return None;
        }

        // A UUID this connection has never seen named. Where its own
        // CHANNEL_CREATE is still to come, that describes it; otherwise the
        // create is behind us and the listing missed it too -- the core writes
        // that row through a queue, so a channel is live before it is listed --
        // which leaves the dump.
        let mut dump = None;
        if !self
            .channels
            .contains_key(&uuid)
        {
            self.sight(&uuid);
            if !describes_channel(event, event_type) {
                dump = Some(uuid.clone());
            }
        }

        if let Some(kept) = self
            .channels
            .get_mut(&uuid)
            .and_then(|ch| {
                ch.kept
                    .as_mut()
            })
        {
            kept.push(event.clone());
        }

        match event_type {
            EslEventType::ChannelCreate => {
                self.tracked_mut(&uuid)
                    .update_from_event(event);
                self.print_channel_event(&uuid, event_type);
            }
            EslEventType::ChannelUuid => {
                // The session was rehashed under a new key; nothing will ever
                // name the old one again.
                if let Some(old) = event.header_str(OLD_UNIQUE_ID) {
                    self.forget(old);
                }
                self.tracked_mut(&uuid)
                    .update_from_event(event);
                self.print_channel_event(&uuid, event_type);
            }
            EslEventType::ChannelDestroy => {
                // Not the end of life: CHANNEL_STATE(CS_DESTROY) follows it and
                // is the last event the channel ever sends. This one carries the
                // final variable block, so it is merged, not acted on.
                self.update_channel(&uuid, event);
                if let Some(ch) = self.get(&uuid) {
                    info!(
                        "{} {} cause={} name={}",
                        event_type,
                        short_uuid(&uuid),
                        ch.hangup_cause()
                            .map_or("-".into(), |c| c.to_string()),
                        ch.channel_name()
                            .unwrap_or("-"),
                    );
                }
            }
            EslEventType::ChannelHangup | EslEventType::ChannelHangupComplete => {
                self.update_channel(&uuid, event);
                let cause = self
                    .get(&uuid)
                    .and_then(|ch| ch.hangup_cause())
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into());
                info!("{} {} cause={}", event_type, short_uuid(&uuid), cause);
            }
            _ => {
                self.update_channel(&uuid, event);
                self.print_channel_event(&uuid, event_type);
            }
        }
        dump
    }

    /// Whether this state event is the channel's last. `CS_DESTROY` closes the
    /// life: it fires after CHANNEL_DESTROY, so retiring on the earlier one
    /// would drop the events between them.
    fn retire_if_terminal(&mut self, event: &EslEvent, uuid: &str) -> bool {
        let terminal = match event.channel_state() {
            Ok(Some(state)) => state.is_terminal(),
            Ok(None) => false,
            Err(e) => {
                warn!("{} carried an unreadable state: {e}", short_uuid(uuid));
                false
            }
        };
        if terminal {
            self.retire(uuid, EslEventType::ChannelState.as_str());
        }
        terminal
    }

    fn retire(&mut self, uuid: &str, reason: &str) {
        match self
            .channels
            .remove(uuid)
            .map(|ch| ch.data)
        {
            Some(Some(ch)) => info!(
                "{reason:<9} {} retired name={}",
                short_uuid(uuid),
                ch.channel_name()
                    .unwrap_or("-"),
            ),
            Some(None) => info!("{reason:<9} {} retired, never dumped", short_uuid(uuid)),
            None => info!("{reason:<9} {} (untracked)", short_uuid(uuid)),
        }
    }

    /// A channel awaiting its dump prints nothing: the line would be identical
    /// every time and carry no state, and the summary already lists it.
    fn print_channel_event(&self, uuid: &str, event_type: EslEventType) {
        if !self
            .channels
            .contains_key(uuid)
        {
            info!("{:<9} {} (untracked)", event_type, short_uuid(uuid));
        } else if let Some(ch) = self.get(uuid) {
            let (state, call_state, dir, cid, name) = ch.format_fields();
            info!(
                "{:<9} {} state={} callstate={} dir={} cid={} name={}",
                event_type,
                short_uuid(uuid),
                state,
                call_state,
                dir,
                cid,
                name,
            );
        }
    }

    fn print_summary(&self) {
        if self
            .channels
            .is_empty()
        {
            info!("--- No active channels ---");
            return;
        }
        info!(
            "--- {} active channel(s) ---",
            self.channels
                .len()
        );
        println!(
            "{:<36}  {:<14} {:<10} {:<8} {:<16} {:<16} NAME",
            "UUID", "STATE", "CALLSTATE", "DIR", "CID-NUM", "DEST",
        );
        let mut sorted: Vec<&str> = self
            .uuids()
            .collect();
        sorted.sort_unstable();
        for uuid in sorted {
            let Some(ch) = self.get(uuid) else {
                println!("{uuid:<36}  awaiting dump");
                continue;
            };
            let (state, call_state, dir, cid, name) = ch.format_fields();
            let dest = ch
                .destination_number()
                .unwrap_or("-");
            // `write!` into a String cannot fail, so the flags below discard it.
            let mut flags = String::new();
            if ch.call_state() == Ok(Some(CallState::Held)) {
                flags.push_str("[HELD]");
            }
            if ch
                .variable(SofiaVariable::RtpSecureMediaConfirmed)
                .is_some()
            {
                flags.push_str("[SEC]");
            }
            if let Some(other) = ch.header(EventHeader::OtherLegUniqueId) {
                let other = short_uuid(other);
                let _ = write!(flags, "[B:{other}]");
            }
            if let Some(call_id) = ch.variable(SofiaVariable::SipCallId) {
                let call_id = truncate_chars(call_id, 16);
                let _ = write!(flags, "[SIP:{call_id}]");
            }
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" {flags}")
            };
            println!(
                "{uuid:<36}  {state:<14} {call_state:<10} {dir:<8} {cid:<16} {dest:<16} {name}{flags}"
            );
        }
    }
}

/// Whether a failed bgapi means its job will never answer. After any other
/// error, a timeout for one, it may have run and is still tracked.
fn never_ran(error: &EslError) -> bool {
    error
        .command_failure()
        .is_some()
        || matches!(error, EslError::NotConnected)
}

/// Ask for a dump without waiting on it. The result arrives as a BACKGROUND_JOB
/// and is correlated in the event loop via [`BgJobTracker::try_complete`].
async fn request_dump(
    client: &EslClient,
    bg: &mut BgJobTracker<Job>,
    tracker: &mut ChannelTracker,
    uuid: &str,
) {
    tracker.await_dump(uuid);
    // A dump asked for earlier must not land over this one.
    bg.retain(|_, job| !job.is_dump_of(uuid));
    let job = Job::Dump {
        uuid: uuid.to_string(),
        sent: Instant::now(),
    };
    if let Err(e) = bg
        .bgapi(client, &format!("uuid_dump {uuid}"), job)
        .await
    {
        warn!(
            "bgapi uuid_dump {} failed: {}",
            short_uuid(uuid),
            e.display_chain()
        );
        if never_ran(&e) {
            tracker.dump_unavailable(uuid);
        }
    }
}

/// Ask for the live UUIDs, unless a listing is already in flight.
async fn request_listing(
    client: &EslClient,
    bg: &mut BgJobTracker<Job>,
    tracker: &mut ChannelTracker,
) -> EslResult<()> {
    if !tracker.begin_listing() {
        return Ok(());
    }
    let job = Job::Listing {
        sent: Instant::now(),
    };
    let sent = bg
        .bgapi(client, "show channels as json", job)
        .await;
    if sent
        .as_ref()
        .is_err_and(never_ran)
    {
        tracker.abandon_listing();
    }
    sent.map(drop)
}

/// [`request_listing`] from the event loop, which carries on if it fails.
async fn relist(client: &EslClient, bg: &mut BgJobTracker<Job>, tracker: &mut ChannelTracker) {
    if let Err(e) = request_listing(client, bg, tracker).await {
        warn!("listing channels failed: {}", e.display_chain());
    }
}

fn read_listing(result: &BgJobResult<'_>) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    listed_uuids(result.parse_body()?)
}

/// Drop jobs that outlived [`JOB_DEADLINE`] and hand them back to be asked for
/// again -- a tracked job whose BACKGROUND_JOB never arrives is reclaimed here
/// or not at all.
fn sweep_stale_jobs(bg: &mut BgJobTracker<Job>) -> Vec<Job> {
    let mut stale = Vec::new();
    bg.retain(|_, job| {
        if job
            .sent()
            .elapsed()
            < JOB_DEADLINE
        {
            return true;
        }
        stale.push(job.clone());
        false
    });
    stale
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let (client, mut events) = common::connect_from_env().await?;

    client
        .subscribe_events(
            EventFormat::Plain,
            &[
                EslEventType::ChannelCreate,
                EslEventType::ChannelDestroy,
                EslEventType::ChannelState,
                EslEventType::ChannelCallstate,
                EslEventType::ChannelAnswer,
                EslEventType::ChannelHangup,
                EslEventType::ChannelHangupComplete,
                EslEventType::ChannelExecute,
                EslEventType::ChannelExecuteComplete,
                EslEventType::ChannelHold,
                EslEventType::ChannelUnhold,
                EslEventType::ChannelBridge,
                EslEventType::ChannelUnbridge,
                EslEventType::ChannelProgress,
                EslEventType::ChannelProgressMedia,
                EslEventType::ChannelOutgoing,
                EslEventType::ChannelPark,
                EslEventType::ChannelUnpark,
                EslEventType::ChannelApplication,
                EslEventType::ChannelOriginate,
                EslEventType::ChannelUuid,
                EslEventType::CallSecure,
                EslEventType::CallUpdate,
                EslEventType::BackgroundJob,
                EslEventType::Heartbeat,
            ],
        )
        .await?;

    info!("Subscribed to channel events + heartbeat");

    let mut tracker = ChannelTracker::new();
    let mut bg: BgJobTracker<Job> = BgJobTracker::new();

    // Subscribe first, so a channel created while the listing runs arrives as an
    // event rather than being missed by both paths.
    request_listing(&client, &mut bg, &mut tracker).await?;

    info!("Listening for events... Press Ctrl+C to exit");

    while let Some(result) = events
        .recv()
        .await
    {
        let event = match result {
            Ok(event) => event,
            Err(e @ EslError::QueueFull { .. }) => {
                warn!("{e}; listing the channels again");
                relist(&client, &mut bg, &mut tracker).await;
                continue;
            }
            Err(e) => {
                error!("Event error: {}", e.display_chain());
                continue;
            }
        };

        if let Some((job, result)) = bg.try_complete(&event) {
            match job {
                Job::Dump { uuid, .. } => tracker.apply_dump(&uuid, &result),
                Job::Listing { .. } => match read_listing(&result) {
                    Ok(uuids) => {
                        info!("Listed {} channel(s)", uuids.len());
                        let repeat = tracker.apply_listing(&uuids);
                        for uuid in &uuids {
                            request_dump(&client, &mut bg, &mut tracker, uuid).await;
                        }
                        if repeat {
                            relist(&client, &mut bg, &mut tracker).await;
                        }
                    }
                    Err(e) => {
                        error!("listing channels failed: {e}");
                        tracker.abandon_listing();
                    }
                },
            }
            continue;
        }

        if event.is_event_type(EslEventType::Heartbeat) {
            tracker.print_summary();
            for job in sweep_stale_jobs(&mut bg) {
                match job {
                    Job::Dump { uuid, .. } if tracker.is_dump_due(&uuid) => {
                        warn!(
                            "uuid_dump {} never came back, asking again",
                            short_uuid(&uuid)
                        );
                        request_dump(&client, &mut bg, &mut tracker, &uuid).await;
                    }
                    Job::Dump { .. } => {}
                    Job::Listing { .. } => {
                        warn!("the listing never came back, asking again");
                        tracker.abandon_listing();
                        relist(&client, &mut bg, &mut tracker).await;
                    }
                }
            }
            continue;
        }

        if let Some(uuid) = tracker.process_event(&event) {
            request_dump(&client, &mut bg, &mut tracker, &uuid).await;
        }
    }

    info!("Connection closed");
    client
        .disconnect()
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel_event(event_type: EslEventType, uuid: &str, headers: &[(&str, &str)]) -> EslEvent {
        let mut event = EslEvent::with_type(event_type);
        event.set_header(EventHeader::EventName.as_str(), event_type.as_str());
        event.set_header(EventHeader::UniqueId.as_str(), uuid);
        for (name, value) in headers {
            event.set_header(*name, *value);
        }
        event
    }

    fn state(uuid: &str, state: &str) -> EslEvent {
        channel_event(
            EslEventType::ChannelState,
            uuid,
            &[("Channel-State", state)],
        )
    }

    /// Delivers a dump the way the loop receives one: through a tracked job.
    fn apply_dump(tracker: &mut ChannelTracker, uuid: &str, headers: &str) {
        let mut bg = BgJobTracker::new();
        bg.track("job".into(), ());
        let mut event = EslEvent::with_type(EslEventType::BackgroundJob);
        event.set_header(EventHeader::JobUuid.as_str(), "job");
        event.set_body(format!(
            "Event-Name: CHANNEL_DATA\nUnique-ID: {uuid}\n{headers}\n"
        ));
        let ((), result) = bg
            .try_complete(&event)
            .expect("the job is tracked");
        tracker.apply_dump(uuid, &result);
    }

    fn header<'a>(tracker: &'a ChannelTracker, uuid: &str, name: &str) -> Option<&'a str> {
        tracker
            .get(uuid)?
            .header_str(name)
    }

    fn awaiting(uuid: &str) -> ChannelTracker {
        let mut tracker = ChannelTracker::new();
        tracker.sight(uuid);
        tracker.await_dump(uuid);
        tracker
    }

    #[test]
    fn an_event_after_the_dump_updates_it() {
        let mut tracker = awaiting("a");
        apply_dump(&mut tracker, "a", "Channel-State: CS_EXECUTE\n");
        tracker.process_event(&state("a", "CS_PARK"));
        assert_eq!(header(&tracker, "a", "Channel-State"), Some("CS_PARK"));
        assert!(!tracker.is_dump_due("a"));
    }

    #[test]
    fn an_event_before_the_dump_is_applied_on_top_of_it() {
        let mut tracker = awaiting("a");
        tracker.process_event(&state("a", "CS_PARK"));
        assert!(tracker
            .get("a")
            .is_none());
        apply_dump(&mut tracker, "a", "Channel-State: CS_EXECUTE\n");
        assert_eq!(header(&tracker, "a", "Channel-State"), Some("CS_PARK"));
    }

    #[test]
    fn kept_events_apply_in_the_order_received() {
        let mut tracker = awaiting("a");
        tracker.process_event(&state("a", "CS_EXECUTE"));
        tracker.process_event(&channel_event(
            EslEventType::ChannelUnbridge,
            "a",
            &[("Other-Leg-Unique-ID", "b")],
        ));
        tracker.process_event(&state("a", "CS_PARK"));
        apply_dump(
            &mut tracker,
            "a",
            "Channel-State: CS_INIT\nOther-Leg-Unique-ID: b\n",
        );
        assert_eq!(header(&tracker, "a", "Channel-State"), Some("CS_PARK"));
        assert_eq!(header(&tracker, "a", "Other-Leg-Unique-ID"), None);
    }

    #[test]
    fn cs_destroy_retires_a_channel_awaiting_its_dump() {
        let mut tracker = awaiting("a");
        tracker.process_event(&state("a", "CS_DESTROY"));
        apply_dump(&mut tracker, "a", "Channel-State: CS_EXECUTE\n");
        assert_eq!(
            tracker
                .uuids()
                .count(),
            0
        );
    }

    #[test]
    fn a_relisting_retires_sights_and_refreshes() {
        let mut tracker = ChannelTracker::new();
        for uuid in ["stays", "gone"] {
            tracker.process_event(&channel_event(
                EslEventType::ChannelCreate,
                uuid,
                &[("Channel-State", "CS_INIT"), ("Other-Leg-Unique-ID", "x")],
            ));
        }
        assert!(tracker.begin_listing());
        tracker.process_event(&channel_event(EslEventType::ChannelCreate, "newer", &[]));

        let repeat = tracker.apply_listing(&["stays".to_string(), "unseen".to_string()]);

        assert!(!repeat);
        let mut uuids: Vec<&str> = tracker
            .uuids()
            .collect();
        uuids.sort_unstable();
        assert_eq!(uuids, ["newer", "stays", "unseen"]);
        assert!(tracker
            .get("unseen")
            .is_none());

        tracker.await_dump("stays");
        tracker.process_event(&state("stays", "CS_PARK"));
        assert_eq!(header(&tracker, "stays", "Channel-State"), Some("CS_PARK"));
        apply_dump(&mut tracker, "stays", "Channel-State: CS_EXECUTE\n");
        assert_eq!(header(&tracker, "stays", "Channel-State"), Some("CS_PARK"));
        assert_eq!(header(&tracker, "stays", "Other-Leg-Unique-ID"), None);
    }

    #[test]
    fn a_listing_in_flight_is_repeated_once() {
        let mut tracker = ChannelTracker::new();
        assert!(tracker.begin_listing());
        assert!(!tracker.begin_listing());
        assert!(!tracker.begin_listing());
        assert!(tracker.apply_listing(&[]));
        assert!(tracker.begin_listing());
        assert!(!tracker.apply_listing(&[]));
    }
}
