//! Every argument a command builder checks, against what the switch's C reads off its line.

use std::fmt::Display;

use freeswitch_c_oracle::{against_the_c, ApiCommand, Oracle};
use proptest::prelude::*;

use crate::commands::{
    ConferenceDtmf, ConferenceHold, ConferenceMute, HoldAction, MuteAction, UuidDeflect,
    UuidGetVar, UuidSetVar,
};
use crate::test_text::{opens_with_a_non_ascii_head, text};

const UUID: &str = "11111111-1111-1111-1111-111111111111";

/// What `command` reads as `piece` of `line`, the last where it reads several.
fn read(c: Oracle, command: ApiCommand, piece: &str, line: &str) -> Option<Vec<u8>> {
    c.api_pieces(command, line.as_bytes())
        .into_iter()
        .rfind(|(name, _)| name == piece)
        .and_then(|(_, value)| value)
}

/// A builder takes `value` exactly when the switch reads it back: `piece` of the command's line,
/// written as `line` writes it.
fn agrees<T: Display, E>(
    built: Result<T, E>,
    value: &str,
    line: &str,
    read: Option<Vec<u8>>,
) -> Result<(), TestCaseError> {
    if let Ok(command) = &built {
        let command = command.to_string();
        prop_assert_eq!(
            command
                .split_once(' ')
                .map(|(_, line)| line),
            Some(line)
        );
    }
    // A command stopping on an empty argument reads it as none.
    let read_back = !value.is_empty() && read.as_deref() == Some(value.as_bytes());
    prop_assert_eq!(built.is_ok(), read_back, "{:?} reads {:?}", line, read);
    Ok(())
}

/// Text, and text whose edges hold the whitespace `switch_api_execute` strips.
fn argument() -> impl Strategy<Value = String> {
    let edge = || proptest::sample::select(&["", "", "", "\t", "\u{b}", " "][..]);
    (edge(), text(), edge()).prop_map(|(lead, text, trail)| format!("{lead}{text}{trail}"))
}

#[test]
fn a_channel_command_takes_what_the_switch_reads_back() {
    against_the_c(
        file!(),
        "a_channel_command_takes_what_the_switch_reads_back",
        argument(),
        |c, value| {
            let line = format!("{UUID} {value}");
            agrees(
                UuidGetVar::new(UUID, &value),
                &value,
                &line,
                read(c, ApiCommand::UuidGetvar, "lookup", &line),
            )?;
            agrees(
                UuidDeflect::new(UUID, &value),
                &value,
                &line,
                read(c, ApiCommand::UuidDeflect, "uri", &line),
            )?;
            let line = format!("{UUID} {value} 'x y'");
            let held = read(c, ApiCommand::UuidSetvar, "value", &line) == Some(b"x y".to_vec());
            agrees(
                UuidSetVar::new(UUID, &value, "x y"),
                &value,
                &line,
                read(c, ApiCommand::UuidSetvar, "name", &line).filter(|_| held),
            )
        },
    );
}

#[test]
fn a_conference_command_takes_what_the_switch_reads_back() {
    against_the_c(
        file!(),
        "a_conference_command_takes_what_the_switch_reads_back",
        argument(),
        |c, value| {
            let argv = |line: &str, at: usize, count: usize| {
                let argv = c.api_pieces(ApiCommand::Conference, line.as_bytes());
                argv.get(at)
                    .filter(|_| argv.len() == count)
                    .and_then(|(_, value)| value.clone())
            };
            // The port takes no head naming a non-ASCII separator, so its answer is a refusal.
            if !opens_with_a_non_ascii_head(&format!("{value} mute 5")) {
                let line = format!("{value} mute 5");
                agrees(
                    ConferenceMute::new(&value, MuteAction::Mute, "5"),
                    &value,
                    &line,
                    argv(&line, 0, 3),
                )?;
            }
            prop_assert_eq!(
                ConferenceMute::new(&value, MuteAction::Mute, "5").is_ok(),
                ConferenceDtmf::new(&value, "5", "1").is_ok()
            );
            prop_assert_eq!(
                ConferenceMute::new(&value, MuteAction::Mute, "5").is_ok(),
                ConferenceHold::new(&value, HoldAction::Hold, "5").is_ok()
            );
            let line = format!("room hold 5 {value}");
            agrees(
                ConferenceHold::new("room", HoldAction::Hold, "5")
                    .unwrap()
                    .with_stream(&value),
                &value,
                &line,
                argv(&line, 3, 4),
            )
        },
    );
}
