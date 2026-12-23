//! FreeSWITCH Event Socket Library (ESL) client for Rust
//!
//! This crate provides an async Rust client for FreeSWITCH's Event Socket Library (ESL),
//! allowing applications to connect to FreeSWITCH, execute commands, and receive events.
//!
//! # Architecture
//!
//! The library uses a split reader/writer design:
//! - [`EslClient`] (Clone + Send) -- send commands from any task
//! - [`EslEventStream`] -- receive events from a background reader task
//!
//! # Examples
//!
//! ## Inbound Connection
//!
//! ```rust,no_run
//! use freeswitch_esl_tokio::{EslClient, EslError, DEFAULT_ESL_PASSWORD, DEFAULT_ESL_PORT};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), EslError> {
//!     let (client, mut events) = EslClient::connect("localhost", DEFAULT_ESL_PORT, DEFAULT_ESL_PASSWORD).await?;
//!
//!     let response = client.api("status").await?;
//!     println!("Status: {}", response.api_result()?);
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Outbound Mode
//!
//! In outbound mode, FreeSWITCH connects to *your* application via the
//! [`socket`](https://developer.signalwire.com/freeswitch/FreeSWITCH-Explained/Modules/mod_event_socket_1048924/)
//! dialplan application. You run a TCP listener and accept connections:
//!
//! ```rust,no_run
//! use freeswitch_esl_tokio::{EslClient, EslError, AppCommand, EventFormat, EventHeader};
//! use tokio::net::TcpListener;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), EslError> {
//!     let listener = TcpListener::bind("[::]:8040").await
//!         .map_err(EslError::Io)?;
//!
//!     let (client, mut events) = EslClient::accept_outbound(&listener).await?;
//!
//!     // First command must be connect_session -- establishes the session
//!     // and returns all channel variables as headers.
//!     let channel_data = client.connect_session().await?;
//!     // HeaderLookup trait provides typed header access via EventHeader enum
//!     println!("Channel: {}", channel_data.header(EventHeader::ChannelName).unwrap_or("?"));
//!
//!     client.myevents(EventFormat::Plain).await?;
//!     client.linger(None).await?; // keep socket open after hangup
//!     client.resume().await?;     // resume dialplan on disconnect
//!
//!     client.send_command(AppCommand::answer()).await?;
//!     client.send_command(AppCommand::playback("ivr/ivr-welcome.wav")).await?;
//!
//!     while let Some(event) = events.try_next().await? {
//!         println!("{:?}", event.event_type());
//!     }
//!     Ok(())
//! }
//! ```
//!
//! Configure FreeSWITCH to connect to your app:
//! ```xml
//! <action application="socket" data="127.0.0.1:8040 async full"/>
//! ```
//!
//! See [`docs/outbound-esl-quirks.md`](https://github.com/voip-rs/freeswitch-esl-tokio/blob/master/docs/outbound-esl-quirks.md)
//! for protocol details and command availability by mode.
//!
//! ## Command Builders
//!
//! Typed builders for common API commands -- no raw string assembly needed:
//!
//! ```rust
//! use std::time::Duration;
//! use freeswitch_esl_tokio::{Application, BlockParse, Endpoint, FreeswitchVersion, Originate};
//! use freeswitch_esl_tokio::commands::SofiaGateway;
//!
//! let cmd = Originate::application(
//!     Endpoint::SofiaGateway(SofiaGateway::new("my_provider", "18005551234").unwrap()),
//!     Application::simple("park"),
//! ).unwrap()
//! .with_cid_name("Outbound Call").unwrap()
//! .with_cid_num("5551234").unwrap()
//! .with_timeout(Duration::from_secs(30)).unwrap();
//!
//! // Escaping depends on the switch's parser revision, which the crate never
//! // asks the switch for: name the release you target.
//! let version: FreeswitchVersion = "1.10.12".parse().unwrap();
//! let line = cmd.render(BlockParse::for_version(&version).unwrap());
//!
//! // Use with client.api(&line) or client.bgapi(&line)
//! assert!(line.contains("sofia/gateway/my_provider/18005551234"));
//! ```
//!
//! See the [`commands`] module for `Originate`, `UuidBridge`, `UuidTransfer`,
//! and other builders.
//!
//! ## Event Subscription
//!
//! [`EventSubscription`] captures format, event types, custom subclasses, and
//! filters as a single reusable unit. Build one from code or deserialize from
//! YAML/JSON, then apply it to any connection:
//!
//! ```rust,no_run
//! use freeswitch_esl_tokio::{
//!     EslClient, EslEventType, EventFormat, EventHeader, EventSubscription,
//!     HeaderLookup, DEFAULT_ESL_PASSWORD, DEFAULT_ESL_PORT,
//! };
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Build once, reuse on every (re)connection
//!     let subscription = EventSubscription::new(EventFormat::Plain)
//!         .with_event(EslEventType::ChannelAnswer)
//!         .with_event(EslEventType::ChannelHangup)
//!         .with_event(EslEventType::Heartbeat)
//!         .with_custom_subclass("sofia::register")?
//!         .with_filter(EventHeader::CallDirection, "inbound")?;
//!
//!     let (client, mut events) = EslClient::connect(
//!         "localhost", DEFAULT_ESL_PORT, DEFAULT_ESL_PASSWORD,
//!     ).await?;
//!
//!     client.apply_subscription(&subscription).await?;
//!
//!     while let Some(event) = events.try_next().await? {
//!         if let Some(state) = event.channel_state()? {
//!             println!("{:?}: {}", event.event_type(), state);
//!         }
//!     }
//!
//!     Ok(())
//! }
//! ```

pub mod app;
pub mod bgjob;
pub mod connection;
pub mod error;
#[cfg(feature = "test-util")]
pub mod mock;

pub(crate) mod buffer;
pub(crate) mod command;
pub(crate) mod constants;
pub(crate) mod protocol;

// Re-export sub-modules from freeswitch-types for path-based access
#[cfg(feature = "sdp")]
pub use freeswitch_types::sdp;
pub use freeswitch_types::{
    channel, commands, event, headers, log_level, lookup, lossy_values, prelude, sofia, variables,
    version,
};
pub use freeswitch_types::{
    define_header_enum, ParseSipHeaderError, RowError, RowErrorKind, SipHeader, SipHeaderField,
    SipHeaderFields, SipHeaderRows, SipHeaderRowsExt,
};

// Re-export domain types from freeswitch-types
pub use freeswitch_types::{
    case_alias_key, channel_driver, normalize_header_key, variable_key, AnswerState, Application,
    ApplicationFault, BlockParse, BridgeDialString, CallDirection, CallState, CarriedHeader,
    ChannelState, ChannelTimetable, ChannelVariable, CoreMediaVariable, DialString,
    DialStringCarrier, DialStringTarget, DialplanType, Endpoint, EndpointFieldFault, EslArray,
    EslArrayError, EslEvent, EslEventPriority, EslEventType, EslEventTypeValue, EslHeaders,
    EventFormat, EventHeader, EventHeaderName, EventSubscription, EventSubscriptionError,
    ExecuteOn, ExecuteOnFault, FilterHeaderFault, FreeswitchVersion, GatewayPingStatus,
    GatewayRegState, GroupCallOrder, HangupCause, HangupCauseValue, HeaderLookup,
    InvalidArgvSeparator, InvalidHeaderNameError, LogLevel, LossyValue, LossyValues, MultipartBody,
    MultipartBodyError, MultipartItem, Originate, OriginateError, OriginateTarget,
    ParseAnswerStateError, ParseBlockParseError, ParseCallDirectionError, ParseCallStateError,
    ParseChannelStateError, ParseChannelVariableError, ParseCoreMediaVariableError,
    ParseDialStringCarrierError, ParseDialplanTypeError, ParseEventFormatError,
    ParseEventHeaderError, ParseEventTypeError, ParseFreeswitchVersionError,
    ParseGatewayPingStatusError, ParseGatewayRegStateError, ParseGroupCallOrderError,
    ParseHangupCauseError, ParseHeaderError, ParseLogLevelError, ParseNumericHeaderError,
    ParsePriorityError, ParseReadResultError, ParseSipHangupDispositionError,
    ParseSipPassthroughError, ParseSipStatusCodeError, ParseSipUserPingStatusError,
    ParseSofiaEventSubclassError, ParseTimetableError, ParseTimetableFieldError,
    ParseTimetablePrefixError, ReadResult, RtpStatUnit, SipHangupDisposition, SipHeaderPrefix,
    SipPassthroughHeader, SipUserPingStatus, SofiaChannelName, SofiaEventSubclass, TimetableField,
    TimetablePrefix, UndeliverableVariable, UnvouchedVersion, UuidAnswer, UuidBridge, UuidDeflect,
    UuidGetVar, UuidHold, UuidHoldAction, UuidKill, UuidSendDtmf, UuidSetVar, UuidTransfer,
    VariableFault, VariableName, VariablePart, Variables, VariablesType, DEFAULT_ESL_PASSWORD,
    DEFAULT_ESL_PORT, MAX_ARRAY_ITEMS, VARIABLE_PREFIX,
};

#[cfg(doctest)]
mod readme {
    #![doc = include_str!("../README.md")]
}

#[cfg(doctest)]
mod guide {
    mod commands {
        #![doc = include_str!("../docs/guide/commands.md")]
    }
    mod config {
        #![doc = include_str!("../docs/guide/config.md")]
    }
    mod connecting {
        #![doc = include_str!("../docs/guide/connecting.md")]
    }
    mod events {
        #![doc = include_str!("../docs/guide/events.md")]
    }
    #[cfg(feature = "sdp")]
    mod sdp {
        #![doc = include_str!("../docs/guide/sdp.md")]
    }
}

#[cfg(doctest)]
mod docs {
    mod command_builders {
        #![doc = include_str!("../docs/command-builders.md")]
    }
    mod directory_users {
        #![doc = include_str!("../docs/freeswitch-directory-users.md")]
    }
    mod migrating_from_2 {
        #![doc = include_str!("../docs/migrating-from-2.x.md")]
    }
    mod originate_loopback_yaml {
        #![doc = include_str!("../docs/originate-loopback-yaml.md")]
    }
    mod reexec {
        #![doc = include_str!("../docs/reexec.md")]
    }
    mod typed_wrapper_design {
        #![doc = include_str!("../docs/typed-wrapper-design.md")]
    }
}

pub use app::dptools::{AppCommand, CommandArgumentError, CommandField};
pub use bgjob::{BgJobResult, BgJobTracker};
pub use command::{
    parse_api_body, parse_channel_dump, parse_channel_dump_with_options, BgApiOptions,
    ChannelDumpOptions, DivertMode, EslCommand, EslResponse, ExecuteOptions, ReplyStatus, Secret,
};
#[cfg(unix)]
pub use connection::ReexecHandoff;
pub use connection::{
    AuthMethod, CommandTicket, ConnectionMode, ConnectionStatus, DisconnectReason, EslClient,
    EslConnectOptions, EslEventStream, EventOverflow, SwallowedEventTypes, TruncatedAuthReply,
};
pub use constants::UNDEF_VALUE;
#[cfg(unix)]
pub use error::ReexecRefusal;
pub use error::{AuthUserFault, CommandFailure, EslError, EslResult, JobUuidFault};

/// Names a caller reaches freeswitch-types through at this root; a test build
/// fails when one goes missing.
#[cfg(test)]
#[allow(unused_imports)]
mod root_reexports {
    use crate::{
        log_level::LogLevel, variable_key, version::FreeswitchVersion, EslEventTypeValue,
        ParseNumericHeaderError, ParseReadResultError, ParseSipHangupDispositionError,
        ParseTimetableFieldError, ReadResult, SipHangupDisposition,
    };
}
