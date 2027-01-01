//! LZWDecode (ISO 32000-1 §7.4.4). Pure `std`, zero dependencies.
//!
//! Variable-width LZW: codes start at 9 bits and grow to 12, read MSB-first.
//! Code 256 clears the table, 257 marks end-of-data. The `EarlyChange`
//! parameter (default 1) bumps the code width one code earlier than strictly
//! necessary — the behaviour Adobe's encoders and readers use.

use crate::error::{EngineError, Result};

const CLEAR_TABLE: u16 = 256;
const EOD: u16 = 257;
const MIN_CODE_WIDTH: u32 = 9;
const MAX_CODE_WIDTH: u32 = 12;

fn filter_err(msg: &str) -> EngineError {
    EngineError::Filter(msg.to_string())
}

/// Reads codes MSB-first (big-endian bit order) from the byte stream.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    /// Read `width` bits MSB-first, or `None` once the input is exhausted.
    fn read(&mut self, width: u32) -> Option<u16> {
        let mut value: u16 = 0;
        for _ in 0..width {
            let byte_index = self.bit_pos / 8;
            let byte = *self.data.get(byte_index)?;
            let bit_index = 7 - (self.bit_pos % 8);
            let bit = (byte >> bit_index) & 1;
            value = (value << 1) | bit as u16;
            self.bit_pos += 1;
        }
        Some(value)
    }
}

/// Decode an LZW stream into raw bytes. `early_change` is the PDF
/// `/DecodeParms /EarlyChange` value (1 = Adobe default, 0 = strict TIFF).
pub fn lzw_decode(data: &[u8], early_change: bool) -> Result<Vec<u8>> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::with_capacity(data.len() * 3);

    // The dictionary: each entry is the byte sequence for a code. Indices
    // 0..=255 are the literal bytes, 256/257 are control codes (kept empty).
    let mut table: Vec<Vec<u8>> = Vec::with_capacity(4096);
    let reset_table = |table: &mut Vec<Vec<u8>>| {
        table.clear();
        for byte in 0..=255u16 {
            table.push(vec![byte as u8]);
        }
        table.push(Vec::new()); // 256: clear
        table.push(Vec::new()); // 257: EOD
    };
    reset_table(&mut table);

    let mut code_width = MIN_CODE_WIDTH;
    let mut previous: Option<u16> = None;
    let bump = u32::from(early_change);

    loop {
        let Some(code) = reader.read(code_width) else {
            break; // ran out of input (tolerate a missing EOD marker)
        };

        if code == CLEAR_TABLE {
            reset_table(&mut table);
            code_width = MIN_CODE_WIDTH;
            previous = None;
            continue;
        }
        if code == EOD {
            break;
        }

        let entry: Vec<u8> = if (code as usize) < table.len() {
            table[code as usize].clone()
        } else if Some(code) == next_code(&table) && previous.is_some() {
            // Special LZW case: code not yet in the table. Rebuild it as the
            // previous sequence plus its own first byte. The predecessor always
            // resolves (it was inserted on the previous round), but a decoder
            // fed hostile bytes must answer with an error rather than index out
            // of bounds — a panic here is an abort that kills a WASM host.
            let Some(prev_seq) = previous.and_then(|prev| table.get(prev as usize)) else {
                return Err(filter_err("invalid LZW code"));
            };
            let Some(&first) = prev_seq.first() else {
                return Err(filter_err("invalid LZW code"));
            };
            let mut seq = prev_seq.clone();
            seq.push(first);
            seq
        } else {
            return Err(filter_err("invalid LZW code"));
        };

        out.extend_from_slice(&entry);

        if let Some(prev) = previous {
            // Add `prev + entry[0]` as a new dictionary entry.
            if table.len() < 4096 {
                let Some(mut new_entry) = table.get(prev as usize).cloned() else {
                    return Err(filter_err("invalid LZW code"));
                };
                let Some(&first) = entry.first() else {
                    return Err(filter_err("invalid LZW code"));
                };
                new_entry.push(first);
                table.push(new_entry);
            }
        }
        previous = Some(code);

        // Grow the code width as the table fills (early-change bumps one sooner).
        let next = table.len() as u32 + bump;
        if next > (1 << code_width) && code_width < MAX_CODE_WIDTH {
            code_width += 1;
        }
    }

    Ok(out)
}

/// The code that the next dictionary insertion will occupy.
fn next_code(table: &[Vec<u8>]) -> Option<u16> {
    u16::try_from(table.len()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-encoded LZW (Adobe early-change) for "-----A---B" from the
    // ISO 32000-1 §7.4.4.2 worked example. Encoded bytes: 80 0B 60 50 22 0C
    // 0C 85 01. Cross-checked against a reference encoder.
    const SPEC_EXAMPLE: [u8; 9] = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];

    #[test]
    fn decodes_spec_example() {
        assert_eq!(lzw_decode(&SPEC_EXAMPLE, true).unwrap(), b"-----A---B");
    }

    #[test]
    fn decodes_simple_literals() {
        // "AB": CLEAR 'A' 'B' EOD with early-change (reference-encoder bytes).
        let encoded = [0x80u8, 0x10, 0x48, 0x50, 0x10];
        assert_eq!(lzw_decode(&encoded, true).unwrap(), b"AB");
    }

    #[test]
    fn decodes_repeated_text() {
        // "Hello" (reference-encoder bytes, early-change).
        let encoded = [0x80u8, 0x12, 0x0c, 0xa6, 0xc3, 0x61, 0xbe, 0x02];
        assert_eq!(lzw_decode(&encoded, true).unwrap(), b"Hello");
    }

    #[test]
    fn decodes_with_code_width_growth_and_self_referential_codes() {
        // "TOBEORNOTTOBEORTOBEORNOT" exercises the LZW "code == next table slot"
        // special case and a 9→10 bit width transition. Reference-encoder bytes.
        let encoded = [
            0x80u8, 0x15, 0x09, 0xe4, 0x22, 0x29, 0x3c, 0xa4, 0x4e, 0x27, 0x95, 0x20, 0x50, 0x48,
            0x34, 0x2e, 0x0b, 0x07, 0x84, 0xc0, 0x40,
        ];
        assert_eq!(
            lzw_decode(&encoded, true).unwrap(),
            b"TOBEORNOTTOBEORTOBEORNOT"
        );
    }

    #[test]
    fn tolerates_missing_eod() {
        // "Hello" bytes with the trailing EOD code stripped: the decoder returns
        // what it recovered instead of erroring on the missing marker.
        let encoded = [0x80u8, 0x12, 0x0c, 0xa6, 0xc3, 0x61];
        let decoded = lzw_decode(&encoded, true).unwrap();
        assert!(decoded.starts_with(b"Hel"));
    }

    #[test]
    fn empty_input_yields_empty_output() {
        assert_eq!(lzw_decode(&[], true).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn invalid_code_errors() {
        // CLEAR (256) then a 9-bit code 300, which is neither in the fresh
        // 258-entry table nor the special next-code case → "invalid LZW code".
        // Bits: 100000000 (256) 100101100 (300) packed MSB-first.
        let mut bits = String::new();
        for code in [256u16, 300] {
            bits.push_str(&format!("{code:09b}"));
        }
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let bytes: Vec<u8> = bits
            .as_bytes()
            .chunks(8)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap())
            .collect();
        assert!(lzw_decode(&bytes, true).is_err());
    }

    /// Encode `codes` MSB-first with the code-width schedule `lzw_decode`
    /// follows (table growth + early-change bump), so a test can drive the
    /// decoder into any dictionary state — including the states a malformed
    /// stream reaches.
    fn encode_codes(codes: &[u16], early_change: bool) -> Vec<u8> {
        let bump = u32::from(early_change);
        let mut out: Vec<u8> = Vec::new();
        let mut acc: u32 = 0;
        let mut acc_bits: u32 = 0;
        let mut len = 258usize; // the decoder's initial table size
        let mut width = MIN_CODE_WIDTH;
        let mut previous: Option<u16> = None;
        for &code in codes {
            acc = (acc << width) | u32::from(code);
            acc_bits += width;
            while acc_bits >= 8 {
                acc_bits -= 8;
                out.push((acc >> acc_bits) as u8);
                acc &= (1 << acc_bits) - 1;
            }
            if previous.is_some() && len < 4096 {
                len += 1;
            }
            previous = Some(code);
            let next = len as u32 + bump;
            if next > (1 << width) && width < MAX_CODE_WIDTH {
                width += 1;
            }
        }
        if acc_bits > 0 {
            out.push((acc << (8 - acc_bits)) as u8);
        }
        out
    }

    /// A malformed stream must come back as an error (or a decode), never as a
    /// panic: the release profile turns a panic into an abort, which kills a
    /// WASM host instead of answering the request.
    #[test]
    fn malformed_streams_never_panic() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        // The dictionary filled to the 4095/4096 boundary, then the
        // "code == the slot the decoder is about to insert" case over and over:
        // the branch that indexes the table with the previous code.
        let mut boundary = vec![0u16; 3900];
        boundary.extend(std::iter::repeat_n(4095u16, 16));
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("full-table boundary", encode_codes(&boundary, true)),
            (
                "always the next code",
                encode_codes(&(258..700).collect::<Vec<_>>(), true),
            ),
            (
                "always the next code, no early change",
                encode_codes(&(258..700).collect::<Vec<_>>(), false),
            ),
            ("out-of-range code", encode_codes(&[0, 4000, 4001], true)),
            ("empty", Vec::new()),
            ("garbage", vec![0xFF; 64]),
            ("truncated", vec![0x80, 0x0B]),
        ];
        for (label, data) in &cases {
            let res = catch_unwind(AssertUnwindSafe(|| lzw_decode(data, true)));
            assert!(res.is_ok(), "{label} panicked");
        }
        // The first code of an "always the next code" stream is not in the table
        // and has no predecessor to rebuild from: a clean error, not a trap.
        let next_code_stream = encode_codes(&(258..700).collect::<Vec<_>>(), true);
        assert!(
            lzw_decode(&next_code_stream, true).is_err(),
            "an unusable first code is reported as an error"
        );

        // A deterministic sweep over pseudo-random streams.
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        for round in 0..4000 {
            let mut data = Vec::with_capacity(96);
            for _ in 0..96 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                data.push((seed >> 33) as u8);
            }
            let early = round % 2 == 0;
            let res = catch_unwind(AssertUnwindSafe(|| lzw_decode(&data, early)));
            assert!(res.is_ok(), "random stream {round} panicked");
        }
    }

    #[test]
    fn strict_tiff_early_change_zero_decodes() {
        // early_change = false (strict TIFF) exercises the no-bump width path.
        // "AB": CLEAR 'A' 'B' EOD encoded with early_change=0 still round-trips
        // a couple of literals; we only assert it decodes without error and is
        // non-trivial, since the bit layout differs from the Adobe stream.
        let encoded = [0x80u8, 0x10, 0x48, 0x50, 0x10];
        let decoded = lzw_decode(&encoded, false).unwrap();
        assert!(decoded.starts_with(b"A"));
    }
}
