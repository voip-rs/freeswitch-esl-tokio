//! Drive a loopback pair through a *bowout*: mod_loopback notices that both
//! of its legs are bridged to real endpoints, splices those two endpoints
//! together with `uuid_bridge`, and removes itself from the audio path.
//!
//! Before:  null/nearend = loopback-a : loopback-b = null/farend
//! After:   null/nearend = null/farend
//!
//! Bowout needs all of: both loopback legs bridged to a non-loopback channel,
//! both answered, and neither leg setting `loopback_bowout=false`. The B leg
//! gets its bridge from the `app=bridge:null/farend` destination form; the A
//! leg gets its own from the `&bridge(null/nearend)` originate target.
//!
//! Every channel the call put up is hung up on exit, whether or not it bowed out.
//!
//! Usage: FREESWITCH_VERSION=1.10.12 cargo run --example originate_loopback_bowout
//!   Configure via ESL_HOST, ESL_PORT, ESL_PASSWORD env vars; FREESWITCH_VERSION
//!   (or ESL_BLOCK_PARSE for a dev build) is the parser revision rendered for.

#[path = "common/block_parse.rs"]
mod block_parse;
mod common;
#[path = "common/hang_up.rs"]
mod hang_up;

// Loopback types live in the variables module, not at the crate root.
use freeswitch_esl_tokio::variables::{LoopbackChannelName, LoopbackVariable};
use freeswitch_esl_tokio::{
    EslEvent, EslEventStream, EslEventType, EventFormat, EventHeader, HeaderLookup, Originate,
};
use hang_up::hang_up;
use std::collections::BTreeSet;
use std::time::Duration;

const BOWOUT_YAML: &str = include_str!("originate_loopback_bowout.yaml");

/// The pair bows out within milliseconds of the bridge, so this bounds a run
/// where it never happened rather than one where it is still coming.
const BOWOUT_DEADLINE: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Escaping depends on the switch's parser revision, which the crate never
    // asks the switch for, so the version is stated in the environment.
    let block_parse = block_parse::block_parse_from_env()?;
    let originate: Originate = yaml_serde::from_str(BOWOUT_YAML)?;

    println!("=== YAML -> Originate ===");
    let line = originate.render(block_parse);
    println!("{line}\n");

    let (client, mut events) = common::connect_from_env().await?;

    // Subscribe before originating: the pair can bow out within milliseconds
    // of the A leg's bridge starting, and those hangups are the evidence.
    client
        .subscribe_events(
            EventFormat::Plain,
            &[
                EslEventType::ChannelBridge,
                EslEventType::ChannelHangupComplete,
            ],
        )
        .await?;

    let resp = client
        .api(&line)
        .await?;
    let a_leg = resp
        .api_result()?
        .to_string();
    println!("A leg (loopback): {}\n", a_leg);

    // The A leg takes the pair down until it bows out, and is gone after that:
    // the real channels, learned from the events, then carry the call.
    let mut channels = BTreeSet::from([a_leg.clone()]);
    let watched = watch_bowout(&mut events, &a_leg, &mut channels).await;
    for uuid in &channels {
        hang_up(&client, uuid).await;
    }

    client
        .disconnect()
        .await?;
    watched
}

/// Follows the pair until it has bowed out, adding the real channels to `channels`.
async fn watch_bowout(
    events: &mut EslEventStream,
    a_leg: &str,
    channels: &mut BTreeSet<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Waiting for bowout ===");
    // Two loopback hangups carrying loopback_hangup_cause=bridge, plus the
    // uuid_bridge that joins the two surviving real channels.
    let mut resigned = Vec::new();
    // Bridges between real channels, other calls' included.
    let mut bridges = Vec::new();
    let mut spliced = None;

    // Distinguished from each other so a failure below names what actually
    // happened: reporting "bowout did not happen" for a dropped connection
    // sends the reader after the wrong thing.
    let mut gave_up = None;
    let deadline = tokio::time::Instant::now() + BOWOUT_DEADLINE;
    while resigned.len() < 2 || spliced.is_none() {
        let evt = match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(Ok(evt))) => evt,
            // The session is still up: a dropped or unreadable event, a late reply.
            Ok(Some(Err(e))) if !e.is_connection_error() => {
                eprintln!("event error: {}", e.display_chain());
                continue;
            }
            Ok(Some(Err(e))) => {
                gave_up = Some(format!("event stream error: {}", e.display_chain()));
                break;
            }
            Ok(None) => {
                gave_up = Some("event stream closed".to_string());
                break;
            }
            Err(_) => {
                gave_up = Some(format!("nothing more arrived within {BOWOUT_DEADLINE:?}"));
                break;
            }
        };
        match evt.event_type() {
            Some(EslEventType::ChannelHangupComplete) => {
                // Some means the leg resigned and its call lives on elsewhere;
                // None is a real teardown. Never test the cause value to decide
                // that -- mod_loopback writes a different token depending on
                // which path resigned, so matching one silently misses the
                // other. Presence is the signal.
                let Some(resignation) = evt.loopback_resignation() else {
                    continue;
                };
                // The marker alone does not say the emitting channel is the one
                // that resigned: it gets copied onto whatever real channel
                // continues the call. Only the channel's own name answers that,
                // and never Caller-Channel-Name, which reports the leg's.
                let Some(name) = evt.channel_name() else {
                    continue;
                };
                let Some(leg) = LoopbackChannelName::parse(name) else {
                    continue;
                };
                // The switch is shared, and other calls' pairs bow out too.
                if !is_our_leg(&evt, a_leg) {
                    continue;
                }
                println!(
                    "resigned {:<20} (leg {}) -> real channel {}",
                    name,
                    leg.leg(),
                    resignation
                        .other_uuid()
                        .unwrap_or("?")
                );
                channels.extend(
                    resignation
                        .other_uuid()
                        .map(str::to_string),
                );
                resigned.push(name.to_string());
            }
            Some(EslEventType::ChannelBridge) => {
                // Three bridges happen here: loopback-a=null/nearend,
                // loopback-b=null/farend, and finally the bowout's
                // uuid_bridge. Only the last one has a real channel on
                // both sides.
                let (Some(this), Some(other), Some(a), Some(b)) = (
                    evt.channel_name(),
                    evt.header(EventHeader::OtherLegChannelName),
                    evt.unique_id(),
                    evt.header(EventHeader::OtherLegUniqueId),
                ) else {
                    continue;
                };
                if LoopbackChannelName::parse(this).is_some() {
                    // Named here already, so a bowout that fails leaves nothing up.
                    if is_our_leg(&evt, a_leg) {
                        channels.insert(b.to_string());
                    }
                } else if LoopbackChannelName::parse(other).is_none() {
                    bridges.push((a.to_string(), b.to_string(), format!("{this} = {other}")));
                }
            }
            _ => {}
        }
        spliced = bridges
            .iter()
            .find(|(a, b, _)| channels.contains(a) && channels.contains(b))
            .cloned();
    }

    if let Some(reason) = gave_up {
        return Err(format!(
            "stopped watching before the bowout completed ({reason}); \
             saw {} of 2 resignations and {} bridge",
            resigned.len(),
            if spliced.is_some() { "the" } else { "no" }
        )
        .into());
    }
    let Some((near, far, names)) = spliced else {
        return Err("no uuid_bridge between the real legs -- bowout did not happen".into());
    };

    println!("bridged  {names}");
    println!("\n=== After bowout ===");
    println!(
        "the loopback pair is gone; {} talks straight to {}",
        near, far
    );
    Ok(())
}

/// Whether the event is one of the two loopback legs this run originated.
fn is_our_leg(event: &EslEvent, a_leg: &str) -> bool {
    event.unique_id() == Some(a_leg)
        || event.variable(LoopbackVariable::OtherLoopbackLegUuid) == Some(a_leg)
}
