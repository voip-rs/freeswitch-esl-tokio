//! [`CodecStringEntry`]: a single entry in a FreeSWITCH codec string.
//!
//! Line numbers in this module index FreeSWITCH `v1.11.1`
//! (`c2c59645f6911a76589e5008c4d73349ded44b65`).

use std::fmt;
use std::str::FromStr;

use crate::sdp::error::{CodecNameFault, CodecStringError, FmtpFault};
use crate::sdp::static_payload::{default_ptime, default_rate};
use crate::switch_passes::separate::{escape_inside_token, takes_a_backslash};

use super::parse::{
    normalize_fmtp_trailing_space, parse_entry, split_codec_string, ENTRY_DELIMITER,
};

/// Whether `value` holds a byte that ends the ESL command or the switch's string.
fn breaks_the_wire(value: &str) -> bool {
    value.contains(['\n', '\r', '\0'])
}

/// What stops `value` from standing as a codec name or a module name.
///
/// Names are emitted unescaped, unlike fmtp, so a delimiter in one corrupts the re-parsed form.
pub(crate) fn name_fault(value: &str) -> Option<CodecNameFault> {
    if value.is_empty() {
        Some(CodecNameFault::Empty)
    } else if breaks_the_wire(value) {
        Some(CodecNameFault::LineBreakOrNul)
    } else if value.starts_with("^^") {
        Some(CodecNameFault::SeparatorHead)
    } else {
        value
            .chars()
            .find(|&c| matches!(c, ',' | '@' | '~' | '.' | '\'' | '\\') || c.is_ascii_whitespace())
            .map(CodecNameFault::Delimiter)
    }
}

/// What stops `fmtp` from standing in an entry, with or without a module name on it.
pub(crate) fn fmtp_fault(fmtp: &str, has_modname: bool) -> Option<FmtpFault> {
    if breaks_the_wire(fmtp) {
        Some(FmtpFault::LineBreakOrNul)
    } else if fmtp.contains('@') {
        Some(FmtpFault::At)
    } else if fmtp.contains('.') && !has_modname {
        Some(FmtpFault::DotWithoutModname)
    } else {
        None
    }
}

fn validate_name(name: String) -> Result<String, CodecStringError> {
    match name_fault(&name) {
        Some(fault) => Err(CodecStringError::refused_name(fault, name)),
        None => Ok(name),
    }
}

/// A single entry in a FreeSWITCH codec string.
///
/// All fields are private. Use [`CodecStringEntry::new`] plus the `with_*` builder
/// methods to construct, and the read accessors plus [`Display`](fmt::Display) to
/// inspect and emit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodecStringEntry {
    modname: Option<String>,
    name: String,
    fmtp: Option<String>,
    rate: Option<u32>,
    ptime: Option<u32>,
    bitrate: Option<u32>,
    channels: Option<u32>,
}

impl CodecStringEntry {
    /// Create a new entry with the given codec name.
    ///
    /// Returns [`CodecStringError::InvalidCodecName`] if the name is empty,
    /// [`CodecStringError::WireInjection`] if it contains `\n`, `\r` or NUL,
    /// [`CodecStringError::SeparatorHead`] if it opens with `^^`, or
    /// [`CodecStringError::InvalidCharInName`] if it contains any codec-string
    /// grammar delimiter (`,` `@` `~` `.` `'` `\` or ASCII whitespace).
    pub fn new(name: impl Into<String>) -> Result<Self, CodecStringError> {
        Ok(Self {
            modname: None,
            name: validate_name(name.into())?,
            fmtp: None,
            rate: None,
            ptime: None,
            bitrate: None,
            channels: None,
        })
    }

    /// Set the module prefix (e.g. `"mod_opus"`).
    ///
    /// Returns [`CodecStringError::EmptyModname`] if the value is empty, and otherwise
    /// refuses what [`new`](Self::new) refuses in a codec name.
    pub fn with_modname(mut self, modname: impl Into<String>) -> Result<Self, CodecStringError> {
        self.set_modname(modname)?;
        Ok(self)
    }

    /// Set format parameters (`~fmtp` in the grammar).
    ///
    /// # Errors
    ///
    /// - [`CodecStringError::AtInFmtp`] — `@` is unrepresentable in fmtp (the
    ///   `@` split precedes the `~` split in FreeSWITCH's parser).
    /// - [`CodecStringError::DotInFmtpWithoutModule`] — a `.` in fmtp without a
    ///   module prefix becomes the module-name boundary; the codec is silently
    ///   dropped. Set the module prefix first with [`with_modname`](Self::with_modname).
    /// - [`CodecStringError::WireInjection`] — `\n` and `\r` can inject ESL commands, and a
    ///   NUL ends the string for the switch.
    pub fn with_fmtp(mut self, fmtp: impl Into<String>) -> Result<Self, CodecStringError> {
        self.set_fmtp(fmtp)?;
        Ok(self)
    }

    /// Set the sample rate qualifier (`@<n>h`).
    pub fn with_rate(mut self, rate: u32) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Set the ptime qualifier (`@<n>i`).
    pub fn with_ptime(mut self, ptime: u32) -> Self {
        self.ptime = Some(ptime);
        self
    }

    /// Set the bitrate qualifier (`@<n>b`).
    pub fn with_bitrate(mut self, bitrate: u32) -> Self {
        self.bitrate = Some(bitrate);
        self
    }

    /// Set the channel count qualifier (`@<n>c`).
    ///
    /// FreeSWITCH reads this as `atoi` into a `uint32_t`; the field is `u32` here
    /// to match. [`SdpCodec::channels`](super::super::codec::SdpCodec::channels) stays `Option<u8>` (from `a=rtpmap`, realistically tiny)
    /// and widens losslessly at the merge boundary.
    pub fn with_channels(mut self, channels: u32) -> Self {
        self.channels = Some(channels);
        self
    }

    // --- read accessors ---

    /// The module prefix, if any (e.g. `"mod_opus"`).
    pub fn modname(&self) -> Option<&str> {
        self.modname
            .as_deref()
    }

    /// The codec encoding name (e.g. `"PCMU"`, `"opus"`, `"AMR-WB"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The format parameters, if any.
    pub fn fmtp(&self) -> Option<&str> {
        self.fmtp
            .as_deref()
    }

    /// The sample rate qualifier, if any.
    pub fn rate(&self) -> Option<u32> {
        self.rate
    }

    /// Mutable access to the rate qualifier.
    pub fn rate_mut(&mut self) -> &mut Option<u32> {
        &mut self.rate
    }

    /// The ptime qualifier in milliseconds, if any.
    pub fn ptime(&self) -> Option<u32> {
        self.ptime
    }

    /// Mutable access to the ptime qualifier.
    pub fn ptime_mut(&mut self) -> &mut Option<u32> {
        &mut self.ptime
    }

    /// The bitrate qualifier in bits/s, if any.
    pub fn bitrate(&self) -> Option<u32> {
        self.bitrate
    }

    /// Mutable access to the bitrate qualifier.
    pub fn bitrate_mut(&mut self) -> &mut Option<u32> {
        &mut self.bitrate
    }

    /// The channel count qualifier, if any.
    pub fn channels(&self) -> Option<u32> {
        self.channels
    }

    /// Mutable access to the channel count qualifier.
    pub fn channels_mut(&mut self) -> &mut Option<u32> {
        &mut self.channels
    }

    // --- fallible setters ---
    //
    // The `_mut()` convention applies only to the numeric qualifiers, which carry
    // no invariant to violate.

    /// Set or replace the codec encoding name.
    ///
    /// Returns the same errors as [`new`](Self::new).
    pub fn set_name(&mut self, name: impl Into<String>) -> Result<(), CodecStringError> {
        self.name = validate_name(name.into())?;
        Ok(())
    }

    /// Set or replace the module prefix.
    ///
    /// Returns the same errors as [`with_modname`](Self::with_modname).
    pub fn set_modname(&mut self, modname: impl Into<String>) -> Result<(), CodecStringError> {
        let modname = modname.into();
        if let Some(fault) = name_fault(&modname) {
            return Err(CodecStringError::refused_modname(fault, modname));
        }
        self.modname = Some(modname);
        Ok(())
    }

    /// Set or replace the format parameters (`~fmtp`).
    ///
    /// Returns the same errors as [`with_fmtp`](Self::with_fmtp).
    pub fn set_fmtp(&mut self, fmtp: impl Into<String>) -> Result<(), CodecStringError> {
        let fmtp = normalize_fmtp_trailing_space(fmtp.into());
        let has_modname = self
            .modname
            .is_some();
        if let Some(fault) = fmtp_fault(&fmtp, has_modname) {
            return Err(CodecStringError::refused_fmtp(fault, fmtp));
        }
        self.fmtp = Some(fmtp);
        Ok(())
    }

    /// Clear the format parameters.
    pub fn clear_fmtp(&mut self) {
        self.fmtp = None;
    }

    /// Clear the module prefix.
    ///
    /// Returns [`CodecStringError::DotInFmtpWithoutModule`] if the current fmtp
    /// contains a `.` — removing the prefix would make the entry re-parse with the
    /// dot as the module boundary, silently dropping the codec. The entry is left
    /// unchanged on error.
    pub fn clear_modname(&mut self) -> Result<(), CodecStringError> {
        if let Some(fmtp) = &self.fmtp {
            if let Some(fault) = fmtp_fault(fmtp, false) {
                return Err(CodecStringError::refused_fmtp(fault, fmtp.clone()));
            }
        }
        self.modname = None;
        Ok(())
    }

    /// Clear the rate qualifier.
    ///
    /// Infallible analog to `clear_fmtp`; use to strip a qualifier that matched no
    /// loaded implementation (see [`CodecString::qualified`](super::CodecString::qualified)).
    pub fn clear_rate(&mut self) {
        self.rate = None;
    }

    /// Clear the ptime qualifier.
    ///
    /// Infallible analog to `clear_fmtp`; use to strip a qualifier that matched no
    /// loaded implementation (see [`CodecString::qualified`](super::CodecString::qualified)).
    pub fn clear_ptime(&mut self) {
        self.ptime = None;
    }

    /// Clear the bitrate qualifier.
    ///
    /// Infallible analog to `clear_fmtp`; use to strip a qualifier that matched no
    /// loaded implementation (see [`CodecString::qualified`](super::CodecString::qualified)).
    pub fn clear_bitrate(&mut self) {
        self.bitrate = None;
    }

    /// Clear the channel count qualifier.
    ///
    /// Infallible analog to `clear_fmtp`; use to strip a qualifier that matched no
    /// loaded implementation (see [`CodecString::qualified`](super::CodecString::qualified)).
    pub fn clear_channels(&mut self) {
        self.channels = None;
    }

    /// How many bytes of this entry the switch copies: what [`Display`](fmt::Display) writes,
    /// less the backslashes its split takes off first.
    pub(super) fn switch_len(&self) -> usize {
        let escapes = self
            .fmtp()
            .unwrap_or_default()
            .chars()
            .filter(|&c| takes_a_backslash(c, Some(ENTRY_DELIMITER)))
            .count();
        self.to_string()
            .len()
            - escapes
    }

    /// Drop qualifiers whose value already equals the FreeSWITCH default for this codec
    /// (`default_rate`/`default_ptime`, ported from `switch_core.c:2033-2055`), leaving
    /// bitrate alone. G.722 is exempt entirely.
    ///
    /// **Precondition: only safe on an entry that already matched a loaded
    /// implementation**, e.g. one that survived
    /// [`CodecString::retain_available`](super::CodecString::retain_available) —
    /// stripping compares against a per-name table, not against what an implementation
    /// registered, so it can make an unmatched qualifier start matching. Both that and
    /// the G.722 carve-out are in `docs/codec-string-format.md`.
    pub fn simplify(&mut self) {
        if self
            .name
            .eq_ignore_ascii_case("g722")
        {
            return;
        }
        if self.rate == Some(default_rate(&self.name)) {
            self.rate = None;
        }
        if self.ptime == Some(default_ptime(&self.name)) {
            self.ptime = None;
        }
        if self.channels == Some(1) {
            self.channels = None;
        }
    }
}

impl fmt::Display for CodecStringEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref m) = self.modname {
            write!(f, "{m}.")?;
        }
        write!(f, "{}", self.name)?;
        if let Some(ref fmtp) = self.fmtp {
            write!(f, "~{}", escape_inside_token(fmtp, Some(ENTRY_DELIMITER)))?;
        }
        if let Some(r) = self.rate {
            write!(f, "@{r}h")?;
        }
        if let Some(p) = self.ptime {
            write!(f, "@{p}i")?;
        }
        if let Some(b) = self.bitrate {
            write!(f, "@{b}b")?;
        }
        if let Some(c) = self.channels {
            write!(f, "@{c}c")?;
        }
        Ok(())
    }
}

impl FromStr for CodecStringEntry {
    type Err = CodecStringError;

    /// Parse a single codec-string entry from a string.
    ///
    /// Reuses the same escape/quote-aware split as [`CodecString`](super::CodecString)'s parser, then
    /// delegates to the same single-entry parser. A top-level (unescaped) comma is
    /// [`CodecStringError::MultipleEntries`], not a silent take-first.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let tokens: Vec<String> = split_codec_string(s)?
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect();
        match tokens.len() {
            0 => Err(CodecStringError::invalid_codec_name(s)),
            1 => parse_entry(&tokens[0], None),
            _ => Err(CodecStringError::multiple_entries(s)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::CodecString;
    use super::*;

    // --- modname.name splitting ---

    #[test]
    fn modname_name_split() {
        let cs: CodecString = "mod_opus.opus@48000h@20i"
            .parse()
            .unwrap();
        let e = &cs.entries()[0];
        assert_eq!(e.modname(), Some("mod_opus"));
        assert_eq!(e.name(), "opus");
        assert_eq!(e.rate(), Some(48000));
        assert_eq!(e.ptime(), Some(20));
    }

    // --- name~fmtp splitting ---

    #[test]
    fn name_fmtp_split() {
        let cs: CodecString = "AMR-WB~octet-align=1@16000h@20i"
            .parse()
            .unwrap();
        let e = &cs.entries()[0];
        assert_eq!(e.name(), "AMR-WB");
        assert_eq!(e.fmtp(), Some("octet-align=1"));
        assert_eq!(e.rate(), Some(16000));
        assert_eq!(e.ptime(), Some(20));
    }

    // --- dotted fmtp with module prefix ---

    #[test]
    fn dotted_fmtp_with_modname_roundtrips() {
        let entry = CodecStringEntry::new("EVS")
            .unwrap()
            .with_modname("mod_evs")
            .unwrap()
            .with_fmtp("br=13.2-24.4")
            .unwrap()
            .with_rate(16000)
            .with_ptime(20);
        let s = entry.to_string();
        let cs: CodecString = s
            .parse()
            .unwrap();
        let e = &cs.entries()[0];
        assert_eq!(e.modname(), Some("mod_evs"));
        assert_eq!(e.name(), "EVS");
        assert_eq!(e.fmtp(), Some("br=13.2-24.4"));
        assert_eq!(e.rate(), Some(16000));
        assert_eq!(e.ptime(), Some(20));
    }

    // --- with_fmtp validation ---

    #[test]
    fn fmtp_with_at_is_rejected() {
        let result = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_fmtp("br=13.2@24.4");
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), CodecStringError::AtInFmtp(_)));
    }

    #[test]
    fn fmtp_with_dot_no_module_is_rejected() {
        let result = CodecStringEntry::new("EVS")
            .unwrap()
            .with_fmtp("br=13.2-24.4");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::DotInFmtpWithoutModule(_)
        ));
    }

    #[test]
    fn fmtp_with_dot_and_module_is_accepted() {
        let result = CodecStringEntry::new("EVS")
            .unwrap()
            .with_modname("mod_evs")
            .unwrap()
            .with_fmtp("br=13.2-24.4");
        assert!(result.is_ok());
    }

    #[test]
    fn fmtp_with_newline_is_rejected() {
        let result = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_fmtp("mode=20\n");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::WireInjection { .. }
        ));
    }

    #[test]
    fn fmtp_with_cr_is_rejected() {
        let result = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_fmtp("mode=20\r");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::WireInjection { .. }
        ));
    }

    // --- fmtp trailing whitespace normalization ---

    #[test]
    fn with_fmtp_strips_trailing_space() {
        let entry = CodecStringEntry::new("AMR")
            .unwrap()
            .with_fmtp("octet-align=1 ")
            .unwrap();
        assert_eq!(entry.fmtp(), Some("octet-align=1"));
    }

    #[test]
    fn set_fmtp_strips_trailing_space() {
        let mut entry = CodecStringEntry::new("AMR").unwrap();
        entry
            .set_fmtp("octet-align=1 ")
            .unwrap();
        assert_eq!(entry.fmtp(), Some("octet-align=1"));
    }

    #[test]
    fn fmtp_trailing_space_round_trips_through_display_and_parse() {
        let entry = CodecStringEntry::new("AMR")
            .unwrap()
            .with_fmtp("octet-align=1 ")
            .unwrap();
        let s = entry.to_string();
        let reparsed: CodecString = s
            .parse()
            .unwrap();
        assert_eq!(reparsed.entries()[0].fmtp(), Some("octet-align=1"));
    }

    #[test]
    fn fmtp_interior_whitespace_is_preserved() {
        // Only the trailing run is normalized away; interior whitespace has no
        // grammar meaning of its own but remains opaque byte-string content.
        let entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_fmtp("a=1  b=2")
            .unwrap();
        assert_eq!(entry.fmtp(), Some("a=1  b=2"));
    }

    // --- Display escaping ---

    #[test]
    fn display_escapes_comma_in_fmtp() {
        let entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("mode-set=0,1,2")
            .unwrap();
        let s = entry.to_string();
        assert!(
            s.contains("mode-set=0\\,1\\,2"),
            "commas in fmtp must be escaped as \\,: {s}"
        );
    }

    #[test]
    fn display_escapes_backslash_in_fmtp() {
        let entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("mod_pcmu")
            .unwrap()
            .with_fmtp("x=a\\b")
            .unwrap();
        let s = entry.to_string();
        assert!(
            s.contains("x=a\\\\b"),
            "backslash in fmtp must be escaped as \\\\: {s}"
        );
    }

    #[test]
    fn display_escapes_quote_in_fmtp() {
        let entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("mod_pcmu")
            .unwrap()
            .with_fmtp("x=a'b")
            .unwrap();
        let s = entry.to_string();
        assert!(
            s.contains("x=a\\'b"),
            "quote in fmtp must be escaped as \\': {s}"
        );
    }

    // --- escaped comma round-trips ---

    #[test]
    fn escaped_comma_in_fmtp_roundtrips() {
        let entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("mode-set=0,1,2")
            .unwrap()
            .with_rate(16000)
            .with_ptime(20);
        let s = entry.to_string();
        let cs: CodecString = s
            .parse()
            .unwrap();
        let e = &cs.entries()[0];
        assert_eq!(
            e.fmtp(),
            Some("mode-set=0,1,2"),
            "fmtp must round-trip with commas unescaped: {s}"
        );
    }

    // --- round-trip table ---

    #[test]
    #[allow(clippy::type_complexity)]
    fn round_trip_table() {
        let cases: &[(&str, &dyn Fn(&CodecStringEntry))] = &[
            ("PCMU", &|e| {
                assert_eq!(e.name(), "PCMU");
                assert!(e
                    .modname()
                    .is_none());
                assert!(e
                    .rate()
                    .is_none());
                assert!(e
                    .fmtp()
                    .is_none());
            }),
            ("PCMU@8000h", &|e| {
                assert_eq!(e.name(), "PCMU");
                assert_eq!(e.rate(), Some(8000));
            }),
            ("PCMU@8000h@20i@64000b@1c", &|e| {
                assert_eq!(e.rate(), Some(8000));
                assert_eq!(e.ptime(), Some(20));
                assert_eq!(e.bitrate(), Some(64000));
                assert_eq!(e.channels(), Some(1));
            }),
            ("mod_opus.opus@48000h@20i", &|e| {
                assert_eq!(e.modname(), Some("mod_opus"));
                assert_eq!(e.name(), "opus");
                assert_eq!(e.rate(), Some(48000));
            }),
        ];

        for (input, check) in cases {
            let cs: CodecString = input
                .parse()
                .unwrap_or_else(|e| panic!("parse failed for {input:?}: {e}"));
            assert_eq!(cs.len(), 1, "expected 1 entry for {input:?}");
            let entry = &cs.entries()[0];
            check(entry);
            // Round-trip.
            let displayed = cs.to_string();
            let cs2: CodecString = displayed
                .parse()
                .unwrap_or_else(|e| panic!("re-parse failed for displayed {displayed:?}: {e}"));
            assert_eq!(cs, cs2, "round-trip failed for {input:?}");
        }
    }

    // --- grammar delimiters are rejected in names and modnames ---

    #[test]
    fn name_with_a_grammar_delimiter_is_rejected() {
        // A name is emitted unescaped, so `PC,MU` would re-parse as two entries.
        for name in &[
            "PC,MU",
            "bad@name",
            "bad~name",
            "bad.name",
            "bad\\name",
            "bad'name",
            "bad name",
        ] {
            assert!(
                matches!(
                    CodecStringEntry::new(*name).unwrap_err(),
                    CodecStringError::InvalidCharInName { .. }
                ),
                "{name:?} must be rejected"
            );
        }
    }

    #[test]
    fn modname_with_comma_is_rejected() {
        let result = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("bad,mod");
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::InvalidCharInName { .. }
        ));
    }

    #[test]
    fn set_name_with_delimiter_is_rejected() {
        let mut e = CodecStringEntry::new("PCMU").unwrap();
        assert!(matches!(
            e.set_name("PC,MU")
                .unwrap_err(),
            CodecStringError::InvalidCharInName { .. }
        ));
    }

    #[test]
    fn set_modname_with_delimiter_is_rejected() {
        let mut e = CodecStringEntry::new("PCMU").unwrap();
        assert!(matches!(
            e.set_modname("bad@mod")
                .unwrap_err(),
            CodecStringError::InvalidCharInName { .. }
        ));
    }

    // As the string's first entry, such a name is a `^^` head to the switch's split.
    #[test]
    fn a_name_or_module_opening_with_a_caret_pair_is_refused() {
        for text in ["^^1x", "^^", "^^:"] {
            assert!(CodecStringEntry::new(text).is_err(), "name {text:?}");
            let mut entry = CodecStringEntry::new("PCMU").unwrap();
            assert!(
                entry
                    .set_name(text)
                    .is_err(),
                "set_name {text:?}"
            );
            assert!(
                entry
                    .set_modname(text)
                    .is_err(),
                "module {text:?}"
            );
            assert_eq!(entry.to_string(), "PCMU");
        }
        assert!(CodecStringEntry::new("^x").is_ok());
        assert!(CodecStringEntry::new("x^^").is_ok());
    }

    #[test]
    fn a_nul_is_refused_in_a_name() {
        assert!(CodecStringEntry::new("PC\0MU").is_err());
    }

    #[test]
    fn a_nul_is_refused_in_a_module() {
        let entry = CodecStringEntry::new("PCMU").unwrap();
        assert!(entry
            .with_modname("mod\0x")
            .is_err());
    }

    #[test]
    fn a_nul_is_refused_in_an_fmtp() {
        let entry = CodecStringEntry::new("PCMU").unwrap();
        assert!(entry
            .with_fmtp("mode=0\0,1")
            .is_err());
    }

    // The switch looks an empty module name up like any other, finds none and drops the entry.
    #[test]
    fn an_empty_module_is_refused() {
        assert!(CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("")
            .is_err());
        assert!(".PCMU"
            .parse::<CodecStringEntry>()
            .is_err());
    }

    // Real FreeSWITCH codec names must still pass validation.
    #[test]
    fn real_codec_names_accepted() {
        for name in &[
            "PCMU",
            "PCMA",
            "G722",
            "AMR-WB",
            "AMR",
            "opus",
            "telephone-event",
            "G7221",
            "H263-1998",
        ] {
            assert!(
                CodecStringEntry::new(*name).is_ok(),
                "real codec name {name:?} must be accepted"
            );
        }
    }

    // --- name+fmtp and name+fmtp+qualifiers ---

    #[test]
    fn name_fmtp_no_qualifiers_roundtrip() {
        let entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("octet-align=1")
            .unwrap();
        let s = entry.to_string();
        let cs: CodecString = s
            .parse()
            .unwrap();
        assert_eq!(cs.entries()[0].fmtp(), Some("octet-align=1"));
        assert!(cs.entries()[0]
            .rate()
            .is_none());
    }

    #[test]
    fn name_fmtp_with_qualifiers_roundtrip() {
        let entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("octet-align=1")
            .unwrap()
            .with_rate(16000)
            .with_ptime(20);
        let s = entry.to_string();
        let cs: CodecString = s
            .parse()
            .unwrap();
        let e = &cs.entries()[0];
        assert_eq!(e.fmtp(), Some("octet-align=1"));
        assert_eq!(e.rate(), Some(16000));
        assert_eq!(e.ptime(), Some(20));
    }

    // --- a parsed fmtp goes through the same validation as a set one ---

    #[test]
    fn parse_entry_fmtp_with_newline_is_rejected() {
        let result: Result<CodecString, _> = "AMR-WB~mode=0\n".parse();
        assert!(
            result.is_err(),
            "parsed fmtp containing \\n must be rejected"
        );
    }

    #[test]
    fn parse_entry_fmtp_with_cr_is_rejected() {
        let result: Result<CodecString, _> = "AMR-WB~mode=0\r".parse();
        assert!(
            result.is_err(),
            "parsed fmtp containing \\r must be rejected"
        );
    }

    // --- the setters validate, and leave the entry unchanged when they refuse ---

    #[test]
    fn set_fmtp_with_at_is_rejected() {
        let mut entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("mod_pcmu")
            .unwrap();
        assert!(matches!(
            entry
                .set_fmtp("br=13.2@24.4")
                .unwrap_err(),
            CodecStringError::AtInFmtp(_)
        ));
    }

    #[test]
    fn set_fmtp_with_newline_is_rejected() {
        let mut entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_modname("mod_pcmu")
            .unwrap();
        assert!(matches!(
            entry
                .set_fmtp("mode=0\n")
                .unwrap_err(),
            CodecStringError::WireInjection { .. }
        ));
    }

    #[test]
    fn set_name_empty_is_rejected() {
        let mut entry = CodecStringEntry::new("PCMU").unwrap();
        assert!(entry
            .set_name("")
            .is_err());
    }

    #[test]
    fn clear_modname_with_dotted_fmtp_is_rejected() {
        let mut entry = CodecStringEntry::new("EVS")
            .unwrap()
            .with_modname("mod_evs")
            .unwrap()
            .with_fmtp("br=13.2-24.4")
            .unwrap();
        let result = entry.clear_modname();
        assert!(result.is_err());
        assert_eq!(
            entry.modname(),
            Some("mod_evs"),
            "entry must be left unchanged after failed clear_modname"
        );
    }

    #[test]
    fn clear_modname_with_dotless_fmtp_is_ok() {
        let mut entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("octet-align=1")
            .unwrap();
        assert!(entry
            .clear_modname()
            .is_ok());
        assert!(entry
            .modname()
            .is_none());
    }

    // --- a channel count wider than a u8 ---

    #[test]
    fn channels_above_u8_are_not_truncated() {
        // FreeSWITCH reads the qualifier with atoi into a uint32_t; 300 must stay 300.
        let cs: CodecString = "PCMU@300c"
            .parse()
            .unwrap();
        assert_eq!(cs.entries()[0].channels(), Some(300));
    }

    #[test]
    fn with_channels_accepts_u32() {
        let entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_channels(300_u32);
        assert_eq!(entry.channels(), Some(300));
    }

    #[test]
    fn channels_roundtrip() {
        let entry = CodecStringEntry::new("PCMU")
            .unwrap()
            .with_channels(300_u32)
            .with_rate(8000);
        let s = entry.to_string();
        let cs: CodecString = s
            .parse()
            .unwrap();
        assert_eq!(cs.entries()[0].channels(), Some(300));
    }

    // --- FromStr for a single entry ---

    #[test]
    fn entry_from_str_basic_roundtrip() {
        let s = "PCMU@8000h@20i@64000b@1c";
        let entry: CodecStringEntry = s
            .parse()
            .unwrap();
        assert_eq!(entry.name(), "PCMU");
        assert_eq!(entry.rate(), Some(8000));
        assert_eq!(entry.ptime(), Some(20));
        assert_eq!(entry.bitrate(), Some(64000));
        assert_eq!(entry.channels(), Some(1));
        assert_eq!(entry.to_string(), s);
    }

    #[test]
    fn entry_from_str_escaped_comma_fmtp_roundtrip() {
        let entry = CodecStringEntry::new("AMR-WB")
            .unwrap()
            .with_modname("mod_amrwb")
            .unwrap()
            .with_fmtp("mode-set=0,1,2")
            .unwrap()
            .with_rate(16000)
            .with_ptime(20);
        let s = entry.to_string();
        let parsed: CodecStringEntry = s
            .parse()
            .unwrap();
        assert_eq!(parsed, entry);
    }

    #[test]
    fn entry_from_str_comma_is_error() {
        let result = "PCMU,PCMA".parse::<CodecStringEntry>();
        assert!(
            result.is_err(),
            "top-level comma must be an error for single-entry FromStr"
        );
        assert!(
            matches!(result.unwrap_err(), CodecStringError::MultipleEntries(_)),
            "error must be MultipleEntries"
        );
    }

    // --- clearing a qualifier ---

    #[test]
    #[allow(clippy::type_complexity)]
    fn clear_methods_drop_their_qualifier() {
        let cases: &[(&str, &dyn Fn(&mut CodecStringEntry))] = &[
            ("PCMU@8000h", &|e| e.clear_rate()),
            ("PCMU@20i", &|e| e.clear_ptime()),
            ("PCMU@64000b", &|e| e.clear_bitrate()),
            ("PCMU@1c", &|e| e.clear_channels()),
        ];
        for (input, clear) in cases {
            let mut entry: CodecStringEntry = input
                .parse()
                .unwrap();
            assert_eq!(entry.to_string(), *input);
            clear(&mut entry);
            assert_eq!(entry.to_string(), "PCMU", "{input:?} was not cleared");
        }
    }

    // --- simplify() ---

    #[test]
    fn simplify_pcmu_full_qualifiers() {
        let mut e: CodecStringEntry = "PCMU@8000h@20i@1c"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "PCMU");
    }

    #[test]
    fn simplify_opus_default_qualifiers() {
        let mut e: CodecStringEntry = "opus@48000h@20i"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "opus");
    }

    #[test]
    fn simplify_ilbc_default_30ms() {
        let mut e: CodecStringEntry = "iLBC@8000h@30i"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "iLBC");
    }

    #[test]
    fn simplify_amr_nondefault_ptime_survives() {
        // AMR@8000h@40i: rate 8000 is default (cleared), ptime 40 ≠ 20 (kept).
        let mut e: CodecStringEntry = "AMR@8000h@40i"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "AMR@40i");
    }

    #[test]
    fn simplify_g722_exempt() {
        // G.722 uses samples_per_second=16000 in the matching pass but default_rate=8000;
        // simplifying would silently change which implementation is selected.
        let mut e: CodecStringEntry = "G722@8000h@20i"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "G722@8000h@20i");
    }

    #[test]
    fn simplify_bitrate_not_touched() {
        // Bitrate has no default function; it survives simplification.
        let mut e: CodecStringEntry = "PCMU@64000b"
            .parse()
            .unwrap();
        e.simplify();
        assert_eq!(e.to_string(), "PCMU@64000b");
    }
}
