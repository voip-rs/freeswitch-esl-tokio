//! What refuses an originate command, its endpoint or its target.

use std::num::ParseIntError;

use crate::channel::ParseHangupCauseError;
use crate::commands::endpoint::{EndpointFieldFault, ParseGroupCallOrderError};
use crate::commands::execute_on::ExecuteOnFault;
use crate::commands::originate::ApplicationFault;
use crate::commands::variables::{InvalidArgvSeparator, UndeliverableVariable};

/// Errors from originate command parsing or construction.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OriginateError {
    /// A single-quoted token was never closed.
    UnclosedQuote(String),
    /// General parse failure with a description.
    ParseError(String),
    /// Inline originate requires at least one application.
    EmptyInlineApplications,
    /// Extension target cannot use inline dialplan.
    ExtensionWithInlineDialplan,
    /// A dial string carried a variable block for an endpoint type that has
    /// nowhere to keep it, such as `error/`. Carries that type's name.
    VariablesNotSupported(&'static str),
    /// The timeout argument is not a whole number of seconds.
    #[non_exhaustive]
    InvalidTimeout {
        /// The rejected token.
        value: String,
        /// Why it is not a number.
        source: ParseIntError,
    },
    /// An `error/` endpoint named a cause this crate does not know.
    #[non_exhaustive]
    UnknownHangupCause {
        /// The rejected token.
        value: String,
        /// The hangup-cause parse failure.
        source: ParseHangupCauseError,
    },
    /// A `group_call` expression carried an unknown order suffix.
    #[non_exhaustive]
    UnknownGroupCallOrder {
        /// The rejected token.
        value: String,
        /// The order parse failure.
        source: ParseGroupCallOrderError,
    },
    /// A dial string whose leading path segment names no endpoint type.
    UnknownEndpointType(String),
    /// An inline separator the hunt's split breaks on, or `:`. Carries it.
    InvalidInlineDelimiter(char),
    /// A `^^` argument separator [`DialStringTarget::with_argv_separator`](crate::commands::DialStringTarget::with_argv_separator)
    /// refuses.
    InvalidArgvSeparator(InvalidArgvSeparator),
    /// A positional argument reads `undef`, which the switch takes as absent. Names the field.
    UndefPositional(&'static str),
    /// An extension opens with `&` and more, which `originate` runs as an application.
    ExtensionReadsAsApplication,
    /// An `&name(args)` application whose name carries a parenthesis or whose arguments carry
    /// `)`, where `originate` ends the arguments. [`Originate::inline`](super::Originate::inline)
    /// delivers such arguments.
    #[non_exhaustive]
    ParenthesisInApplication {
        /// The application name.
        application: String,
    },
    /// Inline applications under a dialplan other than `inline`, which transfers them as an
    /// extension.
    InlineApplicationsWithDialplan,
    /// An endpoint field the switch reads as something else, whatever the escaping.
    #[non_exhaustive]
    UndeliverableEndpointField {
        /// The endpoint type.
        endpoint: &'static str,
        /// The field.
        field: &'static str,
        /// What the switch does with it.
        fault: EndpointFieldFault,
    },
    /// A `[` in one leg's endpoint text closes in a later leg of the same group, so the switch
    /// merges the legs between or rewrites a later leg's block. Names the group.
    #[non_exhaustive]
    BracketSpansLegs {
        /// Index of the group.
        group: usize,
    },
    /// A `sofia_contact` or `group_call` expression at the API carrier, where nothing expands it:
    /// the switch dials the text as an unknown endpoint.
    #[non_exhaustive]
    UnexpandedExpression {
        /// The endpoint type.
        endpoint: &'static str,
    },
    /// An [`ExecuteOn`](crate::commands::ExecuteOn) name or argument the application does not
    /// receive as written.
    #[non_exhaustive]
    UndeliverableExecuteOn {
        /// The part of the value.
        part: &'static str,
        /// What the switch does with it.
        fault: ExecuteOnFault,
    },
    /// More legs in a group, or more groups, than the switch splits off: the last keeps the rest
    /// of the text, separators included, and nothing past it is dialled.
    #[non_exhaustive]
    TooManyLegs {
        /// Index of the group, or `None` when the groups are too many.
        group: Option<usize>,
        /// The most legs or groups the switch splits off.
        max: usize,
    },
    /// A channel variable a block cannot carry as written.
    #[non_exhaustive]
    UndeliverableVariable {
        /// Position of the pair in its block.
        index: usize,
        /// The variable and its fault.
        variable: UndeliverableVariable,
    },
    /// A `[]` block heading a bridge dial string, which the switch reads as the first leg's.
    ChannelScopeGlobalVariables,
    /// A bridge group with no legs, which renders as an empty field between `|`.
    #[non_exhaustive]
    EmptyBridgeGroup {
        /// Index of the group.
        group: usize,
    },
    /// A bridge dial string with no groups, which renders as an empty argument.
    NoBridgeLegs,
    /// A timeout of zero, which `switch_ivr_originate` replaces with its 60 s default, or past
    /// `i32::MAX` seconds, where the `atoi` in `originate_function` is undefined.
    #[non_exhaustive]
    TimeoutOutOfRange {
        /// The timeout in whole seconds.
        seconds: u64,
    },
    /// A `{}` or `<>` block on a bridge's leg, where the switch reads only `[]`: ahead of the
    /// first leg it spreads to every one, and on a later leg it is endpoint text. A flat
    /// `variables:` map in a config loads as `{}`.
    #[non_exhaustive]
    LegBlockNotChannelScope {
        /// Index of the group.
        group: usize,
        /// Index of the leg in its group.
        leg: usize,
    },
    /// An application the switch does not run as written.
    #[non_exhaustive]
    UndeliverableApplication {
        /// Its position in the inline action list, 0 for an `&name(args)` target.
        index: usize,
        /// What the switch does with it.
        fault: ApplicationFault,
    },
    /// More inline applications than the switch splits off: the last keeps the rest of the list
    /// as its arguments.
    #[non_exhaustive]
    TooManyInlineApplications {
        /// How many the list holds.
        count: usize,
        /// The most the switch splits off.
        max: usize,
    },
    /// A `^^` separator [`Variables::with_separator`](crate::commands::Variables::with_separator)
    /// refuses for the block's scope. Carries it.
    InvalidBlockSeparator(char),
}

impl std::fmt::Display for OriginateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnclosedQuote(s) => {
                write!(f, "unclosed quote in the final token ({} bytes)", s.len())
            }
            Self::ParseError(s) => write!(f, "parse error: {s}"),
            Self::EmptyInlineApplications => {
                f.write_str("inline originate requires at least one application")
            }
            Self::ExtensionWithInlineDialplan => {
                f.write_str("extension target is incompatible with inline dialplan")
            }
            Self::VariablesNotSupported(kind) => {
                write!(f, "a {kind} endpoint carries no variable block")
            }
            Self::InvalidTimeout { value, .. } => write!(
                f,
                "timeout is not a whole number of seconds ({} bytes)",
                value.len()
            ),
            Self::UnknownHangupCause { value, .. } => write!(
                f,
                "unknown hangup cause in an error endpoint ({} bytes)",
                value.len()
            ),
            Self::UnknownGroupCallOrder { value, .. } => {
                write!(f, "unknown group_call order suffix ({} bytes)", value.len())
            }
            Self::InvalidInlineDelimiter(_) => {
                f.write_str("the named separator cannot separate an inline action list")
            }
            Self::UnknownEndpointType(s) => {
                write!(f, "unknown endpoint type ({} bytes)", s.len())
            }
            Self::InvalidArgvSeparator(_) => f.write_str("unusable originate argument separator"),
            Self::UndefPositional(field) => write!(
                f,
                "{field} reads as the undef placeholder, which the switch takes as absent"
            ),
            Self::ExtensionReadsAsApplication => f.write_str(
                "the extension opens with & and more, which originate runs as an application",
            ),
            Self::ParenthesisInApplication { .. } => f.write_str(
                "an application's name carries a parenthesis or its arguments carry ), \
                 where originate ends the arguments; Originate::inline delivers such \
                 arguments in an inline action list",
            ),
            Self::InlineApplicationsWithDialplan => f.write_str(
                "inline applications run only under the inline dialplan; \
                 any other transfers them as an extension",
            ),
            Self::UndeliverableEndpointField {
                endpoint,
                field,
                fault,
            } => write!(f, "the {field} of a {endpoint} endpoint {fault}"),
            Self::BracketSpansLegs { group } => write!(
                f,
                "a bracket in group {group} closes in a later leg, which the switch reads across the legs"
            ),
            Self::UnexpandedExpression { endpoint } => write!(
                f,
                "a {endpoint} expression reaches originate unexpanded at the API carrier; \
                 only a dialplan application or the expand API expands it"
            ),
            Self::UndeliverableExecuteOn { part, fault } => {
                write!(f, "the {part} of an execute_on value {fault}")
            }
            Self::TooManyLegs {
                group: Some(group),
                max,
            } => write!(
                f,
                "group {group} has more legs than the {max} the switch splits off; \
                 it dials the rest as the last leg's endpoint"
            ),
            Self::TooManyLegs { group: None, max } => write!(
                f,
                "more groups than the {max} the switch splits off; \
                 it dials the rest as the last group"
            ),
            Self::UndeliverableVariable { index, variable } => {
                write!(f, "pair {index} of a variable block: {variable}")
            }
            Self::ChannelScopeGlobalVariables => f.write_str(
                "a [] block heads the dial string, where the switch reads it as the first leg's",
            ),
            Self::EmptyBridgeGroup { group } => write!(f, "bridge group {group} has no legs"),
            Self::NoBridgeLegs => f.write_str("the bridge dial string has no legs"),
            Self::TimeoutOutOfRange { seconds } => write!(
                f,
                "timeout of {seconds} seconds is zero or past what the switch reads into an int"
            ),
            Self::LegBlockNotChannelScope { group, leg } => write!(
                f,
                "leg {leg} of bridge group {group} carries a {{}} or <> variable block, which the \
                 switch does not read as that leg's; write it with `scope: channel`"
            ),
            Self::UndeliverableApplication { index, fault } => {
                write!(f, "application {index} of the originate target {fault}")
            }
            Self::TooManyInlineApplications { count, max } => write!(
                f,
                "{count} inline applications, more than the {max} the switch splits off; it \
                 reads the rest as the last one's arguments"
            ),
            Self::InvalidBlockSeparator(sep) => {
                write!(f, "{sep:?} cannot separate the pairs of a variable block")
            }
        }
    }
}

impl std::error::Error for OriginateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidTimeout { source, .. } => Some(source),
            Self::UnknownHangupCause { source, .. } => Some(source),
            Self::UnknownGroupCallOrder { source, .. } => Some(source),
            Self::InvalidArgvSeparator(source) => Some(source),
            Self::UnclosedQuote(_)
            | Self::ParseError(_)
            | Self::EmptyInlineApplications
            | Self::ExtensionWithInlineDialplan
            | Self::VariablesNotSupported(_)
            | Self::UnknownEndpointType(_)
            | Self::InvalidInlineDelimiter(_)
            | Self::UndefPositional(_)
            | Self::ExtensionReadsAsApplication
            | Self::ParenthesisInApplication { .. }
            | Self::InlineApplicationsWithDialplan
            | Self::UndeliverableEndpointField { .. }
            | Self::BracketSpansLegs { .. }
            | Self::UnexpandedExpression { .. }
            | Self::UndeliverableExecuteOn { .. }
            | Self::TooManyLegs { .. }
            | Self::UndeliverableVariable { .. }
            | Self::ChannelScopeGlobalVariables
            | Self::EmptyBridgeGroup { .. }
            | Self::NoBridgeLegs
            | Self::TimeoutOutOfRange { .. }
            | Self::LegBlockNotChannelScope { .. }
            | Self::UndeliverableApplication { .. }
            | Self::TooManyInlineApplications { .. }
            | Self::InvalidBlockSeparator(_) => None,
        }
    }
}
