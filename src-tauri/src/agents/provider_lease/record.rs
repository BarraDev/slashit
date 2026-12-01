// SPDX-License-Identifier: MPL-2.0
//! Version 2 of the provider-lease record.
//!
//! One ASCII line, always [`LEN`] bytes, so a rewrite at offset zero never
//! changes the length:
//!
//! ```text
//! LEASE2 <state> <attempt:16 hex> <nonce:32 hex> <pid:10 digits> <check:16 hex>\n
//! ```
//!
//! `state` is `I` for an intent (written by the parent before a spawn, with pid
//! zero) or `G` for a group (written by the child after fork, with pid above
//! zero). `check` is FNV-1a 64 over the first 70 bytes, in hex. It detects
//! accidental damage such as a torn write. It is not authentication, and it is
//! pure integer arithmetic, so a child between fork and exec can compute it.
//!
//! Decoding is strict: the bytes must re-encode to exactly the same line. Any
//! other content, a torn write, or a wrong length is an error, and the caller
//! keeps the Task protected. The legacy reader also refuses this format, because
//! its first field is not a pid and the record is not empty.

/// Length of every encoded record, in bytes, including the newline.
pub const LEN: usize = 87;
/// Length of the checksummed prefix: everything before the checksum field.
const BODY_LEN: usize = 70;
const TAG: &str = "LEASE2";

/// The identity of one launch on a Task. `id` is the Task's run number, which
/// increases with every run the Task's activity log records. `nonce` is not
/// per-launch randomness: Worker launches use the Task's UUID, and launches with
/// no Task run log use a random value. A record from an earlier launch never
/// matches because its `id` differs, so the pair must not be read as a fresh
/// random identity for every launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    pub id: u64,
    pub nonce: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record {
    /// The parent's record before the spawn. No process group is known yet.
    Intent(Attempt),
    /// The child's record of its own process group, written after fork and
    /// before exec. `pid` is that group's id.
    Group { attempt: Attempt, pid: u32 },
}

/// Whether the bytes carry the v2 tag. This says nothing about validity.
pub fn is_v2(bytes: &[u8]) -> bool {
    bytes.starts_with(b"LEASE2 ")
}

/// The one encoding of `record`. Decoding accepts only bytes that equal it.
pub fn encode(record: &Record) -> String {
    let mut bytes = [0u8; LEN];
    encode_into(record, &mut bytes);
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// Writes the encoding of `record` into `out` without allocating. A child
/// between fork and exec uses this, so it must not touch the heap.
pub fn encode_into(record: &Record, out: &mut [u8; LEN]) {
    let (state, attempt, pid) = match *record {
        Record::Intent(attempt) => (b'I', attempt, 0),
        Record::Group { attempt, pid } => (b'G', attempt, pid),
    };
    out[..TAG.len()].copy_from_slice(TAG.as_bytes());
    out[6] = b' ';
    out[7] = state;
    out[8] = b' ';
    put_hex(&mut out[9..25], u128::from(attempt.id));
    out[25] = b' ';
    put_hex(&mut out[26..58], attempt.nonce);
    out[58] = b' ';
    put_dec(&mut out[59..69], pid);
    out[69] = b' ';
    let check = fnv1a64(&out[..BODY_LEN]);
    put_hex(&mut out[BODY_LEN..LEN - 1], u128::from(check));
    out[LEN - 1] = b'\n';
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// FNV-1a over `bytes`. Every byte changes the result, so any single-byte edit of a
/// record changes its check field.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Lowercase hex, zero-padded to the width of `out`, most significant digit first.
fn put_hex(out: &mut [u8], value: u128) {
    let width = out.len();
    for (index, slot) in out.iter_mut().enumerate() {
        let shift = 4 * (width - 1 - index);
        *slot = HEX[((value >> shift) & 0x0f) as usize];
    }
}

/// Decimal, zero-padded to the width of `out`.
fn put_dec(out: &mut [u8], mut value: u32) {
    for slot in out.iter_mut().rev() {
        *slot = b'0' + (value % 10) as u8;
        value /= 10;
    }
}

/// Decodes a record. Any byte string that is not exactly the encoding of a
/// valid record is an error, so a torn or edited record never becomes a
/// different valid record.
pub fn decode(bytes: &[u8]) -> Result<Record, &'static str> {
    if bytes.len() != LEN || !bytes.is_ascii() {
        return Err("the record is not an ASCII record of the v2 length");
    }
    // ASCII was checked above, so every byte index below is a character boundary.
    let text = std::str::from_utf8(bytes).map_err(|_| "the record is not ASCII")?;
    let attempt = Attempt {
        id: u64::from_str_radix(&text[9..25], 16)
            .map_err(|_| "the record's attempt is not a number")?,
        nonce: u128::from_str_radix(&text[26..58], 16)
            .map_err(|_| "the record's nonce is not a number")?,
    };
    let pid: u32 = text[59..69]
        .parse()
        .map_err(|_| "the record's pid is not a number")?;
    let record = match &text[7..8] {
        "I" => Record::Intent(attempt),
        "G" if (1..=i32::MAX as u32).contains(&pid) => Record::Group { attempt, pid },
        "G" => return Err("the record's group id is not a process id"),
        _ => return Err("the record's state is unknown"),
    };
    // Re-encoding catches the checksum, the separators, the padding and the
    // case of every field in one comparison.
    if encode(&record).as_bytes() != bytes {
        return Err("the record fails its integrity check or is not in canonical form");
    }
    Ok(record)
}

/// Whether the bytes on disk are exactly the intent of `attempt`. Only this
/// byte-for-byte match, read under the lease lock, may settle that attempt as
/// never executed. Any other content, including a group record, stays protected.
/// shortcut: no production caller yet; exact-attempt recovery settlement must
/// use it before this allowance is removed.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_exact_intent(on_disk: &[u8], attempt: Attempt) -> bool {
    on_disk == encode(&Record::Intent(attempt)).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoding as it was first written, with `format!`. Pins the byte
    /// format, so the allocation-free encoder cannot change what is on disk.
    fn reference_encode(record: &Record) -> String {
        let (state, attempt, pid) = match *record {
            Record::Intent(attempt) => ('I', attempt, 0),
            Record::Group { attempt, pid } => ('G', attempt, pid),
        };
        let body = format!("{TAG} {state} {:016x} {:032x} {pid:010} ", attempt.id, attempt.nonce);
        format!("{body}{:016x}\n", fnv1a64(body.as_bytes()))
    }

    #[test]
    fn the_allocation_free_encoder_keeps_the_byte_format() {
        for record in [
            Record::Intent(Attempt { id: 0, nonce: 0 }),
            Record::Intent(Attempt { id: u64::MAX, nonce: u128::MAX }),
            Record::Group {
                attempt: Attempt { id: 7, nonce: 0x0123_4567_89ab_cdef_0011_2233_4455_6677 },
                pid: 4242,
            },
            Record::Group {
                attempt: Attempt { id: 1, nonce: 2 },
                pid: u32::MAX,
            },
        ] {
            assert_eq!(encode(&record), reference_encode(&record), "{record:?}");
        }
    }

    const A: Attempt = Attempt {
        id: 7,
        nonce: 0x0123_4567_89ab_cdef_0011_2233_4455_6677,
    };
    const B: Attempt = Attempt {
        id: 8,
        nonce: 0xffff_ffff_ffff_ffff_ffff_ffff_ffff_fffe,
    };

    fn group(attempt: Attempt, pid: u32) -> Record {
        Record::Group { attempt, pid }
    }

    #[test]
    fn every_record_has_one_fixed_width_canonical_form() {
        for record in [
            Record::Intent(A),
            group(A, 4242),
            group(B, i32::MAX as u32),
        ] {
            let text = encode(&record);
            assert_eq!(text.len(), LEN);
            assert!(text.ends_with('\n'));
            assert_eq!(decode(text.as_bytes()), Ok(record));
        }
    }

    #[test]
    fn every_truncation_is_rejected() {
        let full = encode(&group(A, 4242));
        for length in 0..LEN {
            assert!(decode(&full.as_bytes()[..length]).is_err(), "length {length}");
        }
    }

    #[test]
    fn every_single_byte_change_is_rejected() {
        let original = encode(&Record::Intent(A)).into_bytes();
        let replacements = *b"0Gg+ \n x";
        for index in 0..LEN {
            for replacement in replacements {
                let mut changed = original.clone();
                if changed[index] == replacement {
                    continue;
                }
                changed[index] = replacement;
                assert!(decode(&changed).is_err(), "byte {index} -> {replacement:?}");
            }
        }
    }

    #[test]
    fn a_torn_overwrite_is_never_a_valid_record() {
        // An in-place rewrite that stops after `cut` bytes leaves the head of the
        // new record over the tail of the old one.
        // A torn write may leave the old record unchanged, when the bytes it did
        // not reach already match. That is the old record, so it is allowed. A
        // torn write must never decode to a different valid record.
        let intent = encode(&Record::Intent(A)).into_bytes();
        for new in [
            encode(&group(A, 4242)).into_bytes(),
            encode(&Record::Intent(B)).into_bytes(),
        ] {
            for cut in 1..LEN {
                let mut torn = new.clone();
                torn[cut..].copy_from_slice(&intent[cut..]);
                if torn == intent {
                    assert!(is_exact_intent(&torn, A), "cut {cut} unchanged, still A");
                    continue;
                }
                if torn == new {
                    // The bytes not yet written already matched: the write is complete.
                    assert!(decode(&torn).is_ok(), "cut {cut} complete record");
                    continue;
                }
                let decoded = decode(&torn);
                assert!(decoded.is_err(), "cut {cut} decoded as {decoded:?}");
                assert!(!is_exact_intent(&torn, A), "cut {cut} settles attempt A");
            }
        }
    }

    #[test]
    fn only_the_exact_intent_of_the_attempt_matches() {
        let intent = encode(&Record::Intent(A));
        assert!(is_exact_intent(intent.as_bytes(), A));
        assert!(!is_exact_intent(encode(&Record::Intent(B)).as_bytes(), A));
        let other_nonce = Attempt { nonce: A.nonce ^ 1, ..A };
        assert!(!is_exact_intent(encode(&Record::Intent(other_nonce)).as_bytes(), A));
        assert!(!is_exact_intent(encode(&group(A, 4242)).as_bytes(), A));
        assert!(!is_exact_intent(b"", A));
        assert!(!is_exact_intent(b"spawning\n", A));
    }

    #[test]
    fn malformed_records_are_rejected_without_panicking() {
        let good = encode(&group(A, 4242));
        let mut uppercase = good.clone();
        // The nonce contains letters, so uppercasing it really changes the record.
        uppercase.replace_range(26..58, &good[26..58].to_uppercase());
        let mut signed_pid = encode(&group(A, 4242));
        signed_pid.replace_range(59..69, "+000004242");
        let zero_group = encode(&Record::Intent(A)).replacen(" I ", " G ", 1);
        let oversized = format!(
            "LEASE2 G {:016x} {:032x} {:010} {:016x}\n",
            A.id, A.nonce, 2_147_483_648u64, 0
        );
        let mut non_ascii = good.clone().into_bytes();
        non_ascii[20] = 0xc3;
        for bytes in [
            uppercase.into_bytes(),
            signed_pid.into_bytes(),
            zero_group.into_bytes(),
            oversized.into_bytes(),
            non_ascii,
            good.as_bytes()[..LEN - 1].to_vec(),
            [good.as_bytes(), b"\n"].concat(),
            b"LEASE2 X ".to_vec(),
        ] {
            assert!(decode(&bytes).is_err(), "decoded {:?}", String::from_utf8_lossy(&bytes));
        }
    }

    #[test]
    fn the_tag_identifies_v2_records_and_no_legacy_value() {
        assert!(is_v2(encode(&Record::Intent(A)).as_bytes()));
        assert!(!is_v2(b""));
        assert!(!is_v2(b"spawning\n"));
        assert!(!is_v2(b"4242\n"));
    }
}
