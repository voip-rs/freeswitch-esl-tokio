//! A `userauth` reply the switch truncated still authenticates: the switch marks
//! the session authenticated before it writes the reply, and what is cut is a
//! listing of permissions. Only a `command/reply` is accepted, and only on this
//! path. Everywhere else a missing terminator is fatal.

use std::fmt;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{timeout, Instant};
use tracing::{debug, trace};

use super::{read_into_parser, ReadStep};
use crate::{
    command::{check_userauth_user, EslCommand, EslResponse, Secret},
    constants::{CONTENT_TYPE_COMMAND_REPLY, HEADER_CONTENT_TYPE},
    error::{EslError, EslResult},
    protocol::{EslMessage, EslParser, MessageType},
    HeaderLookup,
};

/// How an inbound connection authenticates.
///
/// The only carrier of a credential: every `connect` constructor builds one and
/// hands it to [`EslClient::connect_with_auth`](super::EslClient::connect_with_auth).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AuthMethod {
    /// `auth <password>` — the shared password from `event_socket.conf.xml`.
    Password(Secret),
    /// `userauth <user>:<password>` — a directory user with its own ACL.
    User {
        /// Directory user, which FreeSWITCH requires in `user@domain` form.
        user: String,
        /// That user's password.
        password: Secret,
    },
}

impl AuthMethod {
    /// Authenticate with the shared password.
    pub fn password(password: impl Into<String>) -> Self {
        Self::Password(Secret::new(password))
    }

    /// Authenticate as a directory user, spelled `user@domain`.
    ///
    /// Refuses a user with a `:`, part of which the switch would read as the
    /// password, and one without a user or a domain, with
    /// [`EslError::InvalidAuthUser`]. The password may hold any character but a
    /// line break or NUL.
    pub fn user(user: impl Into<String>, password: impl Into<String>) -> EslResult<Self> {
        let user = user.into();
        check_userauth_user(&user)?;
        Ok(Self::User {
            user,
            password: Secret::new(password),
        })
    }
}

/// The permission listing of a `userauth` reply, in the order the switch
/// writes it.
const PERMISSION_HEADERS: [&str; 3] = ["Allowed-Events", "Allowed-API", "Allowed-LOG"];

/// A `userauth` reply the switch cut to fit its 512-byte buffer, from
/// [`EslClient::auth_truncation`](super::EslClient::auth_truncation).
///
/// `Display` names the headers cut short or missing, never a value.
#[derive(Clone, PartialEq, Eq)]
pub struct TruncatedAuthReply {
    reply: String,
}

impl TruncatedAuthReply {
    /// The reply as received, up to where the switch cut it.
    pub fn reply(&self) -> &str {
        &self.reply
    }
}

impl fmt::Debug for TruncatedAuthReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TruncatedAuthReply")
            .field(
                "bytes",
                &self
                    .reply
                    .len(),
            )
            .finish_non_exhaustive()
    }
}

impl fmt::Display for TruncatedAuthReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "auth reply cut by the switch after {} bytes",
            self.reply
                .len()
        )?;
        let mut separator = ": ";
        for name in PERMISSION_HEADERS {
            let line = self
                .reply
                .split_inclusive('\n')
                .find(|line| {
                    line.split_once(':')
                        .is_some_and(|(key, _)| key == name)
                });
            let state = match line {
                Some(line) if line.ends_with('\n') => continue,
                Some(_) => "may be cut short",
                None => "is missing",
            };
            write!(f, "{separator}{name} {state}")?;
            separator = ", ";
        }
        Ok(())
    }
}

/// What a successful handshake leaves for the client's accessors.
#[derive(Debug)]
pub(super) struct AuthReply {
    pub(super) response: EslResponse,
    pub(super) truncation: Option<TruncatedAuthReply>,
}

/// The handshake's I/O: the still-unsplit stream, the parser being seeded from
/// it, and the scratch buffer between the two.
pub(super) struct Handshake<'a> {
    pub(super) stream: &'a mut TcpStream,
    pub(super) parser: &'a mut EslParser,
    pub(super) read_buffer: &'a mut [u8],
}

impl Handshake<'_> {
    /// Read one ESL message, failing the whole handshake at the deadline.
    async fn recv_message(&mut self, deadline: &HandshakeDeadline) -> EslResult<EslMessage> {
        loop {
            if let Some(message) = self
                .parser
                .parse_message()?
            {
                trace!(
                    "[RECV] Parsed message from buffer: {:?}",
                    message.message_type
                );
                return Ok(message);
            }

            trace!("[RECV] Buffer needs more data, reading from socket");
            let remaining = deadline.remaining();
            match read_into_parser(self.stream, self.parser, self.read_buffer, remaining).await? {
                ReadStep::Fed => {}
                ReadStep::Eof => return Err(EslError::ConnectionClosed),
                ReadStep::Idle => return Err(deadline.expired()),
            }
        }
    }
}

/// One deadline from the TCP connect through the auth reply.
pub(super) struct HandshakeDeadline {
    /// `None` when the connect timeout is too large to add to now.
    at: Option<Instant>,
    timeout_ms: u64,
}

impl HandshakeDeadline {
    pub(super) fn starting_now(connect_timeout: Duration) -> Self {
        Self {
            at: Instant::now().checked_add(connect_timeout),
            timeout_ms: super::saturating_millis(connect_timeout),
        }
    }

    /// Time left, zero once past; a step given zero still gets one poll.
    pub(super) fn remaining(&self) -> Duration {
        self.at
            .map_or(Duration::MAX, |at| {
                at.saturating_duration_since(Instant::now())
            })
    }

    pub(super) fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    fn expired(&self) -> EslError {
        EslError::HandshakeTimeout {
            timeout_ms: self.timeout_ms,
        }
    }
}

/// Perform authentication on the stream, returning the auth response.
///
/// For `userauth`, the response contains `Allowed-Events`, `Allowed-API`,
/// and `Allowed-LOG` headers describing the user's access policy.
pub(super) async fn authenticate(
    io: &mut Handshake<'_>,
    method: &AuthMethod,
    deadline: &HandshakeDeadline,
) -> EslResult<AuthReply> {
    debug!("[AUTH] Waiting for auth request from FreeSWITCH");
    let message = io
        .recv_message(deadline)
        .await?;

    if message.message_type == MessageType::RudeRejection {
        let reason = message
            .body
            .unwrap_or_else(|| "rude-rejection without body".to_string());
        return Err(EslError::AccessDenied { reason });
    }

    if message.message_type != MessageType::AuthRequest {
        return Err(EslError::protocol_error("Expected auth request"));
    }

    let auth_cmd = match method {
        AuthMethod::Password(password) => EslCommand::Auth {
            password: password.clone(),
        },
        AuthMethod::User { user, password } => EslCommand::UserAuth {
            user: user.clone(),
            password: password.clone(),
        },
    };

    let command_str = auth_cmd.to_wire_format()?;
    debug!(">> {}", auth_cmd.redact_wire(&command_str));
    timeout(
        deadline.remaining(),
        io.stream
            .write_all(command_str.as_bytes()),
    )
    .await
    .map_err(|_| deadline.expired())?
    .map_err(EslError::Io)?;

    let (response_msg, truncation) = match io
        .recv_message(deadline)
        .await
    {
        Ok(msg) => (msg, None),
        Err(EslError::HandshakeTimeout { timeout_ms }) => {
            match salvage_truncated_auth_response(io.parser) {
                Ok(Some((msg, truncation))) => (msg, Some(truncation)),
                // Nothing to salvage: the read timeout is the whole story. A
                // salvage that refused for a named reason is that reason.
                Ok(None) => return Err(EslError::HandshakeTimeout { timeout_ms }),
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let response = EslResponse::from_message(response_msg);

    if !response.is_success() {
        return Err(match response.reply_text() {
            Some(text) => EslError::auth_failed(text.to_string()),
            None => EslError::protocol_error("auth response missing Reply-Text header"),
        });
    }

    debug!("Authentication successful");
    Ok(AuthReply {
        response,
        truncation,
    })
}

/// Salvage a truncated `userauth` response, on the auth path only.
///
/// `mod_event_socket.c` formats the reply into `char reply[512]`; a long
/// `Allowed-Events` list makes `switch_snprintf` truncate it, and the `\n\n`
/// the parser waits for is never written.
fn salvage_truncated_auth_response(
    parser: &mut EslParser,
) -> EslResult<Option<(EslMessage, TruncatedAuthReply)>> {
    if !parser.is_waiting_for_headers() {
        return Ok(None);
    }

    let data = parser.remaining_bytes();
    if data.is_empty() {
        return Ok(None);
    }

    let data_str = std::str::from_utf8(data).map_err(|source| EslError::Utf8Error {
        context: "truncated auth response",
        source,
    })?;

    // Find the last newline. Everything before it is complete header lines.
    // Everything after may be a truncated line.
    let last_nl = match data_str.rfind('\n') {
        Some(pos) => pos,
        None => return Ok(None),
    };

    let trailing = &data_str[last_nl + 1..];

    // Build the header block to parse: all complete lines, plus the
    // trailing fragment only if it contains a colon (truncated value
    // is acceptable; truncated header name is not).
    let header_block = if trailing.is_empty() || trailing.contains(':') {
        data_str
    } else {
        &data_str[..last_nl]
    };

    let (headers, lossy_values) = parser.parse_headers(header_block)?;

    // Validate this is actually a command/reply (auth response).
    let content_type = headers
        .header_str(HEADER_CONTENT_TYPE)
        .ok_or_else(|| {
            EslError::protocol_error(
                "truncated response missing Content-Type header — not an auth response",
            )
        })?;

    if content_type != CONTENT_TYPE_COMMAND_REPLY {
        return Err(EslError::protocol_error(format!(
            "truncated response has Content-Type '{}', expected command/reply",
            content_type
        )));
    }

    let message_type = MessageType::from_content_type(content_type)?;
    let message = EslMessage::new(message_type, headers, None).with_lossy_values(lossy_values);
    let truncation = TruncatedAuthReply {
        reply: data_str.to_string(),
    };

    parser.drain_buffer();

    Ok(Some((message, truncation)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AuthUserFault;
    use tokio::io::AsyncReadExt;

    #[test]
    fn user_names_what_the_switch_would_misread() {
        for (user, want) in [
            ("adm:in@default", AuthUserFault::Colon),
            ("admin@def:ault", AuthUserFault::Colon),
            ("admin", AuthUserFault::MissingDomain),
            ("", AuthUserFault::MissingDomain),
            ("@default", AuthUserFault::EmptyUser),
            ("admin@", AuthUserFault::EmptyDomain),
        ] {
            let err = AuthMethod::user(user, "pass").expect_err(user);
            assert!(
                matches!(&err, EslError::InvalidAuthUser { user: u, fault } if u == user && *fault == want),
                "{user:?}: {err:?}"
            );
        }
        assert!(AuthMethod::user("admin@default", "pa:ss@word").is_ok());
    }

    #[test]
    fn salvage_truncated_auth_response_realistic() {
        // Simulates FreeSWITCH reply[512] overflow: long Allowed-Events
        // header causes Allowed-API to be truncated and \n\n never sent.
        let wire_data = "\
            Content-Type: command/reply\n\
            Reply-Text: +OK accepted\n\
            Allowed-Events: HEARTBEAT BACKGROUND_JOB CHANNEL_CREATE \
            CHANNEL_ANSWER CHANNEL_HANGUP_COMPLETE CHANNEL_STATE \
            CHANNEL_DATA CHANNEL_CALLSTATE CHANNEL_EXECUTE \
            CHANNEL_EXECUTE_COMPLETE CHANNEL_BRIDGE NOTIFY_IN \
            CHANNEL_DESTROY CHANNEL_HANGUP CHANNEL_HOLD CHANNEL_UNHOLD \
            CHANNEL_UNBRIDGE CHANNEL_PROGRESS CHANNEL_PROGRESS_MEDIA \
            CHANNEL_OUTGOING CHANNEL_PARK CHANNEL_UNPARK \
            CHANNEL_APPLICATION CHANNEL_ORIGINATE CHANNEL_UUID CUSTOM \
            sofia::gateway_state sofia::gateway_delete\n\
            Allowed-API: show";

        let mut parser = EslParser::new();
        parser
            .add_data(wire_data.as_bytes())
            .unwrap();

        // Normal parse should return None — no \n\n terminator
        assert!(parser
            .parse_message()
            .unwrap()
            .is_none());

        let (msg, truncation) = salvage_truncated_auth_response(&mut parser)
            .unwrap()
            .expect("salvage should succeed");
        assert_eq!(truncation.reply(), wire_data);

        assert_eq!(msg.message_type, MessageType::CommandReply);
        assert_eq!(
            msg.headers
                .header_str("Reply-Text"),
            Some("+OK accepted")
        );
        assert!(msg
            .headers
            .header_str("Allowed-Events")
            .is_some());
        // Truncated value is preserved
        assert_eq!(
            msg.headers
                .header_str("Allowed-Api"),
            Some("show")
        );

        // Parser buffer is drained
        assert_eq!(
            parser
                .remaining_bytes()
                .len(),
            0
        );
    }

    #[test]
    fn salvage_truncated_mid_header_name() {
        // Truncation cut mid-header-name (no colon in trailing fragment)
        let wire_data = "Content-Type: command/reply\nReply-Text: +OK accepted\nAllo";

        let mut parser = EslParser::new();
        parser
            .add_data(wire_data.as_bytes())
            .unwrap();

        let (msg, truncation) = salvage_truncated_auth_response(&mut parser)
            .unwrap()
            .expect("salvage should succeed with partial line dropped");
        assert_eq!(truncation.reply(), wire_data);

        assert_eq!(msg.message_type, MessageType::CommandReply);
        assert_eq!(
            msg.headers
                .header_str("Reply-Text"),
            Some("+OK accepted")
        );
        // "Allo" fragment was dropped
        assert!(msg
            .headers
            .header_str("Allo")
            .is_none());
    }

    /// Wherever the cut falls, the headers it touched are named and no value is.
    #[test]
    fn a_truncation_names_the_headers_it_touched_and_no_value() {
        let head = "Content-Type: command/reply\nReply-Text: +OK accepted\n";
        for (listing, want) in [
            (
                "Allowed-Events: s3cr3t",
                ": Allowed-Events may be cut short, Allowed-API is missing, Allowed-LOG is missing",
            ),
            (
                "Allowed-Events: s3cr3t\nAllowed-API: s3cr3t",
                ": Allowed-API may be cut short, Allowed-LOG is missing",
            ),
            (
                "Allowed-Events: s3cr3t\nAllowed-API: s3cr3t\nAllowed-L",
                ": Allowed-LOG is missing",
            ),
            (
                "Allowed-Events: s3cr3t\nAllowed-API: s3cr3t\nAllowed-LOG: true\n",
                "",
            ),
        ] {
            let truncation = TruncatedAuthReply {
                reply: format!("{head}{listing}"),
            };
            let length = head.len() + listing.len();
            assert_eq!(
                truncation.to_string(),
                format!("auth reply cut by the switch after {length} bytes{want}")
            );
            assert!(!format!("{truncation:?}").contains("s3cr3t"));
        }
    }

    #[test]
    fn salvage_empty_buffer_returns_none() {
        let mut parser = EslParser::new();
        assert!(salvage_truncated_auth_response(&mut parser)
            .unwrap()
            .is_none());
    }

    #[test]
    fn salvage_no_newline_returns_none() {
        let mut parser = EslParser::new();
        parser
            .add_data(b"Content-Type: command/reply")
            .unwrap();
        assert!(salvage_truncated_auth_response(&mut parser)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn salvage_failure_surfaces_its_own_reason() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("[::1]:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener
                .accept()
                .await
                .unwrap();
            sock.write_all(b"Content-Type: auth/request\n\n")
                .await
                .unwrap();
            let mut discard = [0u8; 128];
            let n = sock
                .read(&mut discard)
                .await
                .unwrap();
            assert!(n > 0, "client sent no auth command");
            // A truncated block that is not an auth reply at all: the salvage
            // must say so rather than let the read timeout stand as the cause.
            sock.write_all(b"Content-Type: text/event-plain\nReply-Text: +OK\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let mut stream = TcpStream::connect(addr)
            .await
            .unwrap();
        let mut parser = EslParser::new();
        let mut read_buffer = [0u8; 1024];
        let err = authenticate(
            &mut Handshake {
                stream: &mut stream,
                parser: &mut parser,
                read_buffer: &mut read_buffer,
            },
            &AuthMethod::password("ClueCon"),
            &HandshakeDeadline::starting_now(Duration::from_millis(200)),
        )
        .await
        .expect_err("a non-auth truncated reply must not authenticate");

        assert!(
            matches!(err, EslError::ProtocolError { .. }),
            "got: {err:?}"
        );
        assert!(
            err.to_string()
                .contains("command/reply"),
            "error must name the check that failed: {err}"
        );
        server.abort();
    }

    #[test]
    fn salvage_of_non_utf8_keeps_the_decoder_error() {
        let mut parser = EslParser::new();
        parser
            .add_data(b"Content-Type: command/reply\nReply-Text: +OK \xff\n")
            .unwrap();
        let err = salvage_truncated_auth_response(&mut parser).unwrap_err();
        assert!(err.is_connection_error(), "{err}");
        assert!(!err.is_recoverable(), "{err}");
        let source = std::error::Error::source(&err).expect("no source");
        assert!(
            source
                .downcast_ref::<std::str::Utf8Error>()
                .is_some(),
            "{source}"
        );
    }

    #[test]
    fn salvage_wrong_content_type_returns_error() {
        let wire_data = "Content-Type: auth/request\n";
        let mut parser = EslParser::new();
        parser
            .add_data(wire_data.as_bytes())
            .unwrap();

        let result = salvage_truncated_auth_response(&mut parser);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("command/reply"),);
    }
}
