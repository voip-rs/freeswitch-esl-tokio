//! The check a builder runs on an argument the switch reads off a command's line.
//!
//! `switch_api_execute` strips whitespace from both edges of an API command's line, and most
//! commands then split it on blanks, honouring `'` quotes and `\` escapes. Only an argument
//! opening its line can carry a `^^X` delimiter head.
//!
//! The `transfer` dialplan application and the `uuid_transfer` API also read a leading token as
//! the leg to transfer, and differ in that token. The application takes `-bleg` or `-both` in any
//! case as its first argument; `uuid_transfer` takes any destination opening `-`, then skips the
//! `-`.

use std::fmt;

use crate::switch_passes::api_argument::STRIPPED_WHITESPACE;
use crate::switch_passes::separate::{argument_head, separate, Head};
use crate::switch_passes::{trace, untrace};

#[cfg(all(test, freeswitch_oracle))]
mod c_oracle;

/// Which argument of a command a [`CommandArgumentError`] refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandField {
    /// The extension a transfer goes to.
    Extension,
    /// The dialplan of a transfer.
    Dialplan,
    /// The context of a transfer.
    Context,
    /// The URI of `uuid_deflect`.
    Uri,
    /// The name a `conference` command opens with.
    Conference,
    /// The stream a held conference member hears.
    Stream,
}

impl fmt::Display for CommandField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Extension => "transfer extension",
            Self::Dialplan => "transfer dialplan",
            Self::Context => "transfer context",
            Self::Uri => "deflect URI",
            Self::Conference => "conference name",
            Self::Stream => "hold stream",
        })
    }
}

/// A command argument the switch would read as something else.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandArgumentError {
    /// The switch strips the edges of a command's line and splits it on blanks, honouring `'`
    /// quotes and `\` escapes, and this field would not come back as itself.
    #[non_exhaustive]
    Unsplittable {
        /// Which field.
        field: CommandField,
        /// The field as given.
        value: String,
    },
    /// An extension the switch reads as the leg to transfer: `-bleg` or `-both` in any case for
    /// the `transfer` application, any leading `-` for `uuid_transfer`.
    #[non_exhaustive]
    LegSelector {
        /// The extension as given.
        extension: String,
    },
}

impl fmt::Display for CommandArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsplittable { field, value } => write!(
                f,
                "the {field} ({} bytes) does not survive the switch's argument split",
                value.len()
            ),
            Self::LegSelector { .. } => {
                f.write_str("the transfer extension is read as a leg selector")
            }
        }
    }
}

impl std::error::Error for CommandArgumentError {}

/// Refuse `value` as `field` unless it `survives` its command's line.
pub(crate) fn check_field(
    field: CommandField,
    value: &str,
    survives: bool,
) -> Result<(), CommandArgumentError> {
    match survives {
        true => Ok(()),
        false => Err(CommandArgumentError::Unsplittable {
            field,
            value: value.to_string(),
        }),
    }
}

/// Refuse `transfer` application arguments, in order, that the switch would read as something
/// else.
pub fn check_transfer_arguments(
    fields: &[(CommandField, &str)],
) -> Result<(), CommandArgumentError> {
    check_fields(fields, TransferLine::Application)
}

/// Which command line the fields follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferLine {
    /// The `transfer` application's argument, which the extension opens.
    Application,
    /// `uuid_transfer`'s argument, after the channel UUID.
    UuidTransfer,
}

/// First arguments the `transfer` application reads as the leg to transfer, in any case.
const LEG_SELECTORS: [&str; 2] = ["-bleg", "-both"];

impl TransferLine {
    fn reads_leg_selector(self, extension: &str) -> bool {
        match self {
            Self::Application => LEG_SELECTORS
                .iter()
                .any(|s| extension.eq_ignore_ascii_case(s)),
            Self::UuidTransfer => extension.starts_with('-'),
        }
    }
}

pub(crate) fn check_fields(
    fields: &[(CommandField, &str)],
    line: TransferLine,
) -> Result<(), CommandArgumentError> {
    if let Some((_, extension)) = fields.first() {
        if line.reads_leg_selector(extension) {
            return Err(CommandArgumentError::LegSelector {
                extension: extension.to_string(),
            });
        }
    }
    for (index, (field, value)) in fields
        .iter()
        .enumerate()
    {
        // A field closing the line today may get a dialplan after it.
        let survives = survives_blank_split(value, false, false)
            && match line {
                TransferLine::Application => survives_blank_split(value, index == 0, false),
                TransferLine::UuidTransfer => survives_api_line(value, Position::Closes),
            };
        check_field(*field, value, survives)?;
    }
    Ok(())
}

/// Where an argument sits on an API command's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    Opens,
    Within,
    Closes,
}

/// Whether an API command splitting its line on blanks reads `value` back as itself.
pub(crate) fn survives_api_line(value: &str, position: Position) -> bool {
    let (opens, closes) = (position == Position::Opens, position == Position::Closes);
    let stripped = opens && value.starts_with(STRIPPED_WHITESPACE)
        || closes && value.ends_with(STRIPPED_WHITESPACE);
    !stripped && survives_blank_split(value, opens, closes)
}

/// Whether `value` comes back from the switch's blank split as one argument equal to itself,
/// others standing ahead of it unless it `opens` the line and after it unless it `closes` it.
fn survives_blank_split(value: &str, opens: bool, closes: bool) -> bool {
    let ahead = if opens { "" } else { "x " };
    let after = if closes { "" } else { " x" };
    let line = trace(&format!("{ahead}{value}{after}"));
    let read: Vec<String> = separate(&line, ' ', usize::MAX)
        .tokens
        .iter()
        .map(|token| untrace(&token.text))
        .collect();
    let at = usize::from(!opens);
    argument_head(&line) != Head::Unreadable
        && read.len() == at + 1 + usize::from(!closes)
        && read
            .get(at)
            .is_some_and(|read| read == value)
}
