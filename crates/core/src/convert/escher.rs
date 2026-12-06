use std::collections::BTreeMap;

const CONTAINER: u16 = 0x000F;
const BSTORE_CONTAINER: u16 = 0xF001;
const SPGR_CONTAINER: u16 = 0xF003;
const SP_CONTAINER: u16 = 0xF004;
const BSE: u16 = 0xF007;
const FSP: u16 = 0xF00A;
const FOPT: u16 = 0xF00B;
const CLIENT_TEXTBOX: u16 = 0xF00D;
const CHILD_ANCHOR: u16 = 0xF00F;
const CLIENT_ANCHOR: u16 = 0xF010;
const BLIP_TYPES: &[u16] = &[0xF01A, 0xF01B, 0xF01D, 0xF01E, 0xF01F, 0xF029, 0xF02A];
const MAX_RECORDS: usize = 1 << 18;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClientAnchor {
    pub left_col: usize,
    pub left_dx: usize,
    pub top_row: usize,
    pub top_dy: usize,
    pub right_col: usize,
    pub right_dx: usize,
    pub bottom_row: usize,
    pub bottom_dy: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrawingReference {
    pub picture_id: u32,
    pub anchor: ClientAnchor,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChildAnchor {
    pub x: i32,
    pub y: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureReference {
    pub picture_id: u32,
    pub anchor: ChildAnchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShapeReference {
    pub shape_type: u16,
    pub anchor: ChildAnchor,
    pub fill: Option<u32>,
    pub stroke: Option<u32>,
    pub stroke_width_emu: Option<u32>,
    pub has_text: bool,
}

#[derive(Clone, Copy)]
struct Record<'a> {
    ver: u16,
    instance: u16,
    typ: u16,
    data: &'a [u8],
}

fn record_at(data: &[u8], offset: usize) -> Option<(Record<'_>, usize)> {
    let ver = u16::from_le_bytes([*data.get(offset)?, *data.get(offset + 1)?]);
    let typ = u16::from_le_bytes([*data.get(offset + 2)?, *data.get(offset + 3)?]);
    let len = u32::from_le_bytes([
        *data.get(offset + 4)?,
        *data.get(offset + 5)?,
        *data.get(offset + 6)?,
        *data.get(offset + 7)?,
    ]) as usize;
    let start = offset.checked_add(8)?;
    let end = start.checked_add(len)?;
    let body = data.get(start..end)?;
    Some((
        Record {
            ver,
            instance: ver >> 4,
            typ,
            data: body,
        },
        end,
    ))
}

fn walk(data: &[u8], visitor: &mut impl FnMut(Record<'_>)) {
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        visitor(record);
        if record.ver & CONTAINER == CONTAINER {
            walk(record.data, visitor);
        }
        offset = next;
        steps += 1;
    }
}

fn embedded_blip(data: &[u8]) -> Option<Vec<u8>> {
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let Some((record, _)) = record_at(data, offset) else {
            offset += 1;
            continue;
        };
        if BLIP_TYPES.contains(&record.typ) {
            if let Some(bytes) = decode_blip(record.typ, record.data) {
                return Some(bytes);
            }
        }
        offset += 1;
    }
    None
}

fn scan_blips(data: &[u8], out: &mut Vec<Vec<u8>>) {
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        if let Some((record, _)) = record_at(data, offset) {
            if BLIP_TYPES.contains(&record.typ) {
                if let Some(bytes) = decode_blip(record.typ, record.data) {
                    if !out.contains(&bytes) {
                        out.push(bytes);
                    }
                }
            }
        }
        offset += 1;
    }
}

pub(crate) fn collect_blips(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    walk(data, &mut |record| {
        if record.typ == BSE {
            if let Some(bytes) = embedded_blip(record.data) {
                out.push(bytes);
            }
        } else if BLIP_TYPES.contains(&record.typ) {
            if let Some(bytes) = decode_blip(record.typ, record.data) {
                out.push(bytes);
            }
        }
    });
    if out.is_empty() {
        scan_blips(data, &mut out);
    }
    out
}

fn decode_blip(typ: u16, data: &[u8]) -> Option<Vec<u8>> {
    let search = data.len().min(128);
    for (offset, byte) in data[..search].iter().copied().enumerate() {
        let remaining = &data[offset..];
        match byte {
            0x89 if remaining.starts_with(b"\x89PNG\r\n\x1a\n") => {
                let end = remaining
                    .windows(8)
                    .position(|window| window == b"IEND\xAE\x42\x60\x82")
                    .map(|position| position + 8)
                    .unwrap_or(remaining.len());
                return Some(remaining[..end].to_vec());
            }
            0xFF if remaining.starts_with(&[0xFF, 0xD8, 0xFF]) => {
                let end = remaining
                    .windows(2)
                    .position(|window| window == [0xFF, 0xD9])
                    .map(|position| position + 2)
                    .unwrap_or(remaining.len());
                return Some(remaining[..end].to_vec());
            }
            0xD7 if remaining.starts_with(&[0xD7, 0xCD, 0xC6, 0x9A]) => {
                return Some(remaining.to_vec());
            }
            0x01 if remaining.len() >= 44 && &remaining[40..44] == b" EMF" => {
                return Some(remaining.to_vec());
            }
            0x49 if remaining.starts_with(&[0x49, 0x49, 0x2A, 0x00]) => {
                return Some(remaining.to_vec());
            }
            0x4D if remaining.starts_with(&[0x4D, 0x4D, 0x00, 0x2A]) => {
                return Some(remaining.to_vec());
            }
            _ => {}
        }
    }
    if matches!(typ, 0xF01A | 0xF01B | 0xF01F) {
        let search = data.len().min(128);
        for offset in 0..search.saturating_sub(1) {
            let header = u16::from_be_bytes([data[offset], data[offset + 1]]);
            if data[offset] & 0x0F != 8 || !header.is_multiple_of(31) {
                continue;
            }
            if let Ok(decoded) = crate::filters::inflate::flate_decode(&data[offset..]) {
                if let Some(bytes) = decode_blip(typ, &decoded) {
                    return Some(bytes);
                }
            }
        }
        for offset in 16..=17.min(data.len()) {
            if let Ok(decoded) = crate::filters::inflate::inflate(&data[offset..]) {
                if let Some(bytes) = decode_blip(typ, &decoded) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

fn drawing_references_into(data: &[u8], out: &mut Vec<DrawingReference>) {
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        if record.typ == SP_CONTAINER {
            if let Some(reference) = drawing_reference(record.data) {
                out.push(reference);
            }
        } else if matches!(record.typ, SPGR_CONTAINER | BSTORE_CONTAINER)
            || record.ver & CONTAINER == CONTAINER
        {
            drawing_references_into(record.data, out);
        }
        offset = next;
        steps += 1;
    }
}

fn drawing_reference(data: &[u8]) -> Option<DrawingReference> {
    let mut picture_id = None;
    let mut anchor = None;
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        match record.typ {
            FOPT => {
                for property in record.data.chunks_exact(6) {
                    let id = u16::from_le_bytes([property[0], property[1]]) & 0x3FFF;
                    if id == 0x0104 {
                        picture_id = Some(u32::from_le_bytes([
                            property[2],
                            property[3],
                            property[4],
                            property[5],
                        ]));
                    }
                }
            }
            CLIENT_ANCHOR => {
                let value = |index: usize| {
                    // ClientAnchor opens with a 16-bit flags field, then the
                    // eight coordinate/offset words (MS-XLS drawing records).
                    let offset = (index + 1) * 2;
                    Some(u16::from_le_bytes([
                        *record.data.get(offset)?,
                        *record.data.get(offset + 1)?,
                    ]) as usize)
                };
                anchor = Some(ClientAnchor {
                    left_col: value(0)?,
                    left_dx: value(1)?,
                    top_row: value(2)?,
                    top_dy: value(3)?,
                    right_col: value(4)?,
                    right_dx: value(5)?,
                    bottom_row: value(6)?,
                    bottom_dy: value(7)?,
                });
            }
            _ => {}
        }
        offset = next;
        steps += 1;
    }
    Some(DrawingReference {
        picture_id: picture_id?,
        anchor: anchor?,
    })
}

pub(crate) fn drawing_references(data: &[u8]) -> Vec<DrawingReference> {
    let mut out = Vec::new();
    drawing_references_into(data, &mut out);
    out
}

fn shape_references_into(data: &[u8], out: &mut Vec<ShapeReference>) {
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        if record.typ == SP_CONTAINER {
            if let Some(reference) = shape_reference(record.data) {
                out.push(reference);
            }
        } else if record.ver & CONTAINER == CONTAINER {
            shape_references_into(record.data, out);
        }
        offset = next;
        steps += 1;
    }
}

fn shape_reference(data: &[u8]) -> Option<ShapeReference> {
    let anchor = slide_anchor(data)?;
    let mut shape_type = 0;
    let mut fill = None;
    let mut stroke = None;
    let mut stroke_width_emu = None;
    let mut has_text = false;
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        match record.typ {
            FSP => shape_type = record.instance,
            CLIENT_TEXTBOX => has_text = true,
            FOPT => {
                for property in record.data.chunks_exact(6) {
                    let id = u16::from_le_bytes([property[0], property[1]]) & 0x3FFF;
                    let value =
                        u32::from_le_bytes([property[2], property[3], property[4], property[5]]);
                    match id {
                        0x0181 => fill = Some(value),
                        0x01C0 => stroke = Some(value),
                        0x01CB => stroke_width_emu = Some(value),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if next <= offset {
            break;
        }
        offset = next;
        steps += 1;
    }
    Some(ShapeReference {
        shape_type,
        anchor,
        fill,
        stroke,
        stroke_width_emu,
        has_text,
    })
}

pub(crate) fn shape_references(data: &[u8]) -> Vec<ShapeReference> {
    let mut out = Vec::new();
    shape_references_into(data, &mut out);
    out
}

fn picture_references_into(data: &[u8], out: &mut Vec<PictureReference>) {
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        if record.typ == SP_CONTAINER {
            if let Some(reference) = picture_reference(record.data) {
                out.push(reference);
            }
        } else if matches!(record.typ, SPGR_CONTAINER | BSTORE_CONTAINER)
            || record.ver & CONTAINER == CONTAINER
        {
            picture_references_into(record.data, out);
        }
        offset = next;
        steps += 1;
    }
}

fn decode_child_anchor(data: &[u8]) -> Option<ChildAnchor> {
    let value = |index: usize| {
        let offset = index.checked_mul(4)?;
        Some(i32::from_le_bytes([
            *data.get(offset)?,
            *data.get(offset + 1)?,
            *data.get(offset + 2)?,
            *data.get(offset + 3)?,
        ]))
    };
    Some(ChildAnchor {
        x: value(0)?,
        y: value(1)?,
        right: value(2)?,
        bottom: value(3)?,
    })
}

fn decode_ppt_client_anchor(data: &[u8]) -> Option<ChildAnchor> {
    let value = |index: usize| {
        let offset = index.checked_mul(2)?;
        Some(u16::from_le_bytes([*data.get(offset)?, *data.get(offset + 1)?]) as i32)
    };
    Some(ChildAnchor {
        y: value(0)?,
        x: value(1)?,
        right: value(2)?,
        bottom: value(3)?,
    })
}

pub(crate) fn slide_anchor(data: &[u8]) -> Option<ChildAnchor> {
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let (record, next) = record_at(data, offset)?;
        match record.typ {
            CHILD_ANCHOR => return decode_child_anchor(record.data),
            CLIENT_ANCHOR => return decode_ppt_client_anchor(record.data),
            _ => {}
        }
        offset = next;
        steps += 1;
    }
    None
}

fn picture_reference(data: &[u8]) -> Option<PictureReference> {
    let mut picture_id = None;
    let mut anchor = None;
    let mut offset = 0usize;
    let mut steps = 0usize;
    while offset + 8 <= data.len() && steps < MAX_RECORDS {
        let Some((record, next)) = record_at(data, offset) else {
            break;
        };
        if next <= offset {
            break;
        }
        match record.typ {
            FOPT => {
                for property in record.data.chunks_exact(6) {
                    let id = u16::from_le_bytes([property[0], property[1]]) & 0x3FFF;
                    if id == 0x0104 {
                        picture_id = Some(u32::from_le_bytes([
                            property[2],
                            property[3],
                            property[4],
                            property[5],
                        ]));
                    }
                }
            }
            CHILD_ANCHOR => anchor = decode_child_anchor(record.data),
            CLIENT_ANCHOR => anchor = decode_ppt_client_anchor(record.data),
            _ => {}
        }
        offset = next;
        steps += 1;
    }
    Some(PictureReference {
        picture_id: picture_id?,
        anchor: anchor?,
    })
}

pub(crate) fn picture_references(data: &[u8]) -> Vec<PictureReference> {
    let mut out = Vec::new();
    picture_references_into(data, &mut out);
    out
}

pub(crate) fn anchor_extent(
    anchor: &ClientAnchor,
    col_widths: &[f64],
    row_heights: &BTreeMap<usize, f64>,
) -> (f64, f64, f64, f64) {
    let point = |col: usize, row: usize, dx: usize, dy: usize| {
        let x = col_widths.iter().take(col).sum::<f64>()
            + col_widths.get(col).copied().unwrap_or(64.0) * dx as f64 / 1024.0;
        let y = (0..row)
            .map(|index| row_heights.get(&index).copied().unwrap_or(15.0))
            .sum::<f64>()
            + row_heights.get(&row).copied().unwrap_or(15.0) * dy as f64 / 256.0;
        (x, y)
    };
    let (x0, y0) = point(
        anchor.left_col,
        anchor.top_row,
        anchor.left_dx,
        anchor.top_dy,
    );
    let (x1, y1) = point(
        anchor.right_col,
        anchor.bottom_row,
        anchor.right_dx,
        anchor.bottom_dy,
    );
    (x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(ver: u16, typ: u16, data: &[u8]) -> Vec<u8> {
        let mut out = vec![ver as u8, (ver >> 8) as u8];
        out.extend_from_slice(&typ.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    fn png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(b"fixture");
        bytes.extend_from_slice(b"IEND\xAE\x42\x60\x82");
        bytes
    }

    #[test]
    fn blip_bytes_are_recovered_without_uid_or_trailing_records() {
        let image = png();
        let mut body = vec![0x55; 16];
        body.extend_from_slice(&image);
        let data = record(2, 0xF01E, &body);
        assert_eq!(collect_blips(&data), vec![image]);
    }

    #[test]
    fn compressed_emf_blip_is_found_after_its_extended_header() {
        let mut emf = vec![0u8; 88];
        emf[0] = 1;
        emf[40..44].copy_from_slice(b" EMF");
        let mut compressed = vec![0x78, 0x9C];
        compressed.extend_from_slice(&crate::filters::deflate::deflate(&emf));
        let mut body = vec![0x55; 50];
        body.extend_from_slice(&compressed);
        let data = record(0, 0xF01A, &body);
        assert_eq!(collect_blips(&data), vec![emf]);
    }

    #[test]
    fn bse_embedded_blip_is_found_by_a_bounded_record_scan() {
        let image = png();
        let mut body = vec![0x55; 16];
        body.extend_from_slice(&image);
        let blip = record(2, 0xF01E, &body);
        let mut bse_body = vec![0xAA; 37];
        bse_body.extend_from_slice(&blip);
        let bse = record(2, BSE, &bse_body);
        assert_eq!(collect_blips(&bse), vec![image]);
    }

    #[test]
    fn drawing_reference_combines_pib_and_client_anchor() {
        let mut fopt = vec![0x04, 0x01];
        fopt.extend_from_slice(&7u32.to_le_bytes());
        let mut anchor = vec![0xAA, 0xBB];
        for value in [1u16, 2, 3, 4, 5, 6, 7, 8] {
            anchor.extend_from_slice(&value.to_le_bytes());
        }
        let mut shape = record(0, FOPT, &fopt);
        shape.extend_from_slice(&record(0, CLIENT_ANCHOR, &anchor));
        let data = record(CONTAINER, SP_CONTAINER, &shape);
        assert_eq!(
            drawing_references(&data),
            vec![DrawingReference {
                picture_id: 7,
                anchor: ClientAnchor {
                    left_col: 1,
                    left_dx: 2,
                    top_row: 3,
                    top_dy: 4,
                    right_col: 5,
                    right_dx: 6,
                    bottom_row: 7,
                    bottom_dy: 8,
                },
            }]
        );
    }

    #[test]
    fn duplicate_blips_keep_their_distinct_picture_slots() {
        let mut body = vec![0x55; 17];
        body.extend_from_slice(&png());
        let first = record(2, 0xF01E, &body);
        let data = [first.clone(), first].concat();
        assert_eq!(collect_blips(&data), vec![png(), png()]);
    }

    #[test]
    fn ppt_picture_reference_combines_pib_and_child_anchor() {
        let mut fopt = vec![0x04, 0x01];
        fopt.extend_from_slice(&1u32.to_le_bytes());
        let mut anchor = Vec::new();
        for value in [80i32, 160, 2480, 1360] {
            anchor.extend_from_slice(&value.to_le_bytes());
        }
        let mut shape = record(0, FOPT, &fopt);
        shape.extend_from_slice(&record(0, 0xF00F, &anchor));
        let data = record(CONTAINER, SP_CONTAINER, &shape);
        assert_eq!(
            picture_references(&data),
            vec![PictureReference {
                picture_id: 1,
                anchor: ChildAnchor {
                    x: 80,
                    y: 160,
                    right: 2480,
                    bottom: 1360,
                },
            }]
        );
    }

    #[test]
    fn ppt_shape_reference_reads_type_and_paint() {
        let mut fopt = Vec::new();
        for (id, value) in [
            (0x0181u16, 0x0097C920u32),
            (0x01C0, 0x00BB7E4A),
            (0x01CB, 9360),
        ] {
            fopt.extend_from_slice(&id.to_le_bytes());
            fopt.extend_from_slice(&value.to_le_bytes());
        }
        let mut anchor = Vec::new();
        for value in [1152u16, 5069, 6221, 2304] {
            anchor.extend_from_slice(&value.to_le_bytes());
        }
        let mut shape = record(2 | (3 << 4), 0xF00A, &[0; 8]);
        shape.extend_from_slice(&record(3, FOPT, &fopt));
        shape.extend_from_slice(&record(0, CLIENT_ANCHOR, &anchor));
        let data = record(CONTAINER, SP_CONTAINER, &shape);
        assert_eq!(
            shape_references(&data),
            vec![ShapeReference {
                shape_type: 3,
                anchor: ChildAnchor {
                    x: 5069,
                    y: 1152,
                    right: 6221,
                    bottom: 2304
                },
                fill: Some(0x0097C920),
                stroke: Some(0x00BB7E4A),
                stroke_width_emu: Some(9360),
                has_text: false,
            }]
        );
    }

    #[test]
    fn ppt_client_anchor_uses_top_left_right_bottom_order() {
        let mut fopt = vec![0x04, 0x01];
        fopt.extend_from_slice(&2u32.to_le_bytes());
        let mut anchor = Vec::new();
        for value in [1152u16, 5069, 6221, 2304] {
            anchor.extend_from_slice(&value.to_le_bytes());
        }
        let mut shape = record(0, FOPT, &fopt);
        shape.extend_from_slice(&record(0, CLIENT_ANCHOR, &anchor));
        let data = record(CONTAINER, SP_CONTAINER, &shape);
        assert_eq!(
            picture_references(&data)[0].anchor,
            ChildAnchor {
                x: 5069,
                y: 1152,
                right: 6221,
                bottom: 2304,
            }
        );
    }

    #[test]
    fn malformed_record_is_ignored_without_panicking() {
        assert!(collect_blips(&[0xF0, 0x01, 0x1E]).is_empty());
        assert!(drawing_references(&[0xFF; 7]).is_empty());
    }
}
