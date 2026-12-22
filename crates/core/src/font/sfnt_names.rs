//! Give an sfnt font program the **family name a renderer can match it by**.
//!
//! PDF subsetters routinely strip a font's `name` table (it is the first thing
//! dropped to save bytes), and the engine's own sfnt repair writes a placeholder
//! holding a single PostScript name. A font embedded in an Office package is
//! matched by its *family + style* names, so a nameless program is never used:
//! the renderer silently substitutes another face, with other metrics.
//!
//! [`set_sfnt_names`] rebuilds the program with a complete `name` table (family,
//! style, full, PostScript and typographic names, Windows/Unicode encoded) and
//! with `OS/2`/`head` style bits that agree with it. Every other table — glyphs,
//! metrics, `cmap`, hinting — is carried over byte for byte.

use super::cff_to_otf::assemble_sfnt;

/// Rebuild `program` with `family` / `style` as its name-table identity and
/// `weight` / `italic` as its `OS/2` + `head` style. `None` for anything that is
/// not a single-font sfnt (a `ttcf` collection, a truncated directory).
pub(crate) fn set_sfnt_names(
    program: &[u8],
    family: &str,
    style: &str,
    weight: u16,
    italic: bool,
) -> Option<Vec<u8>> {
    if program.len() < 12 {
        return None;
    }
    let flavor = u32::from_be_bytes([program[0], program[1], program[2], program[3]]);
    if &program[0..4] == b"ttcf" {
        return None;
    }
    let num_tables = u16::from_be_bytes([program[4], program[5]]) as usize;
    let bold = style.eq_ignore_ascii_case("bold") || style.eq_ignore_ascii_case("bold italic");
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        if rec + 16 > program.len() {
            return None;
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
        if off + len > program.len() {
            continue;
        }
        if &tag == b"name" || &tag == b"DSIG" {
            continue;
        }
        let mut data = program[off..off + len].to_vec();
        match &tag {
            b"OS/2" if data.len() >= 64 => {
                data[4..6].copy_from_slice(&weight.clamp(1, 1000).to_be_bytes());
                let mut selection = u16::from_be_bytes([data[62], data[63]]);
                // Clear italic (0), bold (5), regular (6); set what applies.
                selection &= !(1 | 1 << 5 | 1 << 6);
                if italic {
                    selection |= 1;
                }
                if bold {
                    selection |= 1 << 5;
                }
                if !italic && !bold {
                    selection |= 1 << 6;
                }
                data[62..64].copy_from_slice(&selection.to_be_bytes());
            }
            b"head" if data.len() >= 46 => {
                // checkSumAdjustment is recomputed by `assemble_sfnt`, which
                // expects the field to be zero while it sums the font.
                data[8..12].copy_from_slice(&[0, 0, 0, 0]);
                let mut mac_style = u16::from_be_bytes([data[44], data[45]]);
                mac_style &= !(1 | 2);
                if bold {
                    mac_style |= 1;
                }
                if italic {
                    mac_style |= 2;
                }
                data[44..46].copy_from_slice(&mac_style.to_be_bytes());
            }
            _ => {}
        }
        tables.push((tag, data));
    }
    tables.push((*b"name", name_table(family, style)));
    tables.sort_by(|a, b| a.0.cmp(&b.0));
    let mut dir: Vec<(&[u8; 4], Vec<u8>)> = tables
        .iter()
        .map(|(tag, data)| (tag, data.clone()))
        .collect();
    Some(assemble_sfnt(flavor, &mut dir))
}

/// A format-0 `name` table: Windows platform (3), Unicode BMP (1), US English
/// (0x409) records for the family (1), style (2), unique id (3), full name (4),
/// PostScript name (6) and typographic family/subfamily (16/17).
fn name_table(family: &str, style: &str) -> Vec<u8> {
    let regular = style.eq_ignore_ascii_case("regular");
    let full = if regular {
        family.to_string()
    } else {
        format!("{family} {style}")
    };
    let postscript = format!(
        "{}-{}",
        family.split_whitespace().collect::<String>(),
        style.split_whitespace().collect::<String>()
    );
    let entries: [(u16, String); 7] = [
        (1, family.to_string()),
        (2, style.to_string()),
        (3, format!("gigapdf:{full}")),
        (4, full.clone()),
        (6, postscript),
        (16, family.to_string()),
        (17, style.to_string()),
    ];
    let count = entries.len() as u16;
    let storage = 6 + entries.len() * 12;
    let mut table = Vec::new();
    table.extend_from_slice(&0u16.to_be_bytes()); // format
    table.extend_from_slice(&count.to_be_bytes());
    table.extend_from_slice(&(storage as u16).to_be_bytes());
    let mut strings: Vec<u8> = Vec::new();
    for (id, value) in &entries {
        let utf16: Vec<u8> = value.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        table.extend_from_slice(&3u16.to_be_bytes()); // platform: Windows
        table.extend_from_slice(&1u16.to_be_bytes()); // encoding: Unicode BMP
        table.extend_from_slice(&0x0409u16.to_be_bytes()); // language: en-US
        table.extend_from_slice(&id.to_be_bytes());
        table.extend_from_slice(&(utf16.len() as u16).to_be_bytes());
        table.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        strings.extend_from_slice(&utf16);
    }
    table.extend_from_slice(&strings);
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal sfnt directory with `head`, `OS/2` and a stale `name`.
    fn sample() -> Vec<u8> {
        let mut head = vec![0u8; 54];
        head[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        let mut os2 = vec![0u8; 96];
        os2[4..6].copy_from_slice(&400u16.to_be_bytes());
        os2[62..64].copy_from_slice(&(1u16 << 6).to_be_bytes());
        let tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"head", head),
            (*b"OS/2", os2),
            (*b"name", vec![0, 1, 0, 0, 0, 0]),
        ];
        let mut dir: Vec<(&[u8; 4], Vec<u8>)> =
            tables.iter().map(|(t, d)| (t, d.clone())).collect();
        assemble_sfnt(0x0001_0000, &mut dir)
    }

    #[test]
    fn writes_family_and_style_and_keeps_other_tables() {
        let out = set_sfnt_names(&sample(), "Probe Sans", "Bold", 700, false).expect("rebuilt");
        // The rebuilt directory still carries head and OS/2, plus the new name.
        let count = u16::from_be_bytes([out[4], out[5]]) as usize;
        let tags: Vec<String> = (0..count)
            .map(|i| String::from_utf8_lossy(&out[12 + i * 16..16 + i * 16]).into_owned())
            .collect();
        assert_eq!(tags, vec!["OS/2", "head", "name"]);
        // The name table resolves back to the requested identity.
        let (family, style) = read_names(&out);
        assert_eq!(family, "Probe Sans");
        assert_eq!(style, "Bold");
        // The style bits agree: OS/2 weight 700, bold selected, head macStyle bold.
        let os2 = table_data(&out, b"OS/2").unwrap();
        assert_eq!(u16::from_be_bytes([os2[4], os2[5]]), 700);
        assert_eq!(u16::from_be_bytes([os2[62], os2[63]]) & (1 << 5), 1 << 5);
        let head = table_data(&out, b"head").unwrap();
        assert_eq!(u16::from_be_bytes([head[44], head[45]]) & 1, 1);
    }

    #[test]
    fn italic_and_regular_bits() {
        let out = set_sfnt_names(&sample(), "Probe", "Italic", 400, true).unwrap();
        let os2 = table_data(&out, b"OS/2").unwrap();
        let selection = u16::from_be_bytes([os2[62], os2[63]]);
        assert_eq!(selection & 1, 1, "italic bit");
        assert_eq!(selection & (1 << 6), 0, "regular bit cleared");
        let (_, style) = read_names(&out);
        assert_eq!(style, "Italic");
    }

    #[test]
    fn rejects_a_collection() {
        let mut ttc = b"ttcf".to_vec();
        ttc.extend_from_slice(&[0; 16]);
        assert!(set_sfnt_names(&ttc, "X", "Regular", 400, false).is_none());
    }

    fn table_data(font: &[u8], want: &[u8; 4]) -> Option<Vec<u8>> {
        let count = u16::from_be_bytes([font[4], font[5]]) as usize;
        for i in 0..count {
            let rec = 12 + i * 16;
            if &font[rec..rec + 4] == want {
                let off = u32::from_be_bytes([
                    font[rec + 8],
                    font[rec + 9],
                    font[rec + 10],
                    font[rec + 11],
                ]) as usize;
                let len = u32::from_be_bytes([
                    font[rec + 12],
                    font[rec + 13],
                    font[rec + 14],
                    font[rec + 15],
                ]) as usize;
                return Some(font[off..off + len].to_vec());
            }
        }
        None
    }

    fn read_names(font: &[u8]) -> (String, String) {
        let name = table_data(font, b"name").unwrap();
        let count = u16::from_be_bytes([name[2], name[3]]) as usize;
        let storage = u16::from_be_bytes([name[4], name[5]]) as usize;
        let mut out = (String::new(), String::new());
        for i in 0..count {
            let rec = 6 + i * 12;
            let id = u16::from_be_bytes([name[rec + 6], name[rec + 7]]);
            let len = u16::from_be_bytes([name[rec + 8], name[rec + 9]]) as usize;
            let off = storage + u16::from_be_bytes([name[rec + 10], name[rec + 11]]) as usize;
            let raw = &name[off..off + len];
            let text: String = raw
                .chunks_exact(2)
                .map(|c| char::from_u32(u16::from_be_bytes([c[0], c[1]]) as u32).unwrap_or('?'))
                .collect();
            if id == 1 {
                out.0 = text;
            } else if id == 2 {
                out.1 = text;
            }
        }
        out
    }
}
