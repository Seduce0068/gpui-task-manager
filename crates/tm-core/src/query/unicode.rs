use std::borrow::Cow;
use std::cmp::Ordering;

use super::unicode_decomp_hi::CANONICAL_DECOMPOSITIONS_HI;
use super::unicode_decomp_lo::CANONICAL_DECOMPOSITIONS_LO;
use super::unicode_tables::{CANONICAL_COMBINING_CLASSES, CANONICAL_COMPOSITIONS};

fn lookup_canonical_decomposition(cp: u32) -> Option<(u32, u32)> {
    let table = if cp < CANONICAL_DECOMPOSITIONS_HI[0].0 {
        CANONICAL_DECOMPOSITIONS_LO
    } else {
        CANONICAL_DECOMPOSITIONS_HI
    };
    table
        .binary_search_by_key(&cp, |&(code, _, _)| code)
        .ok()
        .map(|index| {
            let (_, first, second) = table[index];
            (first, second)
        })
}

/// Returns the canonical combining class of `ch` (0 for starters).
fn canonical_combining_class(ch: char) -> u8 {
    let cp = ch as u32;
    CANONICAL_COMBINING_CLASSES
        .binary_search_by_key(&cp, |&(code, _)| code)
        .map_or(0, |index| CANONICAL_COMBINING_CLASSES[index].1)
}

/// Appends the canonical decomposition of `ch` to `out`.
fn decompose_char(ch: char, out: &mut Vec<char>) {
    let cp = ch as u32;
    if (0xAC00..=0xD7A3).contains(&cp) {
        // UAX #15 Hangul syllable decomposition: L + V (+ T).
        let syllable = cp - 0xAC00;
        let trailing = syllable % 28;
        out.push(char::from_u32(0x1100 + syllable / 588).expect("valid Hangul L"));
        out.push(char::from_u32(0x1161 + (syllable % 588) / 28).expect("valid Hangul V"));
        if trailing != 0 {
            out.push(char::from_u32(0x11A7 + trailing).expect("valid Hangul T"));
        }
        return;
    }
    if let Some((first, second)) = lookup_canonical_decomposition(cp) {
        decompose_char(char::from_u32(first).expect("valid UCD decomposition"), out);
        if second != 0 {
            decompose_char(
                char::from_u32(second).expect("valid UCD decomposition"),
                out,
            );
        }
    } else {
        out.push(ch);
    }
}

/// Canonical decomposition followed by canonical ordering (NFD, UAX #15).
fn to_nfd(input: &str) -> Vec<char> {
    let mut chars = Vec::with_capacity(input.chars().count());
    for ch in input.chars() {
        decompose_char(ch, &mut chars);
    }
    // A combining mark is reordered only inside the run following a starter;
    // `sort_by_key` is stable, which is what canonical ordering requires.
    let mut run_start = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        if canonical_combining_class(chars[index]) == 0 {
            if index > run_start {
                chars[run_start..index].sort_by_key(|&ch| canonical_combining_class(ch));
            }
            run_start = index + 1;
        }
        index += 1;
    }
    if run_start < chars.len() {
        chars[run_start..].sort_by_key(|&ch| canonical_combining_class(ch));
    }
    chars
}

/// Returns the primary canonical composition of a pair, including Hangul.
fn compose_pair(left: char, right: char) -> Option<char> {
    let l = left as u32;
    let r = right as u32;
    if (0x1100..=0x1112).contains(&l) && (0x1161..=0x1175).contains(&r) {
        return char::from_u32(0xAC00 + (l - 0x1100) * 588 + (r - 0x1161) * 28);
    }
    if (0xAC00..=0xD7A3).contains(&l)
        && (l - 0xAC00).is_multiple_of(28)
        && (0x11A8..=0x11C2).contains(&r)
    {
        return char::from_u32(l + r - 0x11A7);
    }
    CANONICAL_COMPOSITIONS
        .binary_search_by_key(&(l, r), |&(a, b, _)| (a, b))
        .ok()
        .and_then(|index| char::from_u32(CANONICAL_COMPOSITIONS[index].2))
}

/// Unicode Normalization Form C (UAX #15).
fn to_nfc(input: &str) -> String {
    let decomposed = to_nfd(input);
    let mut out: Vec<char> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    let mut last_class = 0u8;
    for ch in decomposed {
        if let Some(index) = starter {
            let class = canonical_combining_class(ch);
            // A character is blocked from the last starter only by an
            // intervening mark whose combining class is >= its own.
            if last_class == 0 || last_class < class {
                if let Some(composite) = compose_pair(out[index], ch) {
                    out[index] = composite;
                    continue;
                }
            }
        }
        let class = canonical_combining_class(ch);
        if class == 0 {
            starter = Some(out.len());
        }
        last_class = class;
        out.push(ch);
    }
    out.into_iter().collect()
}

/// Case-insensitive canonical key shared by sorting and filtering.
pub(super) fn nfc_fold(input: &str) -> String {
    if input.is_ascii() {
        // ASCII has no canonical decompositions or combining marks, so NFC
        // is the identity and only case folding remains. This skips the
        // `Vec<char>` decomposition/composition pass in `to_nfc`.
        return input.to_ascii_lowercase();
    }
    let mut lowered = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == '\u{03c2}' {
            // Unicode case folding maps final sigma to sigma; Rust's
            // `char::to_lowercase` leaves `ς` unchanged (R1S-DATA-06).
            lowered.push('\u{03c3}');
        } else {
            lowered.extend(ch.to_lowercase());
        }
    }
    to_nfc(&lowered)
}

/// Borrowed-when-possible variant of [`nfc_fold`].
///
/// Already-lowercase ASCII input (the common process-name/user/token shape)
/// is returned without allocating; uppercase ASCII allocates only the lowered
/// copy. Sorting and filtering fold through this so their pre-normalised keys
/// stay allocation-free in the common case.
pub(super) fn nfc_fold_cow(input: &str) -> Cow<'_, str> {
    if input.is_ascii() && !input.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(nfc_fold(input))
    }
}

pub(super) fn cmp_ignore_case(left: &str, right: &str) -> Ordering {
    let left = nfc_fold_cow(left);
    let right = nfc_fold_cow(right);
    let left: &str = &left;
    let right: &str = &right;
    left.cmp(right)
}

#[cfg(test)]
pub(super) fn eq_ignore_case(left: &str, right: &str) -> bool {
    cmp_ignore_case(left, right) == Ordering::Equal
}

#[cfg(test)]
pub(super) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = nfc_fold_cow(haystack);
    let needle = nfc_fold_cow(needle);
    haystack.contains(needle.as_ref() as &str)
}
