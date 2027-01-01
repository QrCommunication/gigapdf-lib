// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// Ported from eotrs v0.1.0 by Reducto AI (74d94f1b3ec267b3b82b02587f4222ff3052fff9).
// Ported from libeot (https://github.com/umanwizard/libeot).

//! Embedded OpenType to TrueType. MicroType Express decoding is a port of
//! libeot (Brennan T. Vincent) and Monotype's reference LZCOMP.

mod ctf;
mod lzcomp;

pub(crate) mod rd {
    pub struct Rd<'a> {
        pub data: &'a [u8],
        pub pos: usize,
    }

    impl<'a> Rd<'a> {
        pub fn new(data: &'a [u8]) -> Self {
            Self { data, pos: 0 }
        }

        pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let s = self.data.get(self.pos..self.pos.checked_add(n)?)?;
            self.pos += n;
            Some(s)
        }

        pub fn peek(&self) -> Option<u8> {
            self.data.get(self.pos).copied()
        }

        pub fn u8(&mut self) -> Option<u8> {
            Some(self.take(1)?[0])
        }

        pub fn u16(&mut self) -> Option<u16> {
            Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
        }

        pub fn i16(&mut self) -> Option<i16> {
            Some(i16::from_be_bytes(self.take(2)?.try_into().ok()?))
        }

        pub fn u24(&mut self) -> Option<usize> {
            let b = self.take(3)?;
            Some(usize::from(b[0]) << 16 | usize::from(b[1]) << 8 | usize::from(b[2]))
        }

        pub fn u32(&mut self) -> Option<u32> {
            Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
        }
    }
}

use rd::Rd;

/// One decoded face.
pub struct Face {
    /// A plain TrueType file.
    pub data: Vec<u8>,
}

const TTCOMPRESSED: u32 = 0x4;
const XORENCRYPT: u32 = 0x1000_0000;

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// One EOT file to its face.
#[must_use]
pub fn decode(eot: &[u8]) -> Option<Face> {
    let total = le32(eot, 0)? as usize;
    let font_size = le32(eot, 4)? as usize;
    let flags = le32(eot, 12)?;
    let mut font = eot.get(total.checked_sub(font_size)?..total)?.to_vec();
    if flags & XORENCRYPT != 0 {
        for b in &mut font {
            *b ^= 0x50;
        }
    }
    let data = if flags & TTCOMPRESSED != 0 {
        mtx(&font)?
    } else {
        font
    };
    Some(Face { data })
}

/// A MicroType Express container to a TrueType file.
#[must_use]
pub fn mtx(data: &[u8]) -> Option<Vec<u8>> {
    let mut r = Rd::new(data);
    let version = r.u8()?;
    let _copy_limit = r.u24()?;
    let (b2, b3) = (r.u24()?, r.u24()?);
    let block = |a: usize, b: usize| lzcomp::unpack(data.get(a..b)?, version);
    let glyphs = block(10, b2)?;
    let push = block(b2, b3)?;
    let code = block(b3, data.len())?;
    sfnt(&glyphs, &push, &code)
}

fn sfnt(main: &[u8], push: &[u8], code: &[u8]) -> Option<Vec<u8>> {
    let mut r = Rd::new(main);
    r.u32()?;
    let n = r.u16()?;
    r.take(6)?;
    let mut dir = Vec::new();
    for _ in 0..n {
        let tag: [u8; 4] = r.take(4)?.try_into().ok()?;
        r.u32()?;
        let (offset, len) = (r.u32()? as usize, r.u32()? as usize);
        if &tag != b"hdmx" && &tag != b"VDMX" {
            dir.push((tag, offset, len));
        }
    }
    let table = |tag: &[u8; 4]| {
        dir.iter()
            .find(|t| &t.0 == tag)
            .map(|t| main.get(t.1..t.1 + t.2))
    };
    let head = table(b"head")??;
    let maxp = table(b"maxp")??;
    table(b"hmtx")??;
    let long_loca = Rd {
        data: head,
        pos: 50,
    }
    .i16()?
        != 0;
    let glyph_count = Rd { data: maxp, pos: 4 }.u16()?;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    if let Some(&(_, offset, _)) = dir.iter().find(|t| &t.0 == b"glyf") {
        let mut s = ctf::Streams {
            glyphs: Rd {
                data: main,
                pos: offset,
            },
            push: Rd::new(push),
            code: Rd::new(code),
        };
        let (glyf, loca) = ctf::glyf_loca(&mut s, glyph_count, long_loca)?;
        tables.push((*b"glyf", glyf));
        tables.push((*b"loca", loca));
    }
    for &(tag, offset, len) in &dir {
        let body = match &tag {
            b"glyf" | b"loca" => continue,
            b"cvt " => ctf::cvt(&mut Rd {
                data: main,
                pos: offset,
            })?,
            _ => main.get(offset..offset + len)?.to_vec(),
        };
        tables.push((tag, body));
    }
    Some(assemble(tables))
}

fn checksum(b: &[u8]) -> u32 {
    b.chunks(4).fold(0u32, |s, c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        s.wrapping_add(u32::from_be_bytes(w))
    })
}

fn assemble(mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|t| t.0);
    if let Some((_, head)) = tables.iter_mut().find(|t| &t.0 == b"head") {
        if head.len() >= 12 {
            head[8..12].fill(0);
        }
    }
    let n = tables.len();
    let pow = if n == 0 {
        1
    } else {
        1usize << (usize::BITS - 1 - n.leading_zeros())
    };
    let mut out = Vec::new();
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for v in [
        n,
        pow * 16,
        pow.trailing_zeros() as usize,
        n * 16 - pow * 16,
    ] {
        out.extend_from_slice(&(v as u16).to_be_bytes());
    }
    let mut offset = 12 + 16 * n;
    let mut head_at = None;
    for (tag, body) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(body).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        if tag == b"head" {
            head_at = Some(offset);
        }
        offset += body.len().div_ceil(4) * 4;
    }
    for (_, body) in &tables {
        out.extend_from_slice(body);
        out.resize(out.len().div_ceil(4) * 4, 0);
    }
    if let Some(at) = head_at {
        let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adjust.to_be_bytes());
    }
    out
}

// ── writing ───────────────────────────────────────────────────────────────

/// EOT version `0x00020001`.
const EOT_VERSION: u32 = 0x0002_0001;
/// `MagicNumber` every EOT carries.
const EOT_MAGIC: u16 = 0x504C;

/// Wrap `program` (an sfnt) in an EOT container naming it `family` / `style`.
///
/// `weight` and `italic` describe the face; `panose`, `unicode_range`,
/// `code_page_range` and `checksum_adjustment` are copied from the program's
/// own `OS/2` / `head` tables by [`eot_from_sfnt`].
/// Everything the EOT header needs beyond the font program itself.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EotHeader<'a> {
    pub family: &'a str,
    pub style: &'a str,
    pub weight: u16,
    pub italic: bool,
    pub panose: [u8; 10],
    pub unicode_range: [u32; 4],
    pub code_page_range: [u32; 2],
    pub checksum_adjustment: u32,
    pub fs_type: u16,
}

pub(crate) fn wrap(program: &[u8], header: &EotHeader<'_>) -> Vec<u8> {
    let EotHeader {
        family,
        style,
        weight,
        italic,
        panose,
        unicode_range,
        code_page_range,
        checksum_adjustment,
        fs_type,
    } = *header;
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
    let full = if style.eq_ignore_ascii_case("regular") {
        family.to_string()
    } else {
        format!("{family} {style}")
    };
    let mut names: Vec<u8> = Vec::new();
    for value in [family, style, "Version 1.000", full.as_str()] {
        let bytes = utf16(value);
        names.extend_from_slice(&0u16.to_le_bytes()); // padding
        names.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        names.extend_from_slice(&bytes);
    }
    // Version 0x00020001: Padding5 + an empty RootString.
    names.extend_from_slice(&0u16.to_le_bytes());
    names.extend_from_slice(&0u16.to_le_bytes());

    // Fixed header: 4·4 (sizes, version, flags) + 10 (PANOSE) + 1 + 1 + 4
    // (charset, italic, weight) + 2 + 2 (fsType, magic) + 16 + 8 (ranges) + 4
    // (checksum) + 16 (reserved) = 80 bytes.
    let header_len = 80 + names.len();
    let mut out: Vec<u8> = Vec::with_capacity(header_len + program.len());
    out.extend_from_slice(&((header_len + program.len()) as u32).to_le_bytes()); // EOTSize
    out.extend_from_slice(&(program.len() as u32).to_le_bytes()); // FontDataSize
    out.extend_from_slice(&EOT_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Flags: no compression, no XOR
    out.extend_from_slice(&panose);
    out.push(1); // Charset: DEFAULT
    out.push(u8::from(italic));
    out.extend_from_slice(&(weight.max(1) as u32).to_le_bytes());
    out.extend_from_slice(&fs_type.to_le_bytes());
    out.extend_from_slice(&EOT_MAGIC.to_le_bytes());
    for range in unicode_range {
        out.extend_from_slice(&range.to_le_bytes());
    }
    for range in code_page_range {
        out.extend_from_slice(&range.to_le_bytes());
    }
    out.extend_from_slice(&checksum_adjustment.to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&0u32.to_le_bytes()); // Reserved1..4
    }
    assert_eq!(out.len(), 80, "EOT fixed header is 80 bytes");
    out.extend_from_slice(&names);
    out.extend_from_slice(program);
    out
}

/// [`wrap`] with the descriptive header fields read from `program`'s own
/// `OS/2` and `head` tables (zeroed when a table is absent).
pub(crate) fn wrap_sfnt(
    program: &[u8],
    family: &str,
    style: &str,
    weight: u16,
    italic: bool,
) -> Vec<u8> {
    let mut panose = [0u8; 10];
    let mut unicode_range = [0u32; 4];
    let mut code_page_range = [0u32; 2];
    let mut fs_type = 0u16;
    let mut checksum_adjustment = 0u32;
    for (tag, data) in tables(program) {
        match &tag {
            b"OS/2" if data.len() >= 86 => {
                panose.copy_from_slice(&data[32..42]);
                fs_type = u16::from_le_bytes([data[8], data[9]]);
                for (i, slot) in unicode_range.iter_mut().enumerate() {
                    let o = 42 + i * 4;
                    *slot = u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
                }
                for (i, slot) in code_page_range.iter_mut().enumerate() {
                    let o = 78 + i * 4;
                    *slot = u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
                }
            }
            b"head" if data.len() >= 12 => {
                checksum_adjustment = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
            }
            _ => {}
        }
    }
    wrap(
        program,
        &EotHeader {
            family,
            style,
            weight,
            italic,
            panose,
            unicode_range,
            code_page_range,
            checksum_adjustment,
            fs_type,
        },
    )
}

/// `(tag, data)` of every table of a single-font sfnt (empty for anything else).
fn tables(program: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    if program.len() < 12 || &program[0..4] == b"ttcf" {
        return out;
    }
    let count = u16::from_be_bytes([program[4], program[5]]) as usize;
    for i in 0..count {
        let rec = 12 + i * 16;
        if rec + 16 > program.len() {
            break;
        }
        let tag = [
            program[rec],
            program[rec + 1],
            program[rec + 2],
            program[rec + 3],
        ];
        let off = u32::from_be_bytes([
            program[rec + 8],
            program[rec + 9],
            program[rec + 10],
            program[rec + 11],
        ]) as usize;
        let len = u32::from_be_bytes([
            program[rec + 12],
            program[rec + 13],
            program[rec + 14],
            program[rec + 15],
        ]) as usize;
        if off + len <= program.len() {
            out.push((tag, &program[off..off + len]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed >> 33
    }

    #[test]
    fn wrap_round_trips_through_decode() {
        let program: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let eot = wrap(
            &program,
            &EotHeader {
                family: "Probe Sans",
                style: "Bold",
                weight: 700,
                italic: false,
                panose: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                unicode_range: [1, 2, 3, 4],
                code_page_range: [5, 6],
                checksum_adjustment: 0xDEAD_BEEF,
                fs_type: 0,
            },
        );
        let face = decode(&eot).expect("decodes");
        assert_eq!(
            face.data, program,
            "program survives the container verbatim"
        );
        let u32_at = |o: usize| u32::from_le_bytes([eot[o], eot[o + 1], eot[o + 2], eot[o + 3]]);
        assert_eq!(u32_at(0) as usize, eot.len());
        assert_eq!(u32_at(4) as usize, program.len());
        assert_eq!(u32_at(8), 0x0002_0001);
        assert_eq!(u32_at(12), 0, "uncompressed, unencrypted");
        assert_eq!(u16::from_le_bytes([eot[34], eot[35]]), 0x504C, "EOT magic");
        let family = "Probe Sans"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect::<Vec<u8>>();
        // The 80-byte header, then Padding1 + FamilyNameSize, then the name.
        assert_eq!(&eot[84..84 + family.len()], &family[..]);
    }

    #[test]
    fn random_input_never_panics() {
        let mut seed = 7;
        for _ in 0..20_000 {
            let len = (lcg(&mut seed) % 400) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| lcg(&mut seed) as u8).collect();
            let _ = mtx(&bytes);
            if bytes.len() >= 82 {
                let total = bytes.len() as u32;
                bytes[0..4].copy_from_slice(&total.to_le_bytes());
                bytes[4..8].copy_from_slice(&(total - 82).to_le_bytes());
                bytes[12..16].copy_from_slice(&TTCOMPRESSED.to_le_bytes());
            }
            let _ = decode(&bytes);
        }
    }
}
