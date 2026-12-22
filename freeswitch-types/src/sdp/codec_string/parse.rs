//! Entry split and single-entry parser shared by [`CodecString`] and [`CodecStringEntry`].
//!
//! Line numbers in this module index FreeSWITCH `v1.11.1`
//! (`c2c59645f6911a76589e5008c4d73349ded44b65`).

use crate::sdp::error::{CodecStringError, CodecStringWarning, QualifierFault};
use crate::sdp::num::atoi_prefix;
use crate::switch_passes::separate::separate_string;

use super::entry::CodecStringEntry;
use super::CodecString;

/// Inner parser shared by [`FromStr`] (strict, `warnings = None`) and
/// [`CodecString::parse_lenient`] (lenient, `warnings = Some`).
pub(super) fn parse_codec_string_inner(
    s: &str,
    mut warnings: Option<&mut Vec<CodecStringWarning>>,
) -> Result<CodecString, CodecStringError> {
    let tokens = split_codec_string(s)?;
    if tokens.len() > CodecString::MAX_SWITCH_ENTRIES {
        match warnings.as_deref_mut() {
            None => {
                return Err(CodecStringError::too_many_entries(
                    tokens.len(),
                    CodecString::MAX_SWITCH_ENTRIES,
                ))
            }
            Some(acc) => acc.push(CodecStringWarning::Truncated {
                entries: tokens.len(),
                limit: CodecString::MAX_SWITCH_ENTRIES,
            }),
        }
    }

    let mut entries = Vec::new();
    for token in tokens {
        if token.is_empty() {
            continue;
        }
        entries.push(parse_entry(&token, warnings.as_deref_mut())?);
    }
    Ok(CodecString::from_entries(entries))
}

/// Strip trailing spaces from an fmtp value at the point it's set.
///
/// `cleanup_separated_string` (`switch_utils.c:2702`) strips a trailing SP run
/// from the codec-string token regardless of what this layer does — normalizing
/// here means a directly-constructed entry and a round-tripped one compare equal
/// in [`CodecString::dedup`]. Only SP is stripped, matching the C (which never
/// special-cases HTAB).
pub(super) fn normalize_fmtp_trailing_space(fmtp: String) -> String {
    let trimmed = fmtp.trim_end_matches(' ');
    if trimmed.len() == fmtp.len() {
        fmtp
    } else {
        trimmed.to_string()
    }
}

/// What separates codec-string entries.
pub(super) const ENTRY_DELIMITER: char = ',';

/// Split a codec string into cleaned entry tokens, as `switch_separate_string(…, ',', …)` does,
/// a `^^` head naming another separator included.
///
/// A NUL, where the switch's string ends, is [`CodecStringError::WireInjection`].
pub(super) fn split_codec_string(s: &str) -> Result<Vec<String>, CodecStringError> {
    if s.contains('\0') {
        return Err(CodecStringError::wire_injection("codec string", s));
    }
    Ok(separate_string(s, ENTRY_DELIMITER))
}

/// Parse one codec-string entry token (after comma-splitting and unescaping).
///
/// `warnings = None` → strict: qualifier errors are returned as `Err`.
/// `warnings = Some(acc)` → lenient: qualifier errors are pushed to `acc` and the
/// qualifier is unset on the entry.
pub(super) fn parse_entry(
    token: &str,
    mut warnings: Option<&mut Vec<CodecStringWarning>>,
) -> Result<CodecStringEntry, CodecStringError> {
    // `has_at` separates no `@` at all from a trailing one, which yields the same
    // empty remainder but is an empty qualifier part, like `@@`.
    let (name_seg, qualifier_str, has_at) = match token.split_once('@') {
        Some((n, q)) => (n, q, true),
        None => (token, "", false),
    };

    let qualifiers: Vec<&str> = if has_at {
        qualifier_str
            .split('@')
            .collect()
    } else {
        Vec::new()
    };

    // The `.` split precedes the `~` split, as it does in the C.
    let (modname, name_and_fmtp) = match name_seg.split_once('.') {
        Some((m, rest)) => (Some(m.to_string()), rest),
        None => (None, name_seg),
    };

    let (name, fmtp_raw) = match name_and_fmtp.split_once('~') {
        Some((n, f)) => (n.to_string(), Some(f.to_string())),
        None => (name_and_fmtp.to_string(), None),
    };

    // Route through the validated builders so every construction path enforces
    // the same invariants (newline rejection, fmtp delimiter checks).
    let mut entry = CodecStringEntry::new(name)?;
    if let Some(m) = modname {
        entry = entry.with_modname(m)?;
    }
    if let Some(f) = fmtp_raw {
        entry = entry.with_fmtp(f)?;
    }

    for part in &qualifiers {
        apply_qualifier_part(&mut entry, part, warnings.as_deref_mut())?;
    }

    Ok(entry)
}

/// Which field a `@`-delimited part sets.
#[derive(Debug, Clone, Copy)]
enum Qualifier {
    Ptime,
    Rate,
    Bitrate,
    Channels,
}

/// Scan a part for its qualifier letter in FreeSWITCH's own order — `i`, then
/// `k`/`h`, then `b`, then `c` — as a substring search, not a suffix check.
fn classify(part: &str) -> Option<Qualifier> {
    if part.contains('i') {
        Some(Qualifier::Ptime)
    } else if part.contains('h') || part.contains('k') {
        Some(Qualifier::Rate)
    } else if part.contains('b') {
        Some(Qualifier::Bitrate)
    } else if part.contains('c') {
        Some(Qualifier::Channels)
    } else {
        None
    }
}

/// The strict/lenient decision for a qualifier this parser cannot use: strict
/// (`warnings = None`) fails, lenient records the fault.
fn qualifier_fault(
    part: &str,
    fault: QualifierFault,
    warnings: Option<&mut Vec<CodecStringWarning>>,
) -> Result<(), CodecStringError> {
    match warnings {
        None => Err(CodecStringError::qualifier_parse_error(part, fault)),
        Some(acc) => {
            acc.push(CodecStringWarning::QualifierSkipped {
                raw: part.to_owned(),
                fault,
            });
            Ok(())
        }
    }
}

/// Classify one `@`-delimited qualifier part and assign it. An unreadable one unsets the field,
/// as the switch's `atoi` zeroes what an earlier part set.
fn apply_qualifier_part(
    entry: &mut CodecStringEntry,
    part: &str,
    warnings: Option<&mut Vec<CodecStringWarning>>,
) -> Result<(), CodecStringError> {
    let Some(qualifier) = classify(part) else {
        return qualifier_fault(part, QualifierFault::NoLetter, warnings);
    };

    let value = atoi_prefix(part).0;
    *match qualifier {
        Qualifier::Ptime => entry.ptime_mut(),
        Qualifier::Rate => entry.rate_mut(),
        Qualifier::Bitrate => entry.bitrate_mut(),
        Qualifier::Channels => entry.channels_mut(),
    } = value;

    if value.is_some() {
        return Ok(());
    }
    let fault = if part.starts_with(|c: char| c.is_ascii_digit()) {
        QualifierFault::Overflow
    } else {
        QualifierFault::NoDigits
    };
    qualifier_fault(part, fault, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- order-free qualifiers ---

    #[test]
    fn order_free_qualifiers_both_orders() {
        let a: CodecString = "PCMU@20i@8000h"
            .parse()
            .unwrap();
        let b: CodecString = "PCMU@8000h@20i"
            .parse()
            .unwrap();
        assert_eq!(a.entries()[0].name(), "PCMU");
        assert_eq!(b.entries()[0].name(), "PCMU");
        assert_eq!(a.entries()[0].ptime(), b.entries()[0].ptime());
        assert_eq!(a.entries()[0].rate(), b.entries()[0].rate());
        assert_eq!(
            a.entries()[0].ptime(),
            Some(20),
            "ptime must be 20 in both orders"
        );
        assert_eq!(
            a.entries()[0].rate(),
            Some(8000),
            "rate must be 8000 in both orders"
        );
    }

    // --- unknown qualifier letter: strict vs lenient ---

    #[test]
    fn qualifier_with_no_letter_is_strict_error() {
        // In strict mode (FromStr), a qualifier part with no letter (e.g. "999") is
        // a hard parse error: data is silently lost otherwise.
        let result: Result<CodecString, _> = "PCMU@999@8000h".parse();
        assert!(
            result.is_err(),
            "FromStr must be strict: qualifier with no letter must fail"
        );
    }

    #[test]
    fn qualifier_overflow_is_strict_error() {
        // u32::MAX is 4294967295; 9999999999 overflows. Strict mode must fail.
        let result: Result<CodecString, _> = "PCMU@9999999999h".parse();
        assert!(
            result.is_err(),
            "FromStr must be strict: overflow rate qualifier must fail"
        );
    }

    #[test]
    fn qualifier_with_no_letter_lenient_records_warning() {
        // In lenient mode, the qualifier is skipped with a warning.
        let mut warnings = Vec::new();
        let cs = CodecString::parse_lenient("PCMU@999@8000h", &mut warnings).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[0].rate(), Some(8000));
        assert!(
            !warnings.is_empty(),
            "lenient parse must record a warning for the no-letter qualifier"
        );
    }

    #[test]
    fn qualifier_overflow_lenient_records_warning() {
        let mut warnings = Vec::new();
        let cs = CodecString::parse_lenient("PCMU@9999999999h", &mut warnings).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(
            cs.entries()[0].rate(),
            None,
            "overflowed rate must be absent"
        );
        assert!(
            !warnings.is_empty(),
            "lenient parse must record a warning for the overflow"
        );
    }

    #[test]
    fn a_qualifier_reports_the_same_fault_strict_and_lenient() {
        let past_u32 = format!("{}h", u64::from(u32::MAX) + 1);
        for (part, expected) in [
            ("20", QualifierFault::NoLetter),
            ("", QualifierFault::NoLetter),
            ("xh", QualifierFault::NoDigits),
            (past_u32.as_str(), QualifierFault::Overflow),
        ] {
            let input = format!("PCMU@{part}");
            assert_eq!(
                input.parse::<CodecString>(),
                Err(CodecStringError::QualifierParseError {
                    raw: part.to_owned(),
                    fault: expected,
                })
            );
            let mut warnings = Vec::new();
            CodecString::parse_lenient(&input, &mut warnings).unwrap();
            assert_eq!(
                warnings,
                [CodecStringWarning::QualifierSkipped {
                    raw: part.to_owned(),
                    fault: expected,
                }]
            );
        }
    }

    #[test]
    fn an_unreadable_repeat_unsets_the_qualifier_before_it() {
        for (input, raw, fault) in [
            ("PCMU@30i@xi", "xi", QualifierFault::NoDigits),
            ("PCMU@16000h@xk", "xk", QualifierFault::NoDigits),
            ("PCMU@64000b@xb", "xb", QualifierFault::NoDigits),
            ("PCMU@2c@xc", "xc", QualifierFault::NoDigits),
            (
                "PCMU@30i@9999999999i",
                "9999999999i",
                QualifierFault::Overflow,
            ),
        ] {
            let mut warnings = Vec::new();
            let cs = CodecString::parse_lenient(input, &mut warnings).unwrap();
            assert_eq!(cs.to_string(), "PCMU", "{input}");
            assert_eq!(
                warnings,
                [CodecStringWarning::QualifierSkipped {
                    raw: raw.to_owned(),
                    fault,
                }]
            );
        }
    }

    // --- trailing `@` must behave like `@@`: an empty qualifier segment is a hard error ---

    #[test]
    fn trailing_at_is_strict_error_like_double_at() {
        let result: Result<CodecString, _> = "PCMU@".parse();
        assert!(
            result.is_err(),
            "trailing @ produces an empty qualifier segment; strict mode must fail"
        );
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::QualifierParseError { .. }
        ));
    }

    #[test]
    fn double_at_is_still_strict_error() {
        // Guard against the fix changing `@@` behaviour instead of just `@`.
        let result: Result<CodecString, _> = "PCMU@@8000h".parse();
        assert!(result.is_err(), "@@ must remain a strict error");
        assert!(matches!(
            result.unwrap_err(),
            CodecStringError::QualifierParseError { .. }
        ));
    }

    #[test]
    fn trailing_at_lenient_records_warning() {
        let mut warnings = Vec::new();
        let cs = CodecString::parse_lenient("PCMU@", &mut warnings).unwrap();
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[0].rate(), None);
        assert_eq!(cs.entries()[0].ptime(), None);
        assert!(
            !warnings.is_empty(),
            "lenient parse must record a warning for the empty qualifier from a trailing @"
        );
    }

    #[test]
    fn no_at_still_parses_clean() {
        let cs: CodecString = "PCMU"
            .parse()
            .unwrap();
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[0].rate(), None);
    }

    #[test]
    fn single_qualifier_still_parses_clean() {
        let cs: CodecString = "PCMU@8000h"
            .parse()
            .unwrap();
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[0].rate(), Some(8000));
    }

    // --- a `^^` head names the separator ---

    #[test]
    fn a_caret_head_names_the_separator() {
        let cs: CodecString = "^^:AMR-WB~mode-set=0,2,4:PCMU@8000h@20i"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs.entries()[0].name(), "AMR-WB");
        assert_eq!(cs.entries()[0].fmtp(), Some("mode-set=0,2,4"));
        assert_eq!(cs.entries()[1].to_string(), "PCMU@8000h@20i");

        let cs: CodecString = "^^ PCMU PCMA"
            .parse()
            .unwrap();
        assert_eq!(cs.to_string(), "PCMU,PCMA");
    }

    #[test]
    fn a_caret_head_the_switch_does_not_read_is_refused() {
        // A head needs two bytes after it, and only one byte can separate.
        for input in ["^^", "^^:", "^^é", "^^éPCMU"] {
            assert!(
                input
                    .parse::<CodecString>()
                    .is_err(),
                "{input:?}"
            );
        }
    }

    // --- a NUL ends the string for the switch, never silently here ---

    #[test]
    fn a_nul_in_a_codec_string_is_refused() {
        for input in ["PCMU\0,PCMA", "PCMU,\0PCMA", "\0"] {
            assert!(
                input
                    .parse::<CodecString>()
                    .is_err(),
                "{input:?} strict"
            );
            assert!(
                CodecString::parse_lenient(input, &mut Vec::new()).is_err(),
                "{input:?} lenient"
            );
            assert!(
                input
                    .parse::<CodecStringEntry>()
                    .is_err(),
                "{input:?} as one entry"
            );
        }
    }

    // --- the split mirrors cleanup_separated_string ---

    #[test]
    fn leading_space_after_comma_is_stripped() {
        // "PCMU, PCMA" is a normal policy string; the space must not land in the name.
        let cs: CodecString = "PCMU, PCMA"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(
            cs.entries()[1].name(),
            "PCMA",
            "leading space must be stripped"
        );
    }

    #[test]
    fn trailing_space_before_comma_is_stripped() {
        let cs: CodecString = "PCMU ,PCMA"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(
            cs.entries()[0].name(),
            "PCMU",
            "trailing space must be stripped"
        );
        assert_eq!(cs.entries()[1].name(), "PCMA");
    }

    #[test]
    fn both_leading_and_trailing_spaces_stripped() {
        let cs: CodecString = "PCMU , PCMA"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[1].name(), "PCMA");
    }

    #[test]
    fn quote_stripping_in_codec_string() {
        // Quotes toggle inside_quotes and are stripped from output.
        // 'PCMU' should parse as PCMU.
        let cs: CodecString = "'PCMU'"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.entries()[0].name(), "PCMU");
    }

    #[test]
    fn quoted_pair_with_trailing_codec_still_splits() {
        let cs: CodecString = "'PCMU',PCMA"
            .parse()
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs.entries()[0].name(), "PCMU");
        assert_eq!(cs.entries()[1].name(), "PCMA");
    }

    #[test]
    fn backslash_n_escape_becomes_lf_and_then_rejected() {
        // The C cleanup_separated_string unescapes \n to a real LF.
        // Our name validator then rejects it as WireInjection.
        let result: Result<CodecString, _> = "PCMU\\nPCMA".parse();
        assert!(
            result.is_err(),
            "\\n in a token must be unescaped to LF then rejected"
        );
    }

    #[test]
    fn backslash_s_escape_becomes_space_and_then_rejected_in_name() {
        // \s → space; space is forbidden in a name.
        let result: Result<CodecString, _> = "PC\\sMU".parse();
        assert!(
            result.is_err(),
            "\\s in a name must be unescaped to space then rejected"
        );
    }
}
