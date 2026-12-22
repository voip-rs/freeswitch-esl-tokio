//! Error and warning types for SDP codec parsing and codec-string construction.
//!
//! Line numbers in this module index FreeSWITCH `v1.11.1`
//! (`c2c59645f6911a76589e5008c4d73349ded44b65`).

use crate::sdp::codec::SdpMediaType;
use std::fmt;

/// Failures parsing an SDP.
///
/// Building a codec string from a parsed one fails with [`CodecStringError`].
#[derive(Debug)]
#[non_exhaustive]
pub enum SdpCodecError {
    /// The input is not an SDP extraction can read.
    ///
    /// [`std::error::Error::source`] names the fault and its byte offset.
    #[non_exhaustive]
    ParseFailure {
        /// The underlying parse error, preserved for `Error::source()`.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl SdpCodecError {
    /// Construct a [`SdpCodecError::ParseFailure`] around the parser's error.
    pub(crate) fn parse_failure(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::ParseFailure {
            source: Box::new(source),
        }
    }
}

impl fmt::Display for SdpCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParseFailure { .. } => f.write_str("SDP parse failure"),
        }
    }
}

impl std::error::Error for SdpCodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ParseFailure { source, .. } => Some(source.as_ref()),
        }
    }
}

/// Why a codec name or a module name cannot stand in a codec string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecNameFault {
    /// Empty.
    Empty,
    /// Contains `\n`, `\r` or a NUL.
    LineBreakOrNul,
    /// Opens with `^^`, which names the separator when it opens the string.
    SeparatorHead,
    /// Contains a character the grammar reads: `,` `@` `~` `.` `'` `\` or ASCII whitespace.
    Delimiter(char),
}

impl fmt::Display for CodecNameFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("is empty"),
            Self::LineBreakOrNul => f.write_str("contains a line break or a NUL"),
            Self::SeparatorHead => {
                f.write_str("opens with '^^', which names the codec string's separator")
            }
            Self::Delimiter(ch) => {
                write!(f, "contains {ch:?}, a codec-string grammar delimiter")
            }
        }
    }
}

/// Why an fmtp cannot stand in a codec-string entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FmtpFault {
    /// Contains `\n`, `\r` or a NUL.
    LineBreakOrNul,
    /// Contains `@`, which the qualifier split takes first. No escape carries it.
    At,
    /// Contains `.` on an entry with no module name, which the module split takes first.
    ///
    /// The one fault the entry can be changed to avoid: the same fmtp is accepted once
    /// [`CodecStringEntry::with_modname`](super::CodecStringEntry::with_modname) has named the
    /// codec's module.
    DotWithoutModname,
}

impl fmt::Display for FmtpFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LineBreakOrNul => "contains a line break or a NUL",
            Self::At => "contains '@', which the qualifier split takes first",
            Self::DotWithoutModname => {
                "contains '.' with no module prefix, which the modname split takes first"
            }
        })
    }
}

/// Why a codec-string qualifier cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QualifierFault {
    /// Holds none of the letters that say which qualifier it is: `h`, `k`, `i`, `b`, `c`.
    NoLetter,
    /// Does not start with a digit.
    NoDigits,
    /// Its number is past `u32::MAX`.
    Overflow,
}

impl fmt::Display for QualifierFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoLetter => "no recognised qualifier letter",
            Self::NoDigits => "no leading digits",
            Self::Overflow => "value overflows u32",
        })
    }
}

/// Failures building or parsing a FreeSWITCH codec-string entry.
///
/// `Display` names a rejected name, module name or fmtp by its field and length, since the SDP
/// builders reach these with what a peer sent; the value is on the variant.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecStringError {
    /// A format-parameter value contains `@`.
    ///
    /// The `@` split precedes the `~` split in FreeSWITCH's parser, so an `@`
    /// inside fmtp is read as a qualifier rather than fmtp content — silently
    /// producing a wrong codec entry.
    AtInFmtp(String),
    /// A format-parameter value contains `.` with no module prefix.
    ///
    /// The `.` split also precedes the `~` split, so the first dot becomes the
    /// module-name boundary and the mangled name misses the hash — the codec is
    /// dropped with no log.
    DotInFmtpWithoutModname(String),
    /// The codec name is empty or otherwise invalid.
    InvalidCodecName(String),
    /// A codec name, field or whole codec string contains `\n`, `\r` or a NUL.
    ///
    /// ESL is a text protocol terminated by `\n\n`; any user-provided string
    /// reaching the wire without validation can inject arbitrary ESL commands.
    /// A NUL ends the string for the switch, which drops what follows it.
    #[non_exhaustive]
    WireInjection {
        /// Name of the field that contained the invalid character, `"codec string"`
        /// for one being parsed.
        field: String,
        /// The value that triggered the error.
        value: String,
    },
    /// A codec-string qualifier value could not be parsed.
    ///
    /// In strict mode (the [`FromStr`](std::str::FromStr) impl), a qualifier
    /// that overflows `u32` or carries no recognised letter (`h`/`k`/`i`/`b`/`c`)
    /// is a hard error: the data would otherwise be silently lost. In lenient mode
    /// ([`CodecString::parse_lenient`](super::CodecString::parse_lenient)) the same condition records a
    /// [`CodecStringWarning::QualifierSkipped`] and continues.
    #[non_exhaustive]
    QualifierParseError {
        /// The raw qualifier part that could not be parsed.
        raw: String,
        /// Why it could not.
        fault: QualifierFault,
    },
    /// A codec name or module name contains a character that is a grammar delimiter.
    ///
    /// Names and module names are emitted unescaped in the codec-string `Display`
    /// output. A delimiter character (`,` `@` `~` `.` `'` `\` or ASCII whitespace)
    /// in a name would corrupt the grammar when the string is re-parsed, breaking
    /// the round-trip invariant. The caller must not use such characters in codec
    /// names — no real FreeSWITCH codec name contains any of them.
    #[non_exhaustive]
    InvalidCharInName {
        /// Name of the field (`"name"` or `"modname"`).
        field: String,
        /// The character that triggered the error.
        ch: char,
        /// The full value that contained the invalid character.
        value: String,
    },
    /// The input contains multiple comma-separated entries where a single entry was expected.
    ///
    /// [`FromStr`](std::str::FromStr) for [`CodecStringEntry`](super::CodecStringEntry)
    /// requires exactly one entry. A top-level (unescaped, unquoted) comma signals
    /// multiple entries — a silent take-first would hide the caller's mistake.
    MultipleEntries(String),
    /// More entries than FreeSWITCH parses from one codec string.
    ///
    /// `switch_separate_string` stops at `SWITCH_MAX_CODECS`
    /// (`switch_types.h:595`) and the entries past it are lost with no log and no
    /// return-value signal, so a string built past the cap negotiates something
    /// other than what it says.
    #[non_exhaustive]
    TooManyEntries {
        /// How many entries the operation would have produced.
        entries: usize,
        /// The cap, [`CodecString::MAX_SWITCH_ENTRIES`](super::CodecString::MAX_SWITCH_ENTRIES).
        limit: usize,
    },
    /// A codec name or module name opens with `^^`.
    ///
    /// `switch_separate_string` reads a `^^` opening the codec string as naming the
    /// separator in the character after it, so as the first entry this one would
    /// re-delimit the whole string.
    #[non_exhaustive]
    SeparatorHead {
        /// Name of the field (`"name"` or `"modname"`).
        field: String,
        /// The full value.
        value: String,
    },
    /// The module name is empty.
    ///
    /// The switch looks an empty module name up like any other, finds none and drops
    /// the entry with no log.
    EmptyModname,
    /// An entry is longer than FreeSWITCH reads.
    ///
    /// Each one is copied into a fixed buffer that cuts what does not fit with no log, and
    /// the switch reads the rest as if it were whole.
    #[non_exhaustive]
    EntryTooLong {
        /// Which entry.
        index: usize,
        /// How many bytes of it the switch would copy, its escapes already spent.
        len: usize,
        /// The cap, [`CodecString::MAX_SWITCH_ENTRY_LEN`](super::CodecString::MAX_SWITCH_ENTRY_LEN).
        limit: usize,
    },
    /// An entry was inserted past the end of the codec string.
    #[non_exhaustive]
    IndexOutOfBounds {
        /// The index asked for.
        index: usize,
        /// How many entries the string holds, the highest index that inserts.
        len: usize,
    },
}

impl CodecStringError {
    /// `value` refused as a codec name over `fault`.
    pub(crate) fn refused_name(fault: CodecNameFault, value: impl Into<String>) -> Self {
        Self::refused_name_text("name", fault, value)
    }

    /// `value` refused as a module name over `fault`.
    pub(crate) fn refused_modname(fault: CodecNameFault, value: impl Into<String>) -> Self {
        match fault {
            CodecNameFault::Empty => Self::EmptyModname,
            fault => Self::refused_name_text("modname", fault, value),
        }
    }

    fn refused_name_text(
        field: &'static str,
        fault: CodecNameFault,
        value: impl Into<String>,
    ) -> Self {
        let (field, value) = (field.to_owned(), value.into());
        match fault {
            CodecNameFault::Empty => Self::InvalidCodecName(value),
            CodecNameFault::LineBreakOrNul => Self::WireInjection { field, value },
            CodecNameFault::SeparatorHead => Self::SeparatorHead { field, value },
            CodecNameFault::Delimiter(ch) => Self::InvalidCharInName { field, ch, value },
        }
    }

    /// `value` refused as an fmtp over `fault`.
    pub(crate) fn refused_fmtp(fault: FmtpFault, value: impl Into<String>) -> Self {
        match fault {
            FmtpFault::LineBreakOrNul => Self::wire_injection("fmtp", value),
            FmtpFault::At => Self::AtInFmtp(value.into()),
            FmtpFault::DotWithoutModname => Self::DotInFmtpWithoutModname(value.into()),
        }
    }

    /// Construct an [`InvalidCodecName`](CodecStringError::InvalidCodecName) error.
    pub(crate) fn invalid_codec_name(value: impl Into<String>) -> Self {
        Self::InvalidCodecName(value.into())
    }

    /// Construct a [`WireInjection`](CodecStringError::WireInjection) error.
    pub(crate) fn wire_injection(field: impl Into<String>, value: impl Into<String>) -> Self {
        Self::WireInjection {
            field: field.into(),
            value: value.into(),
        }
    }

    /// Construct a [`QualifierParseError`](CodecStringError::QualifierParseError) error.
    pub(crate) fn qualifier_parse_error(raw: impl Into<String>, fault: QualifierFault) -> Self {
        Self::QualifierParseError {
            raw: raw.into(),
            fault,
        }
    }

    /// Construct a [`MultipleEntries`](CodecStringError::MultipleEntries) error.
    pub(crate) fn multiple_entries(value: impl Into<String>) -> Self {
        Self::MultipleEntries(value.into())
    }

    /// Construct a [`TooManyEntries`](CodecStringError::TooManyEntries) error.
    pub(crate) fn too_many_entries(entries: usize, limit: usize) -> Self {
        Self::TooManyEntries { entries, limit }
    }
}

impl fmt::Display for CodecStringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AtInFmtp(v) => write!(
                f,
                "format-parameter value ({} bytes) contains '@': the '@' split precedes the \
                 '~' split, so it would be read as a qualifier rather than fmtp content",
                v.len()
            ),
            Self::DotInFmtpWithoutModname(v) => write!(
                f,
                "format-parameter value ({} bytes) contains '.' with no module prefix: the \
                 first dot becomes the module-name boundary and the codec would be silently \
                 dropped",
                v.len()
            ),
            Self::InvalidCodecName(v) => {
                write!(f, "invalid or empty codec name ({} bytes)", v.len())
            }
            Self::WireInjection { field, value } => write!(
                f,
                "field {field:?} ({} bytes) contains a line break or a NUL: it would end \
                 the ESL command or the switch's string early",
                value.len()
            ),
            Self::QualifierParseError { raw, fault } => write!(
                f,
                "codec-string qualifier {raw:?} could not be parsed: {fault}"
            ),
            Self::InvalidCharInName { field, ch, value } => write!(
                f,
                "field {field:?} ({} bytes) contains {ch:?}: names and module names are \
                 emitted unescaped, so grammar delimiters (`,`, `@`, `~`, `.`, `'`, `\\`, \
                 whitespace) would corrupt the codec-string on re-parse",
                value.len()
            ),
            Self::MultipleEntries(v) => write!(
                f,
                "input {v:?} contains multiple comma-separated entries where a single \
                 CodecStringEntry was expected"
            ),
            Self::TooManyEntries { entries, limit } => write!(
                f,
                "{entries} codec-string entries exceeds the {limit} FreeSWITCH parses; \
                 the rest would be dropped with no log"
            ),
            Self::SeparatorHead { field, value } => write!(
                f,
                "field {field:?} ({} bytes) opens with '^^', which the switch reads as \
                 naming the codec string's separator",
                value.len()
            ),
            Self::EmptyModname => f.write_str("the module name is empty"),
            Self::EntryTooLong { index, len, limit } => write!(
                f,
                "codec-string entry {index} is {len} bytes long, past the {limit} \
                 FreeSWITCH reads; the rest would be cut with no log"
            ),
            Self::IndexOutOfBounds { index, len } => write!(
                f,
                "cannot insert at index {index} of a codec string of {len} entries"
            ),
        }
    }
}

impl std::error::Error for CodecStringError {}

/// A payload type present in an `m=` format list that cannot be named.
///
/// This occurs when a payload type has no `a=rtpmap` and is not one of the
/// static payload types sofia names. Dropping it silently would be
/// indistinguishable from the peer never having offered it, so it is surfaced
/// as data rather than an error.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnmappedPayload {
    /// The payload type number from the `m=` format list.
    pub payload_type: u8,
    /// The media type of the section where this payload type appeared.
    pub media_type: SdpMediaType,
}

impl UnmappedPayload {
    /// Records a dynamic payload type that has no `a=rtpmap` and no static-table entry.
    pub(crate) fn new(payload_type: u8, media_type: SdpMediaType) -> Self {
        Self {
            payload_type,
            media_type,
        }
    }
}

impl fmt::Display for UnmappedPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "payload type {} in ", self.payload_type)?;
        match &self.media_type {
            SdpMediaType::Other(peer) => {
                write!(f, "a section of unknown type ({} bytes)", peer.len())?
            }
            known => write!(f, "{known} section")?,
        }
        f.write_str(" has no rtpmap and is not a static type")
    }
}

/// What [`CodecString::parse_lenient`](super::CodecString::parse_lenient) read past.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecStringWarning {
    /// A qualifier could not be read and is omitted from its entry.
    ///
    /// The strict parse ([`FromStr`](std::str::FromStr)) refuses the string instead, with
    /// [`CodecStringError::QualifierParseError`].
    #[non_exhaustive]
    QualifierSkipped {
        /// The qualifier part as written.
        raw: String,
        /// Why it could not be read.
        fault: QualifierFault,
    },
    /// The string holds more comma-separated slots than FreeSWITCH reads.
    ///
    /// Every entry parsed is returned; the switch itself keeps only the first
    /// `limit` slots (`switch_types.h:595`), empty ones included, and loses the
    /// rest with no log.
    #[non_exhaustive]
    Truncated {
        /// How many comma-separated slots the input carried.
        entries: usize,
        /// The cap, [`CodecString::MAX_SWITCH_ENTRIES`](super::CodecString::MAX_SWITCH_ENTRIES).
        limit: usize,
    },
}

impl fmt::Display for CodecStringWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QualifierSkipped { raw, fault } => write!(
                f,
                "a codec-string qualifier ({} bytes) was skipped during lenient parse: \
                 {fault}",
                raw.len()
            ),
            Self::Truncated { entries, limit } => write!(
                f,
                "codec string carries {entries} comma-separated slots; FreeSWITCH keeps \
                 the first {limit} and drops the rest with no log"
            ),
        }
    }
}

/// A recoverable oddity recorded while parsing an SDP or building a codec string from one,
/// rather than failed on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SdpWarning {
    /// A numeric attribute or fmtp parameter does not read as a positive integer.
    ///
    /// FreeSWITCH's `atoi` accepts `"abc"` as 0 and treats 0 as "not set".
    /// A strict parser records this as a warning rather than hard-failing so
    /// the session is not dropped over a cosmetic attribute.
    #[non_exhaustive]
    UnparseableNumericAttribute {
        /// The attribute name, e.g. `"ptime"` or `"maxptime"`, or `"fmtp "` and the name of a
        /// parameter in an `a=fmtp`.
        attribute: String,
        /// The raw on-wire value that could not be parsed.
        raw_value: String,
        /// The byte offset of the attribute's line, the `a=fmtp` line for a parameter.
        offset: usize,
    },
    /// A codec's fmtp could not be embedded in the codec-string entry and was cleared.
    ///
    /// Occurs when the offer's `a=fmtp` value contains characters that are unrepresentable
    /// in the codec-string format (e.g. a dotted fmtp like `br=13.2-24.4` against a bare
    /// policy entry that has no module prefix). The codec entry is still emitted; only the
    /// fmtp qualifier is absent. The original fmtp is preserved here for inspection, and
    /// for a caller that can answer [`FmtpFault::DotWithoutModname`] with a module name.
    #[non_exhaustive]
    FmtpUnrepresentable {
        /// The codec name for which fmtp could not be embedded.
        codec_name: String,
        /// The fmtp value that could not be represented.
        fmtp: String,
        /// Why it could not be embedded.
        fault: FmtpFault,
    },
    /// An offered codec's `a=rtpmap` encoding name cannot be represented as a
    /// codec-string entry at all, and the codec was skipped.
    ///
    /// [`CodecNameFault`] says why. Unlike
    /// [`FmtpUnrepresentable`](SdpWarning::FmtpUnrepresentable), there is no entry to fall
    /// back to — the whole codec is dropped, narrowing the emitted list. Distinct from
    /// [`UnmappedPayload`]: that payload type had no rtpmap name whatsoever, whereas this
    /// one has a name that simply cannot survive the codec-string grammar.
    #[non_exhaustive]
    CodecNameUnrepresentable {
        /// The raw, unrepresentable encoding name from `a=rtpmap`.
        codec_name: String,
        /// Why it could not be embedded.
        fault: CodecNameFault,
    },
    /// FreeSWITCH's SDP parser refuses this offer, so the switch derives no codecs from it.
    ///
    /// Only the first refusal is reported: the switch's parse ends there.
    #[non_exhaustive]
    SwitchRejects {
        /// What the switch's parser refuses.
        reason: SwitchRejection,
        /// The byte offset of the line it refuses at, `None` for a line missing from the offer.
        offset: Option<usize>,
    },
    /// The switch's SDP parser ends at this byte, so nothing from here on reached it.
    ///
    /// It ends at a line of at most one character after leading spaces and tabs, or at a NUL;
    /// `&sdp[..offset]` is what it read, and parsing that prefix gives the switch's view.
    #[non_exhaustive]
    SwitchStopsReading {
        /// The byte offset where the switch's parse ends.
        offset: usize,
    },
    /// The switch drops this `a=rtpmap` or `a=fmtp`: its payload type is unreadable.
    #[non_exhaustive]
    PayloadAttributeIgnored {
        /// The byte offset of the attribute's line.
        offset: usize,
    },
    /// An `a=rtpmap` channel count past `u32::MAX`, recorded as 0.
    ///
    /// The switch reads the field with C's `atoi`, which the C standard leaves undefined on
    /// overflow: what the switch then matches against depends on its C library.
    #[non_exhaustive]
    RtpmapChannelsOverflow {
        /// The byte offset of the attribute's line.
        offset: usize,
    },
}

/// Why FreeSWITCH's SDP parser refuses an offer, as sofia-sip's `sdp_parse` decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SwitchRejection {
    /// A session-level line that is not key=value or has a key longer than one character.
    BadLine,
    /// A session-level key the parser does not know.
    UnknownField,
    /// `r=` with no earlier `t=`.
    RepeatWithoutTime,
    /// `z=` with no `t=` since the last `z=`.
    ZoneWithoutTime,
    /// An `a=` line whose name has no token characters.
    InvalidAttributeName,
    /// An `m=` line whose media, port or proto cannot be read.
    InvalidMediaLine,
    /// An RTP format that is not a number below 128.
    InvalidRtpFormat,
    /// An `a=rtpmap` with no readable clock rate.
    InvalidRtpmap,
    /// No `o=` line.
    MissingOrigin,
    /// A section with a nonzero port and no `c=` on it or at session level.
    MissingConnection,
}

impl fmt::Display for SwitchRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadLine => "a session-level line is not key=value with a one-character key",
            Self::UnknownField => "a session-level line has a key the parser does not know",
            Self::RepeatWithoutTime => "r= comes before any t=",
            Self::ZoneWithoutTime => "z= has no t= since the last z=",
            Self::InvalidAttributeName => "an a= line has no attribute name",
            Self::InvalidMediaLine => "an m= line's media, port or proto cannot be read",
            Self::InvalidRtpFormat => "an RTP format is not a number below 128",
            Self::InvalidRtpmap => "an a=rtpmap has no readable clock rate",
            Self::MissingOrigin => "there is no o= line",
            Self::MissingConnection => "a live section has no c= on it or at session level",
        })
    }
}

impl SdpWarning {
    /// Construct an [`UnparseableNumericAttribute`](SdpWarning::UnparseableNumericAttribute) warning.
    pub(crate) fn unparseable_numeric_attribute(
        attribute: impl Into<String>,
        raw_value: impl Into<String>,
        offset: usize,
    ) -> Self {
        Self::UnparseableNumericAttribute {
            attribute: attribute.into(),
            raw_value: raw_value.into(),
            offset,
        }
    }

    /// Construct an [`FmtpUnrepresentable`](SdpWarning::FmtpUnrepresentable) warning.
    pub(crate) fn fmtp_unrepresentable(
        codec_name: impl Into<String>,
        fmtp: impl Into<String>,
        fault: FmtpFault,
    ) -> Self {
        Self::FmtpUnrepresentable {
            codec_name: codec_name.into(),
            fmtp: fmtp.into(),
            fault,
        }
    }

    /// Construct a [`CodecNameUnrepresentable`](SdpWarning::CodecNameUnrepresentable) warning.
    pub(crate) fn codec_name_unrepresentable(
        codec_name: impl Into<String>,
        fault: CodecNameFault,
    ) -> Self {
        Self::CodecNameUnrepresentable {
            codec_name: codec_name.into(),
            fault,
        }
    }
}

impl fmt::Display for SdpWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnparseableNumericAttribute {
                attribute,
                raw_value,
                offset,
            } => write!(
                f,
                "a={attribute} value ({} bytes) at byte {offset} is not a valid positive \
                 integer; treated as not set",
                raw_value.len()
            ),
            Self::FmtpUnrepresentable {
                codec_name,
                fmtp,
                fault,
            } => write!(
                f,
                "the a=fmtp ({} bytes) of an offered codec ({} bytes) could not be embedded \
                 in the codec-string entry and was cleared: it {fault}",
                fmtp.len(),
                codec_name.len()
            ),
            Self::CodecNameUnrepresentable { codec_name, fault } => write!(
                f,
                "an offered codec name ({} bytes) cannot be a codec-string entry and was \
                 skipped: it {fault}",
                codec_name.len()
            ),
            Self::SwitchRejects {
                reason,
                offset: Some(offset),
            } => write!(f, "FreeSWITCH refuses this SDP at byte {offset}: {reason}"),
            Self::SwitchRejects {
                reason,
                offset: None,
            } => write!(f, "FreeSWITCH refuses this SDP: {reason}"),
            Self::SwitchStopsReading { offset } => write!(
                f,
                "FreeSWITCH stops reading this SDP at byte {offset}; nothing after it \
                 reached the switch"
            ),
            Self::PayloadAttributeIgnored { offset } => write!(
                f,
                "the payload attribute at byte {offset} has an unreadable payload type; \
                 FreeSWITCH drops it"
            ),
            Self::RtpmapChannelsOverflow { offset } => write!(
                f,
                "the a=rtpmap at byte {offset} has a channel count past u32, recorded as 0; \
                 FreeSWITCH reads it as its C library's atoi decides"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdp::codec::SdpMediaType;

    // --- SdpCodecError ---

    #[test]
    fn parse_failure_display_leaves_the_fault_to_its_source() {
        use std::fmt;

        #[derive(Debug)]
        struct DummyErr;
        impl fmt::Display for DummyErr {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("no version line")
            }
        }
        impl std::error::Error for DummyErr {}

        let e = SdpCodecError::parse_failure(DummyErr);
        assert!(
            !e.to_string()
                .contains("no version line"),
            "{e}"
        );
    }

    #[test]
    fn sdp_codec_error_source_preserved() {
        use std::fmt;

        #[derive(Debug)]
        struct Root;
        impl fmt::Display for Root {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("root cause")
            }
        }
        impl std::error::Error for Root {}

        let e = SdpCodecError::parse_failure(Root);
        let src = std::error::Error::source(&e).expect("source must be present");
        assert_eq!(src.to_string(), "root cause");
    }

    // --- CodecStringError ---

    #[test]
    fn codec_string_error_at_in_fmtp() {
        let e = CodecStringError::refused_fmtp(FmtpFault::At, "br=13.2@24.4");
        let msg = e.to_string();
        assert!(msg.contains('@'));
        assert!(msg.contains("qualifier"));
    }

    #[test]
    fn codec_string_error_dot_in_fmtp_without_module() {
        let e = CodecStringError::refused_fmtp(FmtpFault::DotWithoutModname, "br=13.2-24.4");
        let msg = e.to_string();
        assert!(msg.contains('.'));
        assert!(msg.contains("silently dropped"));
    }

    #[test]
    fn codec_string_error_invalid_codec_name() {
        let e = CodecStringError::invalid_codec_name("");
        let msg = e.to_string();
        assert!(msg.contains("invalid or empty codec name"));
    }

    #[test]
    fn codec_string_error_wire_injection() {
        let e = CodecStringError::wire_injection("name", "bad\ncodec");
        let msg = e.to_string();
        assert!(msg.contains("line break"));
        assert!(msg.contains("name"));
    }

    // --- UnmappedPayload ---

    #[test]
    fn unmapped_payload_accessors() {
        let u = UnmappedPayload::new(99, SdpMediaType::Audio);
        assert_eq!(u.payload_type, 99);
        assert_eq!(u.media_type, SdpMediaType::Audio);
    }

    #[test]
    fn unmapped_payload_display() {
        let u = UnmappedPayload::new(99, SdpMediaType::Video);
        let msg = u.to_string();
        assert!(msg.contains("99"));
        assert!(msg.contains("video") || msg.contains("Video"));
    }

    #[test]
    fn an_unmapped_payload_names_a_peers_media_type_by_length() {
        let msg = UnmappedPayload::new(99, SdpMediaType::Other("sekret".into())).to_string();
        assert!(!msg.contains("sekret"), "{msg}");
        assert!(msg.contains("6 bytes"), "{msg}");
    }

    // --- SdpWarning ---

    #[test]
    fn warnings_name_fields_and_lengths_not_peer_values() {
        let cases = [
            (
                SdpWarning::unparseable_numeric_attribute("maxptime", "abcdef", 42).to_string(),
                "byte 42",
                "abcdef",
            ),
            (
                SdpWarning::fmtp_unrepresentable(
                    "EVS",
                    "br=13.2-24.4",
                    FmtpFault::DotWithoutModname,
                )
                .to_string(),
                "12 bytes",
                "br=13.2-24.4",
            ),
            (
                SdpWarning::codec_name_unrepresentable("bad,name", CodecNameFault::Delimiter(','))
                    .to_string(),
                "8 bytes",
                "bad,name",
            ),
            (
                CodecStringWarning::QualifierSkipped {
                    raw: "sekret".to_owned(),
                    fault: QualifierFault::NoLetter,
                }
                .to_string(),
                "6 bytes",
                "sekret",
            ),
        ];
        for (msg, expected, forbidden) in cases {
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains(forbidden), "warning quoted its input: {msg}");
        }
    }

    /// What the SDP builders refuse is the peer's text, reached here through every fault a codec
    /// name or an fmtp can carry.
    #[test]
    fn an_error_over_an_offered_codec_names_the_field_and_length_not_the_value() {
        use crate::sdp::{CodecStringOptions, SdpCodec};

        let options = CodecStringOptions::audio().with_fmtp(true);
        let refusal = |name: &str, fmtp: &str| {
            let codec = SdpCodec::new(SdpMediaType::Audio, 96, name, 8000).with_fmtp(fmtp);
            options
                .sdp_codec_to_entry(&codec)
                .unwrap_err()
                .to_string()
        };
        for name in ["sekret,x", "sekret\0x", "sekret x", "^^sekret"] {
            let shown = refusal(name, "");
            assert!(!shown.contains("sekret"), "{name:?}: {shown}");
            assert!(shown.contains("8 bytes"), "{name:?}: {shown}");
            assert!(shown.contains("name"), "{name:?}: {shown}");
        }
        for fmtp in ["sekret=a@b", "sekret=1.2", "sekret=\nab"] {
            let shown = refusal("x", fmtp);
            assert!(!shown.contains("sekret"), "{fmtp:?}: {shown}");
            assert!(shown.contains("10 bytes"), "{fmtp:?}: {shown}");
        }
    }

    #[test]
    fn switch_warnings_name_the_offset_and_the_reason() {
        let at = SdpWarning::SwitchRejects {
            reason: SwitchRejection::RepeatWithoutTime,
            offset: Some(42),
        }
        .to_string();
        assert!(at.contains("byte 42"), "{at}");
        assert!(
            at.contains(&SwitchRejection::RepeatWithoutTime.to_string()),
            "{at}"
        );
        let missing = SdpWarning::SwitchRejects {
            reason: SwitchRejection::MissingOrigin,
            offset: None,
        }
        .to_string();
        assert!(!missing.contains("byte"), "{missing}");
        let stop = SdpWarning::SwitchStopsReading { offset: 7 }.to_string();
        assert!(stop.contains("byte 7"), "{stop}");
    }
}
