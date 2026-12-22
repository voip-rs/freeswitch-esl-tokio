//! C's `atoi`, as the codec-string and the SDP attribute parsers read numbers with it.

/// Value of the leading ASCII-digit run and the remainder after it; `None` for no
/// leading digit and for a run past `u32`, where C's `atoi` is undefined.
pub(crate) fn atoi_prefix(s: &str) -> (Option<u32>, &str) {
    let end = s
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(s.len());
    let (digits, rest) = s.split_at(end);
    (
        digits
            .parse::<u32>()
            .ok(),
        rest,
    )
}

/// `s` past what `atoi` skips before the digits of a positive number: a run of `isspace`, one `+`.
pub(crate) fn atoi_start(s: &str) -> &str {
    let s = s.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    s.strip_prefix('+')
        .unwrap_or(s)
}

/// The number `atoi` reads off the start of `s`, `None` where it yields 0 or less, or runs past
/// `u32`.
pub(crate) fn atoi_positive(s: &str) -> Option<u32> {
    atoi_prefix(atoi_start(s))
        .0
        .filter(|&n| n != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atoi_positive_table() {
        let cases: &[(&str, Option<u32>)] = &[
            (" \t\n\x0b\x0c\r30ms", Some(30)),
            ("+30", Some(30)),
            ("++30", None),
            ("+ 30", None),
            ("-30", None),
            ("0", None),
            ("", None),
            ("x30", None),
        ];
        for (input, value) in cases {
            assert_eq!(atoi_positive(input), *value, "input {input:?}");
        }
        assert_eq!(atoi_positive(&u32::MAX.to_string()), Some(u32::MAX));
        let past_u32 = u64::from(u32::MAX) + 1;
        assert_eq!(atoi_positive(&past_u32.to_string()), None);
    }

    #[test]
    fn atoi_prefix_table() {
        let cases: &[(&str, Option<u32>, &str)] = &[
            ("8000h", Some(8000), "h"),
            ("20", Some(20), ""),
            ("h", None, "h"),
            ("", None, ""),
            ("9999999999h", None, "h"),
            ("20.5", Some(20), ".5"),
        ];
        for (input, value, rest) in cases {
            assert_eq!(atoi_prefix(input), (*value, *rest), "input {input:?}");
        }
    }
}
