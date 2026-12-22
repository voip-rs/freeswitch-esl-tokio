//! The codec-string parser against the split, entry parse and lookups the switch runs on one.

use freeswitch_c_oracle::{against_the_c, CodecLookup};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

use super::{CodecString, CodecStringEntry, CodecStringError};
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
        entry = entry.with_module(owned(modname))?;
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

/// A codec string parses to what the switch looks up, or is refused over an entry the switch
/// looked up and no builder makes.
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
            match CodecString::parse_lenient(&input, &mut Vec::new()) {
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
                    lookups
                        .iter()
                        .any(|lookup| built(lookup).is_err()),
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
