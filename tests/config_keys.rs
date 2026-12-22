//! A config key no type reads: `serde_ignored` sees it on every config type, in JSON and YAML,
//! and the value loads as it does without it. Its path writes `?` for an endpoint's tag and for
//! an optional value.

use std::fmt::Debug;

use freeswitch_esl_tokio::{BridgeDialString, Endpoint, EventSubscription, Originate, Variables};
use serde::de::DeserializeOwned;

fn json<T: DeserializeOwned>(text: &str) -> Result<(T, Vec<String>), serde_json::Error> {
    let mut unread = Vec::new();
    let value =
        serde_ignored::deserialize(&mut serde_json::Deserializer::from_str(text), |path| {
            unread.push(path.to_string())
        })?;
    Ok((value, unread))
}

fn yaml<T: DeserializeOwned>(text: &str) -> Result<(T, Vec<String>), yaml_serde::Error> {
    let mut unread = Vec::new();
    let value = serde_ignored::deserialize(yaml_serde::Deserializer::from_str(text), |path| {
        unread.push(path.to_string())
    })?;
    Ok((value, unread))
}

/// `config` reports `unread` and loads as `known`, the same config without those keys.
fn reports_json<T: DeserializeOwned + PartialEq + Debug>(
    config: &str,
    known: &str,
    unread: &[&str],
) {
    let (value, reported) = json::<T>(config).unwrap_or_else(|e| panic!("{config}: {e}"));
    assert_eq!(reported, unread, "{config}");
    assert_eq!(value, serde_json::from_str(known).unwrap(), "{config}");
}

fn reports_yaml<T: DeserializeOwned + PartialEq + Debug>(
    config: &str,
    known: &str,
    unread: &[&str],
) {
    let (value, reported) = yaml::<T>(config).unwrap_or_else(|e| panic!("{config}: {e}"));
    assert_eq!(reported, unread, "{config}");
    assert_eq!(value, yaml_serde::from_str(known).unwrap(), "{config}");
}

#[test]
fn originate_reports_unread_keys() {
    reports_json::<Originate>(
        r#"{"timeout": 30, "endpoint": {"loopback": {"extension": "9199", "contxt": "test"}},
            "application": {"name": "park", "arg": "x"}, "note": {"a": [1]}}"#,
        r#"{"endpoint": {"loopback": {"extension": "9199"}}, "application": {"name": "park"}}"#,
        &["timeout", "endpoint.?.contxt", "application.arg", "note"],
    );
    reports_yaml::<Originate>(
        "\
timeout: 30
endpoint: !loopback
  extension: '9199'
  contxt: test
inline_applications:
- name: set
  args: a=b
- name: park
  arg: x
note: !tagged x
",
        "\
endpoint: !loopback
  extension: '9199'
inline_applications:
- name: set
  args: a=b
- name: park
",
        &[
            "timeout",
            "endpoint.?.contxt",
            "inline_applications.1.arg",
            "note",
        ],
    );
}

/// The first target key wins, in the order the config writes them, and the others are unread.
#[test]
fn originate_reports_a_second_target() {
    let endpoint = r#""endpoint": {"loopback": {"extension": "9199"}}"#;
    let targets = [
        ("extension", r#""1000""#),
        ("application", r#"{"name": "park"}"#),
        ("inline_applications", r#"[{"name": "park"}]"#),
    ];
    for (first, target) in targets {
        for (second, other) in targets {
            reports_json::<Originate>(
                &format!(r#"{{"{first}": {target}, {endpoint}, "{second}": {other}}}"#),
                &format!(r#"{{{endpoint}, "{first}": {target}}}"#),
                &[second],
            );
        }
    }
}

#[test]
fn every_endpoint_reports_unread_keys() {
    let endpoints = [
        (
            "sofia",
            r#""profile": "internal", "destination": "1000@example.com""#,
        ),
        ("sofia_gateway", r#""gateway": "gw", "destination": "1000""#),
        ("loopback", r#""extension": "9199""#),
        ("user", r#""name": "1000""#),
        (
            "sofia_contact",
            r#""user": "1000", "domain": "example.com""#,
        ),
        (
            "group_call",
            r#""group": "support", "domain": "example.com""#,
        ),
        ("error", r#""cause": "USER_BUSY""#),
        ("portaudio", r#""destination": "auto_answer""#),
        ("pulseaudio", r#""destination": "auto_answer""#),
        ("alsa", r#""destination": "auto_answer""#),
    ];
    for (kind, fields) in endpoints {
        reports_json::<Endpoint>(
            &format!(r#"{{"{kind}": {{"zone": 1, {fields}}}}}"#),
            &format!(r#"{{"{kind}": {{{fields}}}}}"#),
            &["?.zone"],
        );
        reports_yaml::<Endpoint>(
            &format!("!{kind} {{\"zone\": 1, {fields}}}"),
            &format!("!{kind} {{{fields}}}"),
            &["?.zone"],
        );
    }
}

#[test]
fn bridge_dial_string_reports_unread_keys() {
    reports_json::<BridgeDialString>(
        r#"{"groups": [[{"loopback": {"extension": "1", "zone": 1}}]], "timeout": 5}"#,
        r#"{"groups": [[{"loopback": {"extension": "1"}}]]}"#,
        &["groups.0.0.?.zone", "timeout"],
    );
    reports_yaml::<BridgeDialString>(
        "\
variables:
  scope: enterprise
  vars: {k: v}
  sep: '|'
groups:
- - !loopback {extension: '1'}
timeout: 5
",
        "\
variables: {scope: enterprise, vars: {k: v}}
groups:
- - !loopback {extension: '1'}
",
        &["variables.?.sep", "timeout"],
    );
}

#[test]
fn a_scoped_block_reports_what_follows_vars() {
    reports_json::<Variables>(
        r#"{"scope": "channel", "vars": {"k": "v"}, "sep": "|", "note": {"a": 1}}"#,
        r#"{"scope": "channel", "vars": {"k": "v"}}"#,
        &["sep", "note"],
    );
    reports_yaml::<Variables>(
        "vars: {k: v}\nscope: channel\n5: x\nsep: !tagged x\n",
        "scope: channel\nvars: {k: v}\n",
        &["5", "sep"],
    );
    // Ahead of `vars` the key may still be a variable of a flat block.
    reports_json::<Variables>(
        r#"{"sep": 5, "scope": "channel", "vars": {"k": "v"}}"#,
        r#"{"scope": "channel", "vars": {"k": "v"}}"#,
        &[],
    );
    reports_json::<Variables>(
        r#"{"scope": "channel", "sep": "|"}"#,
        r#"{"sep": "|", "scope": "channel"}"#,
        &[],
    );
}

#[test]
fn event_subscription_reports_unread_keys() {
    reports_json::<EventSubscription>(
        r#"{"format": "plain", "event": ["HEARTBEAT"]}"#,
        r#"{"format": "plain"}"#,
        &["event"],
    );
    reports_yaml::<EventSubscription>(
        "format: plain\nevents: [HEARTBEAT]\nsubclasses: [a]\n",
        "format: plain\nevents: [HEARTBEAT]\n",
        &["subclasses"],
    );
}

#[test]
fn events_raw_reads_as_raw_events() {
    reports_yaml::<EventSubscription>(
        "format: plain\nevents_raw: [NEW_EVENT]\n",
        "format: plain\nraw_events: [NEW_EVENT]\n",
        &[],
    );
    let loaded: EventSubscription =
        serde_json::from_str(r#"{"format": "plain", "events_raw": ["NEW_EVENT"]}"#).unwrap();
    assert_eq!(loaded.events_raw(), ["NEW_EVENT"]);
}

/// What a block and an originate read, beside what they refuse: YAML's bare `5` and `true` stay
/// what they are, and `vars` alone tells a scoped block from a flat one.
#[test]
fn config_values_keep_their_type() {
    let flat = |text: &str| {
        yaml_serde::from_str::<Variables>(text)
            .map(|vars| {
                vars.iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .map_err(|e| e.to_string())
    };
    for (text, want) in [
        ("{k: v, j: '5'}", "k=v,j=5"),
        ("{scope: channel, note: x}", "scope=channel,note=x"),
        ("{scope: channel, vars: text}", "scope=channel,vars=text"),
        ("{k: v, separator: '|'}", "k=v,separator=|"),
    ] {
        assert_eq!(flat(text).as_deref(), Ok(want), "{text}");
    }
    for text in [
        "{k: 5}",
        "{k: true}",
        "{k: ~}",
        "{k: {a: b}}",
        "{5: v}",
        "text",
        "[a]",
        "{vars: {k: v}}",
        "{scope: bogus, vars: {k: v}}",
        "{scope: channel, vars: {k: 5}}",
        "{scope: channel, vars: ~}",
        "{scope: channel, vars: {k: v}, separator: '::'}",
        "{scope: channel, vars: {k: v}, separator: 5}",
        "{scope: channel, vars: {k: v}, scope: default}",
        "{vars: {k: v}, scope: channel, vars: text}",
    ] {
        assert!(flat(text).is_err(), "{text}: {:?}", flat(text));
    }
    let block = |text: &str| yaml_serde::from_str::<Variables>(text).unwrap();
    assert_eq!(
        block("{scope: channel, vars: {k: v}, separator: ~}").separator(),
        None
    );
    assert_eq!(
        block("{separator: '|', vars: {k: v}, scope: default}").separator(),
        Some('|')
    );

    let target = |text: &str| {
        yaml_serde::from_str::<Originate>(&format!(
            "endpoint: !loopback {{extension: '9199'}}\n{text}\n"
        ))
    };
    for text in [
        "extension: '1000'",
        "extension: abc",
        "application: {name: park, args: ~}",
        "application: [park, x]",
        "extension: abc\ncontext: 5",
        "extension: abc\ncontext: ~",
    ] {
        assert!(target(text).is_ok(), "{text}: {:?}", target(text));
    }
    for text in [
        "",
        "extension: 1000",
        "application: {name: park, args: 5}",
        "application: {args: x}",
        "application: park",
        "application: [park, x, y]",
        "inline_applications: []",
        "inline_applications: {name: park}",
        "extension: abc\ncontext: a\ncontext: b",
        "extension: abc\ntimeout_secs: '30'",
    ] {
        assert!(target(text).is_err(), "{text}: {:?}", target(text));
    }
}
