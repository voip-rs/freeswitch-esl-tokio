//! The commands `resubscribe_from` sends for a change of subscription, and in
//! which order.

mod mock_server;

use freeswitch_esl_tokio::{
    EslError, EslEventType, EslResult, EventFormat, EventSubscription, DEFAULT_ESL_PASSWORD,
};
use mock_server::setup_connected_pair;

fn sub() -> EventSubscription {
    EventSubscription::new(EventFormat::Plain)
}

fn raw(names: &[&str]) -> EventSubscription {
    sub()
        .with_events_raw(
            names
                .iter()
                .copied(),
        )
        .unwrap()
}

fn subclasses(names: &[&str]) -> EventSubscription {
    sub()
        .with_custom_subclasses(
            names
                .iter()
                .copied(),
        )
        .unwrap()
}

fn filters(pairs: &[(&str, &str)]) -> EventSubscription {
    pairs
        .iter()
        .fold(sub(), |sub, (header, value)| {
            sub.with_filter_raw(*header, *value)
                .unwrap()
        })
}

/// Every command one transition sends, with `reply` answering each.
async fn transition_with(
    old: &EventSubscription,
    new: &EventSubscription,
    reply: impl Fn(&str) -> &'static str,
) -> (Vec<String>, EslResult<()>) {
    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    let mut sent = Vec::new();
    let transition = client.resubscribe_from(old, new);
    tokio::pin!(transition);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut transition => break result,
            command = mock.read_command() => {
                let command = command.unwrap();
                let command = command.trim_end().to_string();
                mock.reply_raw_text(reply(&command)).await.unwrap();
                sent.push(command);
            }
        }
    };
    (sent, result)
}

async fn transition(old: &EventSubscription, new: &EventSubscription) -> Vec<String> {
    let (sent, result) = transition_with(old, new, |_| "+OK").await;
    result.unwrap();
    sent
}

fn nixed(sent: &[String]) -> Vec<&str> {
    sent.iter()
        .filter_map(|command| command.strip_prefix("nixevent "))
        .flat_map(|list| list.split(' '))
        .collect()
}

/// `nixevent ALL` clears every type, the wanted ones included.
#[tokio::test]
async fn leaving_all_removes_every_other_type_and_never_all() {
    let old = EventSubscription::all(EventFormat::Plain);
    let new = subclasses(&["sofia::register"])
        .with_event(EslEventType::ChannelCreate)
        .with_event_raw("heartbeat")
        .unwrap();
    let sent = transition(&old, &new).await;
    assert_eq!(
        sent[0],
        "event plain CHANNEL_CREATE heartbeat CUSTOM sofia::register"
    );
    let nixed = nixed(&sent);
    for kept in [
        "ALL",
        "CUSTOM",
        "CHANNEL_CREATE",
        "HEARTBEAT",
        "sofia::register",
    ] {
        assert!(!nixed.contains(&kept), "{kept} removed: {nixed:?}");
    }
    for gone in ["CHANNEL_DESTROY", "BACKGROUND_JOB", "START_RECORDING"] {
        assert!(nixed.contains(&gone), "{gone} kept: {nixed:?}");
    }
}

/// Names and subclasses held beside `ALL` go too when the new one drops them.
#[tokio::test]
async fn leaving_all_removes_the_raw_names_and_subclasses_beside_it() {
    let old = raw(&["all", "FUTURE_A", "FUTURE_B"])
        .with_custom_subclasses(["a::one", "a::two"])
        .unwrap();
    let new = raw(&["FUTURE_B"])
        .with_custom_subclass("a::two")
        .unwrap();
    let sent = transition(&old, &new).await;
    let nixed = nixed(&sent);
    assert!(nixed.contains(&"HEARTBEAT"), "{nixed:?}");
    assert!(nixed.contains(&"FUTURE_A"), "{nixed:?}");
    assert!(!nixed.contains(&"FUTURE_B"), "{nixed:?}");
    assert!(nixed.ends_with(&["CUSTOM", "a::one"]), "{nixed:?}");
    assert!(!nixed.contains(&"all"), "{nixed:?}");
}

#[tokio::test]
async fn entering_all_removes_nothing() {
    let old = subclasses(&["sofia::register"])
        .with_event(EslEventType::Heartbeat)
        .with_event_raw("FUTURE_EVENT")
        .unwrap();
    for new in [
        EventSubscription::all(EventFormat::Plain),
        raw(&["All"]),
        raw(&["SWITCH_EVENT_ALL"]),
    ] {
        assert_eq!(nixed(&transition(&old, &new).await), [] as [&str; 0]);
    }
}

/// The switch matches a type in any case, with or without its C prefix, so a
/// type that only changes spelling is still wanted.
#[tokio::test]
async fn a_type_that_changes_spelling_is_kept() {
    let typed = sub().with_event(EslEventType::Heartbeat);
    for spelling in [
        "HEARTBEAT",
        "heartbeat",
        "SWITCH_EVENT_HEARTBEAT",
        "switch_event_heartbeat",
    ] {
        let spelled = raw(&[spelling]);
        for (old, new) in [(&typed, &spelled), (&spelled, &typed)] {
            assert_eq!(
                nixed(&transition(old, new).await),
                [] as [&str; 0],
                "{old:?} to {new:?}"
            );
        }
    }
}

#[tokio::test]
async fn removals_are_what_the_old_list_had_alone() {
    let cases: [(EventSubscription, EventSubscription, &[&str]); 5] = [
        (
            sub().with_events([EslEventType::Heartbeat, EslEventType::ChannelCreate]),
            sub().with_event(EslEventType::ChannelCreate),
            &["HEARTBEAT"],
        ),
        (
            raw(&["heartbeat"]).with_event(EslEventType::Heartbeat),
            sub().with_event(EslEventType::ChannelCreate),
            &["HEARTBEAT"],
        ),
        (
            subclasses(&["a::one", "a::two"]),
            subclasses(&["a::two"]),
            &["CUSTOM", "a::one"],
        ),
        // The subclass hash is keyed by the exact spelling.
        (
            subclasses(&["a::one"]),
            subclasses(&["A::One"]),
            &["CUSTOM", "a::one"],
        ),
        (
            subclasses(&["a::one"]).with_event(EslEventType::Heartbeat),
            sub(),
            &["HEARTBEAT", "CUSTOM", "a::one"],
        ),
    ];
    for (old, new, want) in cases {
        assert_eq!(
            nixed(&transition(&old, &new).await),
            want,
            "{old:?} to {new:?}"
        );
    }
}

/// Clearing every filter before adding the new ones back drops, in between,
/// the events only a later filter lets through.
#[tokio::test]
async fn filters_are_added_before_the_stale_ones_go() {
    let old = filters(&[
        ("Unique-ID", "gone"),
        ("Unique-ID", "kept"),
        ("Call-Direction", "inbound"),
    ]);
    let new = filters(&[
        ("Unique-ID", "added"),
        ("unique-id", "kept"),
        ("Call-Direction", "INBOUND"),
    ]);
    assert_eq!(
        transition(&old, &new).await,
        [
            "filter Unique-ID added",
            "filter Call-Direction INBOUND",
            "filter delete Unique-ID gone",
            "filter delete Call-Direction inbound",
        ]
    );
}

/// With no filter left the switch delivers everything, so one deleted ahead of
/// another would narrow the stream until the last is gone.
#[tokio::test]
async fn dropping_every_filter_is_one_command() {
    let old = filters(&[("Unique-ID", "a"), ("Unique-ID", "b")]);
    assert_eq!(transition(&old, &sub()).await, ["filter delete all"]);
}

#[tokio::test]
async fn an_unchanged_subscription_only_resends_its_events() {
    let same = filters(&[("Unique-ID", "a")]).with_event(EslEventType::Heartbeat);
    assert_eq!(transition(&same, &same).await, ["event plain HEARTBEAT"]);
}

/// A switch that knows none of the names never subscribed them either.
#[tokio::test]
async fn a_removal_naming_only_unknown_types_is_not_a_failure() {
    let old = sub().with_events([EslEventType::StartRecording, EslEventType::Heartbeat]);
    let new = sub().with_event(EslEventType::Heartbeat);
    let answer = |removal: &'static str| {
        move |command: &str| {
            if command.starts_with("nixevent") {
                removal
            } else {
                "+OK"
            }
        }
    };
    let (sent, result) = transition_with(&old, &new, answer("-ERR no keywords supplied")).await;
    assert_eq!(nixed(&sent), ["START_RECORDING"]);
    result.unwrap();

    let (_, result) = transition_with(&old, &new, answer("-ERR permission denied")).await;
    assert!(
        matches!(result, Err(EslError::CommandFailed { .. })),
        "{result:?}"
    );
}
