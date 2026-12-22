//! `inline_dialplan_hunt`'s split against the switch's own C on every built tree.

use freeswitch_c_oracle::{against_the_c, Action, InlineApplication, Oracle};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::sample::select;

use crate::commands::originate::{DialplanType, OriginateError, OriginateTarget};
use crate::commands::BlockParse;
use crate::commands::{Application, Endpoint, LoopbackEndpoint, Originate};
use crate::switch_passes::api_argument::originate_quote;
use crate::switch_passes::inline_hunt::{check_inline_delimiter, render_inline};
use crate::switch_passes::originate_function::c_oracle::{drops_the_application, APP_NAMES};
use crate::switch_passes::originate_function::parse_originate_target;
use crate::test_text::text;

/// An inline target parses to the applications the switch's hunt adds, an empty data read as none,
/// or is refused for a separator the hunt's split breaks on.
#[test]
fn inline_targets_parse_as_the_c_hunt_reads_them() {
    let piece = prop_oneof![
        3 => text(),
        1 => select(&["m:|:", "m:;:", "m:,:", "m:::", "m: :", "m:\\:", "m:'", ":", ",", "set:", "park"][..])
            .prop_map(str::to_owned),
    ];
    against_the_c(
        file!(),
        "inline_targets_parse_as_the_c_hunt_reads_them",
        vec(piece, 0..5).prop_map(|pieces| pieces.concat()),
        |c, target| {
            if target.starts_with('&') {
                return Ok(());
            }
            match parse_originate_target(&target, Some(&DialplanType::INLINE)) {
                Ok(OriginateTarget::InlineApplications(apps)) => {
                    let parsed: Vec<InlineApplication> = apps
                        .iter()
                        .filter(|app| {
                            !app.args()
                                .is_some_and(drops_the_application)
                        })
                        .map(|app| {
                            (
                                app.name()
                                    .as_bytes()
                                    .to_vec(),
                                app.args()
                                    .map(|args| {
                                        args.as_bytes()
                                            .to_vec()
                                    }),
                            )
                        })
                        .collect();
                    let switch: Vec<InlineApplication> = c_hunt(c, target.as_bytes())
                        .into_iter()
                        .map(|(name, data)| (name, data.filter(|data| !data.is_empty())))
                        .collect();
                    prop_assert_eq!(parsed, switch, "{:?}", target);
                }
                Err(OriginateError::InvalidInlineDelimiter(_)) => {}
                other => {
                    return Err(TestCaseError::fail(format!(
                        "{target:?} parses as {other:?}"
                    )));
                }
            }
            Ok(())
        },
    );
}

/// An action list's applications as the switch's hunt adds them, each data `None` without a `:`,
/// empty where it returns no extension.
fn c_hunt(c: Oracle, list: &[u8]) -> Vec<InlineApplication> {
    c.inline_dialplan_hunt(list)
        .unwrap_or_default()
}

/// An action list an inline originate may or may not hold: any names and arguments, or about as
/// many actions as the hunt keeps.
fn action_list() -> impl Strategy<Value = Vec<(String, Option<String>)>> {
    let name = prop_oneof![
        4 => select(APP_NAMES).prop_map(str::to_owned),
        1 => text(),
        1 => select(&["", "m", "&park", "&", "^^;park", "^^", "^^;", " park", "a:b", "undef"][..])
            .prop_map(str::to_owned),
    ];
    let argument = prop_oneof![
        3 => text(),
        1 => select(&["a\\'b", "\\'", "\\ '", ";:x", "é:x", ":", ""][..]).prop_map(str::to_owned),
    ];
    prop_oneof![
        8 => vec((name, option::of(argument)), 1..4),
        1 => (126usize..131).prop_map(|count| vec![("park".to_owned(), None); count]),
    ]
}

/// `Originate` takes an action list exactly when the switch runs each action as built.
#[test]
fn an_inline_list_builds_exactly_when_the_c_hunt_runs_it() {
    against_the_c(
        file!(),
        "an_inline_list_builds_exactly_when_the_c_hunt_runs_it",
        (action_list(), select(&[',', ';', '|'][..])),
        |c, (apps, delimiter)| {
            check_inline_delimiter(delimiter).unwrap();
            let built: Vec<Application> = apps
                .iter()
                .map(|(name, args)| Application::new(name, args.clone()))
                .collect();
            let mut target = render_inline(&built, delimiter);
            if delimiter != ',' {
                target = format!("m:{delimiter}:{target}");
            }
            let action = c
                .api_originate(format!("null/x {} inline", originate_quote(&target)).as_bytes())
                .originated
                .and_then(|originated| originated.action);
            let ran = match action {
                Some(Action::Transfer { extension, .. }) => c_hunt(c, &extension),
                _ => Vec::new(),
            };
            let want: Vec<InlineApplication> = apps
                .into_iter()
                .map(|(name, args)| (name.into_bytes(), args.map(String::into_bytes)))
                .collect();
            let endpoint = Endpoint::Loopback(LoopbackEndpoint::new("9199").unwrap());
            let originate = Originate::inline_with_delimiter(endpoint, built, delimiter);
            // An empty name runs nothing, though the hunt adds it.
            let runs = ran == want
                && want
                    .iter()
                    .all(|(name, _)| !name.is_empty());
            prop_assert_eq!(
                originate.is_ok(),
                runs,
                "{:?} builds {:?}, and the switch runs {:?}",
                target,
                originate.err(),
                ran
            );
            Ok(())
        },
    );
}

/// Every separator `inline_with_delimiter` accepts delivers each action as built through
/// `originate_function` and the inline hunt, on blanks and after `^^~`.
#[test]
fn inline_actions_arrive_through_the_c_hunt() {
    let argument = prop_oneof![
        3 => text(),
        1 => select(&["a\nb", "x\ry", "n\tt"][..]).prop_map(str::to_owned),
    ];
    against_the_c(
        file!(),
        "inline_actions_arrive_through_the_c_hunt",
        (
            (0u8..0x80).prop_map(char::from),
            vec((select(APP_NAMES), option::of(argument)), 1..3),
            any::<bool>(),
        ),
        |c, (delimiter, apps, separated)| {
            let endpoint = Endpoint::Loopback(
                LoopbackEndpoint::new("9199")
                    .unwrap()
                    .with_context("test")
                    .unwrap(),
            );
            let built = apps
                .iter()
                .map(|(name, args)| Application::new(*name, args.clone()));
            let Ok(mut originate) = Originate::inline_with_delimiter(endpoint, built, delimiter)
            else {
                return Ok(());
            };
            if separated {
                originate = originate
                    .with_argv_separator('~')
                    .expect("a usable argv separator");
            }
            let line = originate.render(BlockParse::MEASURED);
            let api = c.api_originate(
                line.strip_prefix("originate ")
                    .unwrap_or(&line)
                    .as_bytes(),
            );
            let action = api
                .originated
                .and_then(|originated| originated.action);
            let Some(Action::Transfer {
                extension,
                dialplan,
                ..
            }) = action
            else {
                return Err(TestCaseError::fail(format!(
                    "{line:?} transfers nothing: {action:?}"
                )));
            };
            prop_assert_eq!(&dialplan[..], b"inline", "{:?}", line);
            let want: Vec<InlineApplication> = apps
                .iter()
                .map(|(name, args)| {
                    (
                        name.as_bytes()
                            .to_vec(),
                        args.clone()
                            .map(String::into_bytes),
                    )
                })
                .collect();
            prop_assert_eq!(c_hunt(c, &extension), want, "{:?}", line);
            Ok(())
        },
    );
}
