//! The codec-string parser against the split, entry parse and lookups the switch runs on one.

use freeswitch_c_oracle::{against_the_c, CodecLookup, Oracle};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

use super::{CodecString, CodecStringEntry, CodecStringError};
use crate::switch_passes::separate::escape_inside_token;
use crate::test_text::{opens_with_a_non_ascii_head, text};

fn entry_text() -> impl Strategy<Value = String> {
    let modname = select(&["", "", "mod_a.", "mod_b.", "^^m.", "."][..]);
    let name = select(
        &[
            "PCMU", "pcmu", "opus", "G723", "iLBC", "VP8", "^^1x", "=PCMU",
        ][..],
    );
    let fmtp = select(
        &[
            "",
            "",
            "~octet-align=1",
            r"~mode-set=0\,1",
            "~mode-set=0,1",
            "~a b",
            "~",
        ][..],
    );
    let qualifiers = select(
        &[
            "",
            "@8000h@20i",
            "@30i",
            "@48000h@2c",
            "@64000b",
            "@1c",
            "@x",
        ][..],
    );
    prop_oneof![
        8 => (modname, name, fmtp, qualifiers).prop_map(|(m, n, f, q)| format!("{m}{n}{f}{q}")),
        1 => text(),
    ]
}

/// A codec string on one separator, under a head that may or may not name it.
fn codec_string() -> impl Strategy<Value = String> {
    let head = select(&["", "", "^^:", "^^ ", "^^,", "^^|", "^^1", "^^", "^", " ^^:"][..]);
    let separator = select(&[",", ":", " ", "|", "1"][..]);
    (head, separator, vec(entry_text(), 0..6))
        .prop_map(|(head, separator, entries)| format!("{head}{}", entries.join(separator)))
}

/// The entry the switch looked up, built rather than parsed.
fn built(lookup: &CodecLookup) -> Result<CodecStringEntry, CodecStringError> {
    let owned = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut entry = CodecStringEntry::new(owned(&lookup.name))?;
    if let Some(modname) = &lookup.modname {
        entry = entry.with_modname(owned(modname))?;
    }
    if !lookup
        .fmtp
        .is_empty()
    {
        entry = entry.with_fmtp(owned(&lookup.fmtp))?;
    }
    Ok(entry)
}

fn looked_up(entry: &CodecStringEntry) -> CodecLookup {
    CodecLookup {
        name: entry
            .name()
            .into(),
        modname: entry
            .modname()
            .map(Into::into),
        fmtp: entry
            .fmtp()
            .unwrap_or_default()
            .into(),
    }
}

/// Codec strings about the switch's two limits: entries of distinct names, so that none is
/// dropped as a duplicate, each ending in an fmtp, so that a cut one is looked up short.
fn near_the_limits() -> impl Strategy<Value = CodecString> {
    let entry = || {
        let len = prop_oneof![
            60 => 1usize..8,
            1 => CodecString::MAX_SWITCH_ENTRY_LEN - 8..CodecString::MAX_SWITCH_ENTRY_LEN + 4,
        ];
        (len, select(&["a", ",", "'", "\\", "é"][..]))
    };
    let entries = CodecString::MAX_SWITCH_ENTRIES;
    prop_oneof![vec(entry(), 0..4), vec(entry(), entries - 2..entries + 3)].prop_map(|entries| {
        entries
            .into_iter()
            .enumerate()
            .filter_map(|(at, (len, filler))| {
                let mut fmtp = filler.repeat(len / filler.len());
                fmtp += &"z".repeat(len % filler.len());
                CodecStringEntry::new(format!("N{at}"))
                    .and_then(|entry| entry.with_fmtp(fmtp))
                    .ok()
            })
            .collect()
    })
}

/// A codec string is deliverable exactly when the switch looks up every entry whole.
#[test]
fn a_deliverable_codec_string_is_one_the_switch_reads_whole() {
    against_the_c(
        file!(),
        "a_deliverable_codec_string_is_one_the_switch_reads_whole",
        near_the_limits(),
        |c, codecs| {
            let whole: Vec<_> = codecs
                .iter()
                .map(looked_up)
                .collect();
            let lookups = c.codec_lookups(
                codecs
                    .to_string()
                    .as_bytes(),
            );
            prop_assert_eq!(
                codecs
                    .check_deliverable()
                    .is_ok(),
                lookups == whole,
                "{:?} on {}",
                codecs.check_deliverable(),
                codecs
            );
            Ok(())
        },
    );
}

/// Whether the switch reads out of `input` an entry no builder makes, each entry read alone so
/// that none hides as another's duplicate.
fn holds_an_unbuildable_entry(c: Oracle, input: &str) -> bool {
    c.separate_string(input.as_bytes(), b',', 1024)
        .iter()
        .any(|entry| {
            let entry = String::from_utf8_lossy(entry);
            // Alone in a string these would be read as a head, or trimmed.
            entry.starts_with("^^")
                || entry.starts_with(' ')
                || entry.ends_with(' ')
                || c.codec_lookups(escape_inside_token(&entry, Some(',')).as_bytes())
                    .iter()
                    .any(|lookup| built(lookup).is_err())
        })
}

/// A codec string parses to what the switch looks up, or is refused over an entry the switch
/// reads and no builder makes.
#[test]
fn a_codec_string_names_what_the_switch_looks_up() {
    against_the_c(
        file!(),
        "a_codec_string_names_what_the_switch_looks_up",
        codec_string(),
        |c, input| {
            if opens_with_a_non_ascii_head(&input) {
                prop_assert!(input
                    .parse::<CodecString>()
                    .is_err());
                return Ok(());
            }
            let lookups = c.codec_lookups(input.as_bytes());
            let mut warnings = Vec::new();
            match CodecString::parse_lenient(&input, &mut warnings) {
                // A skipped qualifier leaves the one before it standing, and the switch zeroes it.
                Ok(_) if !warnings.is_empty() => {}
                // with_fmtp drops the trailing spaces an escape or a quote keeps for the switch.
                Ok(_)
                    if lookups
                        .iter()
                        .any(|lookup| {
                            lookup
                                .fmtp
                                .ends_with(b" ")
                        }) => {}
                Ok(mut ours) => {
                    ours.dedup();
                    let ours: Vec<_> = ours
                        .iter()
                        .map(looked_up)
                        .collect();
                    // An empty slot is looked up too, and names nothing.
                    let theirs: Vec<_> = lookups
                        .into_iter()
                        .filter(|lookup| *lookup != CodecLookup::default())
                        .collect();
                    prop_assert_eq!(ours, theirs, "{:?}", input);
                }
                Err(refused) => prop_assert!(
                    holds_an_unbuildable_entry(c, &input),
                    "{:?} refused with {:?}, though the switch looks up {:?}",
                    input,
                    refused,
                    lookups
                ),
            }
            Ok(())
        },
    );
}
