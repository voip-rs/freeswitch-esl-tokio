//! Converts an SDP offer into a FreeSWITCH codec string and models the codec-string grammar.
//!
//! The codec-string grammar is documented in `docs/codec-string-format.md`. This module
//! provides the building blocks needed to derive a codec string from an SDP session
//! description: static payload type resolution, canonical FreeSWITCH encoding
//! name normalization, and static bitrate lookup.
//!
//! Line numbers in this module index FreeSWITCH `v1.11.1`
//! (`c2c59645f6911a76589e5008c4d73349ded44b65`).

mod available;
mod codec;
mod codec_string;
mod codecs;
mod error;
mod num;
mod options;
mod session;
mod static_payload;

pub use available::CodecImplementation;
pub use codec::{
    NonCodecKind, NonCodecPayload, ParseSdpDirectionError, SdpCodec, SdpDirection, SdpMediaType,
};
pub use codec_string::{CodecString, CodecStringEntry};
pub use codecs::{SdpCodecEntry, SdpCodecs, SdpMediaSection, SdpParseOptions};
pub use error::{
    CodecNameFault, CodecStringError, CodecStringWarning, FmtpFault, QualifierFault, SdpCodecError,
    SdpWarning, SwitchRejection, UnmappedPayload,
};
pub use options::CodecStringOptions;
pub use static_payload::{default_ptime, default_rate};
