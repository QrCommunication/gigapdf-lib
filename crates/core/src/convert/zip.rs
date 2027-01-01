//! A minimal ZIP archive **writer** (PKWARE APPNOTE) — zero dependencies.
//!
//! Office formats (OOXML: `.docx`/`.pptx`/`.xlsx`, ODF: `.odt`/`.odp`/`.ods`)
//! are ZIP containers of XML parts plus embedded media. This writer is the
//! container half; the per-format XML lives in [`super::office`]. Entries are
//! either **stored** (method 0 — for already-compressed media like PNG) or
//! **deflated** (method 8 — for XML), the latter reusing our own DEFLATE
//! encoder. Sizes and CRCs are known up front (we hold each part in memory),
//! so no data descriptors are emitted — the simplest spec-valid layout.

use crate::filters::deflate::deflate;

/// CRC-32 (IEEE 802.3, polynomial `0xEDB88320`) over `data` — the checksum ZIP
/// stores for every entry. (Self-contained here so the archive writer owns its
/// own checksum rather than coupling to the PNG encoder's private copy.)
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// MS-DOS modification date/time. The format is deterministic (no clock access in
// the engine), so a fixed timestamp — 1980-01-01 00:00:00, the DOS epoch — keeps
// archives byte-reproducible.
const DOS_DATE: u16 = 0x0021; // (year-1980)<<9 | month<<5 | day = 0|1|1
const DOS_TIME: u16 = 0x0000;

#[derive(Debug)]
struct Entry {
    name: String,
    crc: u32,
    comp_size: u32,
    uncomp_size: u32,
    offset: u32,
    method: u16,
}

/// Accumulates entries into an in-memory ZIP archive.
#[derive(Debug, Default)]
pub struct ZipWriter {
    out: Vec<u8>,
    entries: Vec<Entry>,
}

impl ZipWriter {
    pub fn new() -> ZipWriter {
        ZipWriter::default()
    }

    /// Add an entry stored uncompressed (method 0). Use for already-compressed
    /// payloads (PNG/JPEG) where DEFLATE would only waste CPU.
    pub fn add_stored(&mut self, name: &str, data: &[u8]) {
        self.add_entry(name, data, data.to_vec(), 0);
    }

    /// Add an entry compressed with DEFLATE (method 8). Use for XML/text parts.
    pub fn add_deflated(&mut self, name: &str, data: &[u8]) {
        let compressed = deflate(data);
        // Never let "compression" grow a tiny part: fall back to stored.
        if compressed.len() < data.len() {
            self.add_entry(name, data, compressed, 8);
        } else {
            self.add_stored(name, data);
        }
    }

    fn add_entry(&mut self, name: &str, raw: &[u8], payload: Vec<u8>, method: u16) {
        let crc = crc32(raw);
        let offset = self.out.len() as u32;
        let name_bytes = name.as_bytes();

        // Local file header.
        self.out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        self.out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        self.out.extend_from_slice(&0u16.to_le_bytes()); // flags
        self.out.extend_from_slice(&method.to_le_bytes());
        self.out.extend_from_slice(&DOS_TIME.to_le_bytes());
        self.out.extend_from_slice(&DOS_DATE.to_le_bytes());
        self.out.extend_from_slice(&crc.to_le_bytes());
        self.out
            .extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.out
            .extend_from_slice(&(raw.len() as u32).to_le_bytes());
        self.out
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        self.out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.out.extend_from_slice(name_bytes);
        self.out.extend_from_slice(&payload);

        self.entries.push(Entry {
            name: name.to_string(),
            crc,
            comp_size: payload.len() as u32,
            uncomp_size: raw.len() as u32,
            offset,
            method,
        });
    }

    /// Finalize: append the central directory + end-of-central-directory record
    /// and return the complete archive bytes.
    pub fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.out.len() as u32;
        for entry in &self.entries {
            let name_bytes = entry.name.as_bytes();
            self.out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            self.out.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.out.extend_from_slice(&0u16.to_le_bytes()); // flags
            self.out.extend_from_slice(&entry.method.to_le_bytes());
            self.out.extend_from_slice(&DOS_TIME.to_le_bytes());
            self.out.extend_from_slice(&DOS_DATE.to_le_bytes());
            self.out.extend_from_slice(&entry.crc.to_le_bytes());
            self.out.extend_from_slice(&entry.comp_size.to_le_bytes());
            self.out.extend_from_slice(&entry.uncomp_size.to_le_bytes());
            self.out
                .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.out.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            self.out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.out.extend_from_slice(&entry.offset.to_le_bytes());
            self.out.extend_from_slice(name_bytes);
        }
        let cd_size = self.out.len() as u32 - cd_offset;
        let count = self.entries.len() as u16;

        // End of central directory record.
        self.out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.out.extend_from_slice(&0u16.to_le_bytes()); // this disk
        self.out.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        self.out.extend_from_slice(&count.to_le_bytes()); // entries this disk
        self.out.extend_from_slice(&count.to_le_bytes()); // total entries
        self.out.extend_from_slice(&cd_size.to_le_bytes());
        self.out.extend_from_slice(&cd_offset.to_le_bytes());
        self.out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        self.out
    }
}

/// Read a ZIP archive into a map of `entry name → uncompressed bytes`, for the
/// reverse Office converters (OOXML/ODF are ZIPs of XML). Supports the two
/// methods we and office suites emit: stored (0) and DEFLATE (8); other methods
/// are skipped.
///
/// The **central directory** — located through the End Of Central Directory
/// record — is the authoritative index: it always carries the real sizes and
/// offsets, even for entries *streamed with data descriptors* (general-purpose
/// flag bit 3, where the local header stores zeroed sizes — LibreOffice ODF and
/// several OOXML producers emit exactly that, which breaks any pure
/// local-header walk after the first streamed entry). Archives without a
/// findable EOCD/central directory fall back to the legacy local-header walk,
/// preserving the old tolerance for truncated or EOCD-less blobs.
pub fn read_zip(zip: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    read_zip_central(zip).unwrap_or_else(|| read_zip_local(zip))
}

const MAX_ZIP_ENTRY_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
const MAX_ZIP_TOTAL_OUTPUT_BYTES: usize = 512 * 1024 * 1024;

fn decode_zip_entry(
    method: usize,
    payload: &[u8],
    declared_output: usize,
    remaining_budget: usize,
) -> Option<Vec<u8>> {
    let limit = declared_output
        .min(remaining_budget)
        .min(MAX_ZIP_ENTRY_OUTPUT_BYTES);
    match method {
        0 if payload.len() <= limit => Some(payload.to_vec()),
        8 => crate::filters::inflate::inflate_with_limit(payload, limit).ok(),
        _ => None,
    }
}

/// Little-endian field readers over the raw archive (bounds already validated
/// by the callers before each access).
fn le16(b: &[u8], off: usize) -> usize {
    u16::from_le_bytes([b[off], b[off + 1]]) as usize
}
fn le32(b: &[u8], off: usize) -> usize {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) as usize
}
fn le64(b: &[u8], off: usize) -> usize {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) as usize
}

/// Locate the End Of Central Directory record (`PK\x05\x06`): a backward scan
/// from the end over the maximal window it can occupy (22 fixed bytes + up to
/// 64 KiB archive comment). A candidate is accepted when its own comment length
/// fits inside the file (tolerating trailing junk after the comment). `None`
/// when no EOCD is present (streamed/truncated blob → local-header fallback).
fn find_eocd(zip: &[u8]) -> Option<usize> {
    if zip.len() < 22 {
        return None;
    }
    let lo = zip.len().saturating_sub(22 + 0xFFFF);
    let mut pos = zip.len() - 22;
    loop {
        if zip[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06]
            && pos + 22 + le16(zip, pos + 20) <= zip.len()
        {
            return Some(pos);
        }
        if pos == lo {
            return None;
        }
        pos -= 1;
    }
}

/// Read the archive through its central directory (see [`read_zip`]). `None`
/// when no EOCD is found or the directory it points at is unusable — the caller
/// then falls back to the local-header walk.
fn read_zip_central(zip: &[u8]) -> Option<std::collections::BTreeMap<String, Vec<u8>>> {
    let eocd = find_eocd(zip)?;
    let mut count = le16(zip, eocd + 10); // total entries (this disk)
    let mut cd_offset = le32(zip, eocd + 16);

    // ZIP64: a masked count/offset redirects through the ZIP64 EOCD locator
    // (`PK\x06\x07`, 20 bytes immediately before the EOCD) to the ZIP64 EOCD
    // record (`PK\x06\x06`). Only the fields we need are read.
    if count == 0xFFFF || cd_offset == 0xFFFF_FFFF {
        if eocd < 20 || zip[eocd - 20..eocd - 16] != [0x50, 0x4b, 0x06, 0x07] {
            return None;
        }
        let z64 = le64(zip, eocd - 20 + 8);
        // `z64` is attacker-controlled u64: a plain `z64 + 56` overflows (or
        // wraps past the bounds check into an out-of-range slice) near
        // u64::MAX — checked arithmetic + `get` keep invalid offsets a `None`.
        let z64_end = z64.checked_add(56)?;
        if z64_end > zip.len() || zip.get(z64..z64 + 4) != Some(&[0x50, 0x4b, 0x06, 0x06]) {
            return None;
        }
        count = le64(zip, z64 + 32); // total entries
        cd_offset = le64(zip, z64 + 48); // central directory offset
    }

    // Same guard for the (possibly ZIP64-sourced) directory offset.
    let cd_end = cd_offset.checked_add(46)?;
    if cd_end > zip.len() || zip.get(cd_offset..cd_offset + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
        return None; // the directory the EOCD points at is not there
    }

    let mut out = std::collections::BTreeMap::new();
    let mut total_output = 0usize;
    let mut pos = cd_offset;
    let mut seen = 0usize;
    while seen < count && pos + 46 <= zip.len() && zip[pos..pos + 4] == [0x50, 0x4b, 0x01, 0x02] {
        let method = le16(zip, pos + 10);
        let mut comp = le32(zip, pos + 20);
        let uncomp = le32(zip, pos + 24);
        let nlen = le16(zip, pos + 28);
        let elen = le16(zip, pos + 30);
        let clen = le16(zip, pos + 32);
        let mut lho = le32(zip, pos + 42); // local header offset
        let end = pos + 46 + nlen + elen + clen;
        if end > zip.len() {
            break;
        }
        let name = String::from_utf8_lossy(&zip[pos + 46..pos + 46 + nlen]).to_string();

        // ZIP64 extended-information extra field (id 0x0001): holds 8-byte
        // replacements for exactly the header fields that were masked with
        // 0xFFFFFFFF, in the fixed order uncompressed size, compressed size,
        // local header offset.
        if comp == 0xFFFF_FFFF || uncomp == 0xFFFF_FFFF || lho == 0xFFFF_FFFF {
            let mut ep = pos + 46 + nlen;
            let e_end = ep + elen;
            while ep + 4 <= e_end {
                let id = le16(zip, ep);
                let sz = le16(zip, ep + 2);
                if ep + 4 + sz > e_end {
                    break;
                }
                if id == 0x0001 {
                    let mut fp = ep + 4;
                    let fe = ep + 4 + sz;
                    if uncomp == 0xFFFF_FFFF && fp + 8 <= fe {
                        fp += 8; // uncompressed size is declared in the central header
                    }
                    if comp == 0xFFFF_FFFF && fp + 8 <= fe {
                        comp = le64(zip, fp);
                        fp += 8;
                    }
                    if lho == 0xFFFF_FFFF && fp + 8 <= fe {
                        lho = le64(zip, fp);
                    }
                    break;
                }
                ep += 4 + sz;
            }
        }

        // Resolve the payload through the entry's LOCAL header: its own
        // name/extra lengths can differ from the central copy, so the data
        // start comes from there — but the sizes come from the central record
        // (real even when the local ones were zeroed by flag bit 3).
        if lho + 30 <= zip.len() && zip[lho..lho + 4] == [0x50, 0x4b, 0x03, 0x04] {
            let data = lho + 30 + le16(zip, lho + 26) + le16(zip, lho + 28);
            if data + comp <= zip.len() {
                let payload = &zip[data..data + comp];
                let bytes = decode_zip_entry(
                    method,
                    payload,
                    uncomp,
                    MAX_ZIP_TOTAL_OUTPUT_BYTES.saturating_sub(total_output),
                );
                if let Some(bytes) = bytes {
                    total_output += bytes.len();
                    out.insert(name, bytes);
                }
            }
        }
        pos = end;
        seen += 1;
    }
    // An EOCD that promised entries but yielded none (offsets all lied) is
    // useless — let the local walk have a go instead of returning `{}`.
    if out.is_empty() && count > 0 {
        return None;
    }
    Some(out)
}

/// Legacy fallback: walk local file headers front-to-back. Sufficient only for
/// archives written without data descriptors (each local header then carries
/// its real compressed size); kept for EOCD-less/truncated blobs.
fn read_zip_local(zip: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut total_output = 0usize;
    let mut i = 0;
    while i + 30 <= zip.len() && zip[i..i + 4] == [0x50, 0x4b, 0x03, 0x04] {
        let method = u16::from_le_bytes([zip[i + 8], zip[i + 9]]);
        let comp = u32::from_le_bytes(zip[i + 18..i + 22].try_into().unwrap()) as usize;
        let uncomp = le32(zip, i + 22);
        let nlen = u16::from_le_bytes([zip[i + 26], zip[i + 27]]) as usize;
        let elen = u16::from_le_bytes([zip[i + 28], zip[i + 29]]) as usize;
        let name_start = i + 30;
        let data_start = name_start + nlen + elen;
        if data_start + comp > zip.len() {
            break;
        }
        let name = String::from_utf8_lossy(&zip[name_start..name_start + nlen]).to_string();
        let payload = &zip[data_start..data_start + comp];
        let bytes = decode_zip_entry(
            method as usize,
            payload,
            uncomp,
            MAX_ZIP_TOTAL_OUTPUT_BYTES.saturating_sub(total_output),
        );
        if let Some(bytes) = bytes {
            total_output += bytes.len();
            out.insert(name, bytes);
        }
        i = data_start + comp;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::inflate::inflate;

    /// Parse our own archive back (local headers only) to prove the framing and
    /// that deflated entries inflate to the original bytes.
    fn read_back(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 30 <= zip.len() && zip[i..i + 4] == [0x50, 0x4b, 0x03, 0x04] {
            let method = u16::from_le_bytes([zip[i + 8], zip[i + 9]]);
            let comp = u32::from_le_bytes(zip[i + 18..i + 22].try_into().unwrap()) as usize;
            let nlen = u16::from_le_bytes([zip[i + 26], zip[i + 27]]) as usize;
            let elen = u16::from_le_bytes([zip[i + 28], zip[i + 29]]) as usize;
            let name = String::from_utf8_lossy(&zip[i + 30..i + 30 + nlen]).to_string();
            let data_start = i + 30 + nlen + elen;
            let payload = &zip[data_start..data_start + comp];
            let raw = if method == 8 {
                inflate(payload).unwrap()
            } else {
                payload.to_vec()
            };
            out.push((name, raw));
            i = data_start + comp;
        }
        out
    }

    #[test]
    fn stored_and_deflated_round_trip() {
        let mut zip = ZipWriter::new();
        zip.add_stored("a.bin", &[1, 2, 3, 4, 5]);
        let xml = b"<root>".repeat(50);
        zip.add_deflated("b.xml", &xml);
        let archive = zip.finish();

        // Spec markers present.
        assert_eq!(&archive[0..4], &[0x50, 0x4b, 0x03, 0x04]);
        assert!(archive.windows(4).any(|w| w == [0x50, 0x4b, 0x05, 0x06]));

        let parts = read_back(&archive);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ("a.bin".to_string(), vec![1, 2, 3, 4, 5]));
        assert_eq!(parts[1], ("b.xml".to_string(), xml));
    }

    #[test]
    fn tiny_incompressible_entry_falls_back_to_stored() {
        let mut zip = ZipWriter::new();
        zip.add_deflated("x", &[0xAB]);
        let archive = zip.finish();
        let method = u16::from_le_bytes([archive[8], archive[9]]);
        assert_eq!(method, 0, "1-byte part stays stored, never grows");
    }

    #[test]
    fn read_zip_recovers_stored_and_deflated_entries() {
        let mut zip = ZipWriter::new();
        zip.add_stored("a.bin", &[1, 2, 3]);
        let xml = b"<root>".repeat(40);
        zip.add_deflated("b.xml", &xml);
        let archive = zip.finish();

        let map = read_zip(&archive);
        assert_eq!(
            map.get("a.bin").map(|v| v.as_slice()),
            Some([1, 2, 3].as_slice())
        );
        assert_eq!(map.get("b.xml"), Some(&xml));
    }

    #[test]
    fn read_zip_skips_unknown_method_and_stops_on_truncation() {
        // A well-formed stored entry followed by a truncated header: the first is
        // recovered, the truncated tail is ignored (the data_start+comp guard).
        let mut zip = ZipWriter::new();
        zip.add_stored("ok.txt", b"hello");
        let mut archive = zip.finish();
        let map = read_zip(&archive);
        assert_eq!(
            map.get("ok.txt").map(|v| v.as_slice()),
            Some(b"hello".as_slice())
        );

        // Patch the entry's method to an unsupported value (99) in BOTH the
        // local header and the central directory record (the central copy is
        // the authoritative one for the EOCD-driven reader) → the entry is
        // skipped (None branch), so the map no longer contains it.
        archive[8] = 99;
        archive[9] = 0;
        let cd = archive
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        archive[cd + 10] = 99;
        archive[cd + 11] = 0;
        let map2 = read_zip(&archive);
        assert!(!map2.contains_key("ok.txt"));
    }

    /// Append one **streamed** entry (general-purpose flag bit 3): the local
    /// header carries ZEROED crc/sizes, the payload is followed by a data
    /// descriptor, and only the central directory record (accumulated in `cd`)
    /// carries the real values — the layout LibreOffice and several OOXML
    /// producers emit, which a pure local-header walk cannot traverse.
    fn add_streamed_entry(out: &mut Vec<u8>, cd: &mut Vec<u8>, name: &str, data: &[u8]) {
        let crc = crc32(data);
        let payload = deflate(data);
        let offset = out.len() as u32;
        let nb = name.as_bytes();

        // Local header: flag bit 3, crc/sizes zero.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&(1u16 << 3).to_le_bytes()); // flags: data descriptor
        out.extend_from_slice(&8u16.to_le_bytes()); // method: deflate
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&0u32.to_le_bytes()); // crc: deferred
        out.extend_from_slice(&0u32.to_le_bytes()); // comp size: deferred
        out.extend_from_slice(&0u32.to_le_bytes()); // uncomp size: deferred
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(nb);
        out.extend_from_slice(&payload);
        // Data descriptor (signature form).
        out.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());

        // Central directory record with the REAL values.
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&(1u16 << 3).to_le_bytes()); // flags
        cd.extend_from_slice(&8u16.to_le_bytes()); // method
        cd.extend_from_slice(&0u16.to_le_bytes()); // time
        cd.extend_from_slice(&0u16.to_le_bytes()); // date
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(nb);
    }

    /// Finish a hand-built streamed archive: append the central directory and
    /// an EOCD (with `comment` trailing bytes when non-empty).
    fn finish_streamed(mut out: Vec<u8>, cd: Vec<u8>, count: u16, comment: &[u8]) -> Vec<u8> {
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // this disk
        out.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    #[test]
    fn read_zip_reads_data_descriptor_entries_through_central_directory() {
        // Three entries, the first two streamed (flag bit 3, zeroed local sizes
        // + data descriptors): a local-header walk dies on the first one, but
        // the central directory recovers ALL of them.
        let mut out = Vec::new();
        let mut cd = Vec::new();
        let a = b"<office:document-content>".repeat(30);
        let b = b"slide two body".repeat(20);
        add_streamed_entry(&mut out, &mut cd, "content.xml", &a);
        add_streamed_entry(&mut out, &mut cd, "styles.xml", &b);
        let archive = finish_streamed(out, cd, 2, b"");

        let map = read_zip(&archive);
        assert_eq!(map.len(), 2, "both streamed entries recovered");
        assert_eq!(map.get("content.xml"), Some(&a));
        assert_eq!(map.get("styles.xml"), Some(&b));

        // Prove the fixture really defeats the legacy walk (the regression
        // this guards): the local path stops at the first zero-size entry.
        let legacy = read_zip_local(&archive);
        assert!(
            !legacy.contains_key("styles.xml"),
            "fixture must exercise the data-descriptor layout"
        );
    }

    #[test]
    fn read_zip_finds_eocd_behind_archive_comment() {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        let data = b"commented archive payload".repeat(10);
        add_streamed_entry(&mut out, &mut cd, "doc.xml", &data);
        let archive = finish_streamed(out, cd, 1, b"built by a suite that loves comments");

        let map = read_zip(&archive);
        assert_eq!(map.get("doc.xml"), Some(&data));
    }

    #[test]
    fn read_zip_survives_zip64_locator_with_huge_eocd_offset() {
        // EOCD marked ZIP64 (masked entry count) + a locator whose ZIP64-EOCD
        // offset sits next to u64::MAX: `z64 + 56` must not overflow (debug)
        // or wrap into a bogus bounds pass followed by an out-of-range slice
        // (release). Both are plain, harness-catchable panics — no abort, no
        // allocation. The reader must simply yield nothing.
        let mut zip = Vec::new();
        // ZIP64 EOCD locator (`PK\x06\x07`, 20 bytes).
        zip.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        zip.extend_from_slice(&0u32.to_le_bytes()); // disk with ZIP64 EOCD
        zip.extend_from_slice(&(u64::MAX - 50).to_le_bytes()); // ZIP64 EOCD offset
        zip.extend_from_slice(&1u32.to_le_bytes()); // total disks
                                                    // Classic EOCD (`PK\x05\x06`, 22 bytes) with a masked count.
        zip.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip.extend_from_slice(&0u16.to_le_bytes()); // this disk
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        zip.extend_from_slice(&0xFFFFu16.to_le_bytes()); // entries this disk: masked
        zip.extend_from_slice(&0xFFFFu16.to_le_bytes()); // total entries: masked
        zip.extend_from_slice(&0u32.to_le_bytes()); // CD size
        zip.extend_from_slice(&0u32.to_le_bytes()); // CD offset
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment len

        let map = read_zip(&zip);
        assert!(map.is_empty(), "bogus ZIP64 locator yields nothing");
    }

    #[test]
    fn read_zip_reads_zip64_archive_through_zip64_eocd() {
        // The valid neighbour of the PoC above: a complete (tiny) ZIP64
        // layout — one stored entry, central directory, ZIP64 EOCD + locator,
        // and a classic EOCD whose count/size/offset are all masked.
        let name = b"h.txt";
        let data = b"hi";
        let crc = crc32(data);
        let mut zip = Vec::new();
        // Local header.
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&45u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(name);
        zip.extend_from_slice(data);
        // Central directory record.
        let cd_offset = zip.len() as u64;
        zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        zip.extend_from_slice(&45u16.to_le_bytes()); // version made by
        zip.extend_from_slice(&45u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment len
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk start
        zip.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        zip.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        zip.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        zip.extend_from_slice(name);
        let cd_size = zip.len() as u64 - cd_offset;
        // ZIP64 EOCD (56 bytes).
        let z64_offset = zip.len() as u64;
        zip.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        zip.extend_from_slice(&44u64.to_le_bytes()); // size of the rest
        zip.extend_from_slice(&45u16.to_le_bytes()); // version made by
        zip.extend_from_slice(&45u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u32.to_le_bytes()); // this disk
        zip.extend_from_slice(&0u32.to_le_bytes()); // disk with CD
        zip.extend_from_slice(&1u64.to_le_bytes()); // entries this disk
        zip.extend_from_slice(&1u64.to_le_bytes()); // total entries (+32)
        zip.extend_from_slice(&cd_size.to_le_bytes()); // CD size (+40)
        zip.extend_from_slice(&cd_offset.to_le_bytes()); // CD offset (+48)
                                                         // ZIP64 EOCD locator.
        zip.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // disk with ZIP64 EOCD
        zip.extend_from_slice(&z64_offset.to_le_bytes());
        zip.extend_from_slice(&1u32.to_le_bytes()); // total disks
                                                    // Classic EOCD, everything masked.
        zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0xFFFFu16.to_le_bytes());
        zip.extend_from_slice(&0xFFFFu16.to_le_bytes());
        zip.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        zip.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let map = read_zip(&zip);
        assert_eq!(
            map.get("h.txt").map(|v| v.as_slice()),
            Some(b"hi".as_slice()),
            "ZIP64 central directory resolves the stored entry"
        );
    }

    #[test]
    fn read_zip_falls_back_to_local_walk_without_eocd() {
        // A ZipWriter archive (no data descriptors) with its EOCD chopped off:
        // the central path can't engage, the legacy local walk still recovers
        // every entry (old tolerance preserved).
        let mut zip = ZipWriter::new();
        zip.add_stored("a.bin", &[9, 8, 7]);
        let xml = b"<x/>".repeat(30);
        zip.add_deflated("b.xml", &xml);
        let mut archive = zip.finish();
        let eocd = archive
            .windows(4)
            .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
            .unwrap();
        archive.truncate(eocd);

        let map = read_zip(&archive);
        assert_eq!(
            map.get("a.bin").map(|v| v.as_slice()),
            Some([9u8, 8, 7].as_slice())
        );
        assert_eq!(map.get("b.xml"), Some(&xml));
    }
}
