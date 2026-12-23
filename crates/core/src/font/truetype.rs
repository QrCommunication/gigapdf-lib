//! TrueType / OpenType (SFNT) outline extraction — zero dependencies.
//!
//! Parses just enough of an embedded font program (`/FontFile2`) to turn a
//! glyph id into filled contours for the rasterizer: the `head`, `maxp`, `loca`,
//! `glyf`, `hmtx` and `cmap` tables. Glyph outlines are quadratic-Bézier
//! contours in font units; the renderer scales them by `1/units_per_em · size`.

fn be16(d: &[u8], o: usize) -> u16 {
    if o + 2 <= d.len() {
        ((d[o] as u16) << 8) | d[o + 1] as u16
    } else {
        0
    }
}

fn bei16(d: &[u8], o: usize) -> i16 {
    be16(d, o) as i16
}

fn be32(d: &[u8], o: usize) -> u32 {
    if o + 4 <= d.len() {
        ((d[o] as u32) << 24)
            | ((d[o + 1] as u32) << 16)
            | ((d[o + 2] as u32) << 8)
            | d[o + 3] as u32
    } else {
        0
    }
}

/// A parsed TrueType font program.
#[derive(Debug, Clone)]
pub struct TrueTypeFont {
    data: Vec<u8>,
    units_per_em: u16,
    num_glyphs: u16,
    loca: Vec<u32>,
    glyf: usize,
    hmtx: usize,
    num_h_metrics: u16,
    cmap: Vec<CmapSub>,
    /// `(offset, len)` of the `COLR` / `CPAL` colour-font tables, if present.
    colr: Option<(usize, usize)>,
    cpal: Option<(usize, usize)>,
    /// `(offset, len)` of the `sbix` bitmap-emoji table, if present.
    sbix: Option<(usize, usize)>,
    /// `(offset, len)` of the `CBLC` / `CBDT` colour-bitmap tables (Google
    /// colour emoji), if present.
    cblc: Option<(usize, usize)>,
    cbdt: Option<(usize, usize)>,
    /// `(offset, len)` of the `GPOS` / `GSUB` OpenType-Layout tables, if present
    /// (drive pair kerning and ligature/standard substitutions when shaping).
    gpos: Option<(usize, usize)>,
    gsub: Option<(usize, usize)>,
    /// `(offset, len)` of the `GDEF` table, if present (glyph classes + mark
    /// attachment classes used by the shaper for mark positioning).
    gdef: Option<(usize, usize)>,
    /// `(offset, len)` of the `post` table, if present (glyph names — the
    /// authoritative `glyph name → gid` map for a simple TrueType font whose PDF
    /// `/Encoding` `/Differences` names its glyphs, e.g. a repacked subset).
    post: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
struct CmapSub {
    offset: usize,
    /// Higher score = preferred (Unicode tables first).
    score: u8,
    /// Subtable platform id (0 = Unicode, 1 = Macintosh, 3 = Windows). A
    /// Macintosh subtable's codes are **Mac OS Roman bytes**, not Unicode
    /// scalars — they must be translated before being treated as characters.
    platform: u16,
}

impl TrueTypeFont {
    /// Parse a font program. Returns `None` if the essential tables are absent.
    pub fn parse(bytes: &[u8]) -> Option<TrueTypeFont> {
        Self::parse_internal(bytes, true)
    }

    /// Like [`parse`](Self::parse) but tolerates a missing `glyf`/`loca` — for
    /// OpenType-CFF (`OTTO`) fonts whose outlines live in the `CFF ` table. The
    /// result is usable for `units_per_em`, `num_glyphs`, `advance_width` and
    /// cmap lookups; glyph-outline methods return empty. Used to read widths and
    /// the char→GID map when embedding/encoding a CFF OpenType font.
    pub fn parse_metrics(bytes: &[u8]) -> Option<TrueTypeFont> {
        Self::parse_internal(bytes, false)
    }

    fn parse_internal(bytes: &[u8], require_glyf: bool) -> Option<TrueTypeFont> {
        let data = bytes.to_vec();
        // `ttcf` collections: use the first font.
        let base = if &data.get(0..4)? == b"ttcf" {
            be32(&data, 12) as usize
        } else {
            0
        };
        let num_tables = be16(&data, base + 4) as usize;
        let mut tables: std::collections::BTreeMap<[u8; 4], (usize, usize)> =
            std::collections::BTreeMap::new();
        for i in 0..num_tables {
            let rec = base + 12 + i * 16;
            if rec + 16 > data.len() {
                break;
            }
            let mut tag = [0u8; 4];
            tag.copy_from_slice(&data[rec..rec + 4]);
            let off = be32(&data, rec + 8) as usize;
            let len = be32(&data, rec + 12) as usize;
            tables.insert(tag, (off, len));
        }

        let head = tables.get(b"head")?.0;
        let maxp = tables.get(b"maxp")?.0;
        let units_per_em = be16(&data, head + 18).max(1);
        let index_to_loc = bei16(&data, head + 50);
        let num_glyphs = be16(&data, maxp + 4);

        // `glyf`/`loca` are absent in CFF OpenType — optional unless required.
        let (glyf, loca) = match (tables.get(b"glyf").copied(), tables.get(b"loca").copied()) {
            (Some((glyf, _)), Some((loca_off, _))) => {
                let mut loca = Vec::with_capacity(num_glyphs as usize + 1);
                for i in 0..=num_glyphs as usize {
                    let v = if index_to_loc == 0 {
                        be16(&data, loca_off + i * 2) as u32 * 2
                    } else {
                        be32(&data, loca_off + i * 4)
                    };
                    loca.push(v);
                }
                (glyf, loca)
            }
            _ => {
                if require_glyf {
                    return None;
                }
                (0usize, Vec::new())
            }
        };

        let (hmtx, num_h_metrics) = match (tables.get(b"hmtx"), tables.get(b"hhea")) {
            (Some(&(h, _)), Some(&(hhea, _))) => (h, be16(&data, hhea + 34)),
            _ => (0, 0),
        };

        let mut cmap = Vec::new();
        if let Some(&(cmap_off, _)) = tables.get(b"cmap") {
            let n = be16(&data, cmap_off + 2) as usize;
            for i in 0..n {
                let rec = cmap_off + 4 + i * 8;
                let platform = be16(&data, rec);
                let encoding = be16(&data, rec + 2);
                let sub = cmap_off + be32(&data, rec + 4) as usize;
                let score = match (platform, encoding) {
                    (3, 10) | (0, 4) | (0, 6) => 4, // full Unicode
                    (3, 1) | (0, 3) => 3,           // BMP Unicode
                    (0, _) => 2,
                    (3, 0) => 1, // symbol
                    _ => 0,
                };
                cmap.push(CmapSub {
                    offset: sub,
                    score,
                    platform,
                });
            }
            cmap.sort_by(|a, b| b.score.cmp(&a.score));
        }

        let colr = tables.get(b"COLR").copied();
        let cpal = tables.get(b"CPAL").copied();
        let sbix = tables.get(b"sbix").copied();
        let cblc = tables.get(b"CBLC").copied();
        let cbdt = tables.get(b"CBDT").copied();
        let gpos = tables.get(b"GPOS").copied();
        let gsub = tables.get(b"GSUB").copied();
        let gdef = tables.get(b"GDEF").copied();
        let post = tables.get(b"post").copied();

        Some(TrueTypeFont {
            data,
            units_per_em,
            num_glyphs,
            loca,
            glyf,
            hmtx,
            num_h_metrics,
            cmap,
            colr,
            cpal,
            sbix,
            cblc,
            cbdt,
            gpos,
            gsub,
            gdef,
            post,
        })
    }

    /// Read-only access to the parsed font bytes (for table-level parsing such as
    /// the OpenType-Layout shaper, which works directly on `GPOS`/`GSUB`).
    pub(crate) fn data(&self) -> &[u8] {
        &self.data
    }

    /// `(offset, len)` of the `GPOS` table (pair-kerning source), if present.
    pub(crate) fn gpos_range(&self) -> Option<(usize, usize)> {
        self.gpos
    }

    /// `(offset, len)` of the `GSUB` table (ligature/substitution source), if
    /// present.
    pub(crate) fn gsub_range(&self) -> Option<(usize, usize)> {
        self.gsub
    }

    /// `(offset, len)` of the `GDEF` table (glyph & mark-attachment classes used
    /// by the shaper for mark positioning), if present.
    pub(crate) fn gdef_range(&self) -> Option<(usize, usize)> {
        self.gdef
    }

    /// Parse the font's `sbix` bitmap-emoji table, if present (Apple colour
    /// emoji). `None` for ordinary fonts.
    pub fn sbix_glyphs(&self) -> Option<super::color::Sbix> {
        let (o, l) = self.sbix?;
        super::color::Sbix::parse(self.data.get(o..o + l)?, self.num_glyphs)
    }

    /// Parse the font's COLR/CPAL colour-glyph tables, if it has them (colour
    /// emoji). `None` for ordinary monochrome fonts.
    pub fn color_glyphs(&self) -> Option<super::color::ColorGlyphs> {
        let (co, cl) = self.colr?;
        let (po, pl) = self.cpal?;
        let colr = self.data.get(co..co + cl)?;
        let cpal = self.data.get(po..po + pl)?;
        super::color::ColorGlyphs::parse(colr, cpal)
    }

    /// Parse the font's COLR **v1** paint graph (gradient colour glyphs), if the
    /// `COLR` table is version 1. `None` for v0-only or non-colour fonts.
    pub fn colrv1_glyphs(&self) -> Option<super::color::Colrv1> {
        let (co, cl) = self.colr?;
        let (po, pl) = self.cpal?;
        let colr = self.data.get(co..co + cl)?;
        let cpal = self.data.get(po..po + pl)?;
        super::color::Colrv1::parse(colr, cpal)
    }

    /// Parse the font's `CBLC`/`CBDT` colour-bitmap tables (Google colour
    /// emoji), if present. `None` for ordinary fonts.
    pub fn cbdt_glyphs(&self) -> Option<super::color::Cbdt> {
        let (lo, ll) = self.cblc?;
        let (do_, dl) = self.cbdt?;
        let cblc = self.data.get(lo..lo + ll)?;
        let cbdt = self.data.get(do_..do_ + dl)?;
        super::color::Cbdt::parse(cblc, cbdt)
    }

    /// The raw `CBLC` table bytes (the index `Cbdt::glyph` reads against), if
    /// present.
    pub fn cblc_bytes(&self) -> Option<&[u8]> {
        let (lo, ll) = self.cblc?;
        self.data.get(lo..lo + ll)
    }

    /// Font design units per em (the outline coordinate scale).
    pub fn units_per_em(&self) -> f64 {
        self.units_per_em as f64
    }

    /// Number of glyphs in the font.
    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }


    /// Whether glyph `gid` has no outline (a zero-length `glyf` entry — `space`,
    /// or a *blanked* glyph in a repacked subset whose real outline moved to
    /// another gid). Used to reject a stale `cmap`/`post` mapping that lands on a
    /// hollow slot. `true` when out of range or `glyf`/`loca` is absent.
    pub fn glyph_is_empty(&self, gid: u16) -> bool {
        let i = gid as usize;
        if i + 1 >= self.loca.len() {
            return true;
        }
        self.loca[i + 1] <= self.loca[i]
    }

    /// The `post` table's `glyph name → gid` map (format 2.0; the 258 standard
    /// Macintosh names plus the font's own custom Pascal-string names). This is
    /// the authoritative resolver for a simple TrueType font whose PDF
    /// `/Encoding` `/Differences` names its glyphs — notably a *repacked* subset
    /// whose embedded `cmap` still points Unicode at the original (now blanked)
    /// glyph ids while the real outlines sit at `glyphNNN`-named gids. Empty for a
    /// format-1/3 `post` (no per-glyph names) or when the table is absent.
    pub fn post_name_to_gid(&self) -> std::collections::BTreeMap<String, u16> {
        let mut map = std::collections::BTreeMap::new();
        let Some((off, len)) = self.post else {
            return map;
        };
        let end = off + len;
        if end > self.data.len() || len < 34 {
            return map;
        }
        // Only format 2.0 carries a per-glyph name index; 1.0/3.0/4.0 do not.
        if be32(&self.data, off) != 0x0002_0000 {
            return map;
        }
        let num = be16(&self.data, off + 32) as usize;
        let idx_start = off + 34;
        if idx_start + num * 2 > end {
            return map;
        }
        // Collect the custom Pascal-string names that follow the index array.
        let mut custom: Vec<String> = Vec::new();
        let mut p = idx_start + num * 2;
        while p < end {
            let n = self.data[p] as usize;
            p += 1;
            if p + n > end {
                break;
            }
            custom.push(String::from_utf8_lossy(&self.data[p..p + n]).into_owned());
            p += n;
        }
        for gid in 0..num {
            let index = be16(&self.data, idx_start + gid * 2) as usize;
            let name = if index < 258 {
                super::encoding::standard_mac_glyph_name(index).map(str::to_owned)
            } else {
                custom.get(index - 258).cloned()
            };
            if let Some(name) = name {
                // First gid wins: a duplicate name keeps the lowest id.
                map.entry(name).or_insert(gid as u16);
            }
        }
        map
    }

    /// Glyph advance width in font units.
    pub fn advance_width(&self, gid: u16) -> f64 {
        if self.hmtx == 0 || self.num_h_metrics == 0 {
            return self.units_per_em as f64 * 0.5;
        }
        let i = (gid as usize).min(self.num_h_metrics as usize - 1);
        be16(&self.data, self.hmtx + i * 4) as f64
    }

    /// Whether the program carries a **Unicode** `cmap` subtable (BMP or full).
    /// A font with none can only be addressed through its built-in (Macintosh /
    /// symbol) encoding, so a `code → Unicode → gid` detour has nothing
    /// authoritative to land on.
    pub fn has_unicode_cmap(&self) -> bool {
        self.cmap.iter().any(|sub| sub.score >= 2)
    }

    /// Glyph id for a raw character **code** in the font's **built-in
    /// encoding** subtables — Macintosh (1,x) and symbol (3,0). A simple PDF
    /// font with no `/Encoding` entry is drawn through exactly these
    /// (ISO 32000-1 §9.6.6.4), and a producer subset keys them by its own
    /// character codes, so the code must be looked up **as is** rather than
    /// translated to a Unicode scalar first. Unicode subtables are skipped:
    /// they are not a built-in encoding. `None` when no built-in subtable maps
    /// the code.
    pub fn gid_for_code(&self, code: u32) -> Option<u16> {
        for sub in &self.cmap {
            if sub.score > 1 {
                continue;
            }
            if let Some(gid) = self.cmap_lookup(sub.offset, code) {
                if gid != 0 {
                    return Some(gid);
                }
            }
            // Symbol fonts map into the 0xF000 private-use block.
            if sub.score == 1 && sub.platform != 1 {
                if let Some(gid) = self.cmap_lookup(sub.offset, 0xF000 + (code & 0xFF)) {
                    if gid != 0 {
                        return Some(gid);
                    }
                }
            }
        }
        None
    }

    /// Map a Unicode scalar to a glyph id using the best available cmap.
    pub fn gid_for_unicode(&self, cp: u32) -> Option<u16> {
        for sub in &self.cmap {
            // A Macintosh subtable's codes are **Mac OS Roman bytes**, not
            // Unicode scalars (the mirror of what `gid_to_unicode_map` does on
            // the way out). Looking a scalar up raw returns the glyph of
            // whatever character shares that byte — `é` (U+00E9) would paint
            // Mac byte 0xE9's `È`. A scalar with no Mac byte simply has no
            // glyph in that subtable.
            let code = if sub.platform == 1 {
                match char::from_u32(cp).and_then(crate::font::encoding::char_to_mac_roman) {
                    Some(byte) => byte as u32,
                    None => continue,
                }
            } else {
                cp
            };
            if let Some(gid) = self.cmap_lookup(sub.offset, code) {
                if gid != 0 {
                    return Some(gid);
                }
            }
            // Symbol fonts map into the 0xF000 private-use block.
            if sub.score == 1 && sub.platform != 1 {
                if let Some(gid) = self.cmap_lookup(sub.offset, 0xF000 + (cp & 0xFF)) {
                    if gid != 0 {
                        return Some(gid);
                    }
                }
            }
        }
        None
    }

    /// Build a glyph-id → Unicode-scalar map across the **whole** cmap (all
    /// planes, including supplementary code points via format-12 subtables).
    /// Drives full-coverage `/ToUnicode` generation and
    /// Type0-without-ToUnicode extraction (so a glyph id can be turned back
    /// into real text instead of `U+FFFD`).
    ///
    /// Subtables are consulted **by priority** (Unicode tables first, matching
    /// [`CmapSub::score`]): a lower-priority subtable only *fills gaps* — it
    /// never overrides a glyph the Unicode tables already resolved. Within one
    /// subtable the lowest code point wins (the canonical scalar when several
    /// map to one glyph). Macintosh (platform 1) subtables carry **Mac OS
    /// Roman bytes**, not Unicode: their codes are translated through
    /// [`mac_roman_to_char`](crate::font::encoding::mac_roman_to_char) first.
    /// Without both rules, the Mac subtable of an ordinary font (Liberation,
    /// Arial, …) poisons the map — its raw byte `0xA5` (Mac Roman `•`) is
    /// numerically lower than `U+2022`, so every extracted bullet became `¥`
    /// and every accented letter a C1 control (`é` → `U+008E`).
    pub fn gid_to_unicode_map(&self) -> std::collections::BTreeMap<u16, u32> {
        let mut map: std::collections::BTreeMap<u16, u32> = std::collections::BTreeMap::new();
        // `self.cmap` is sorted by descending score. Collect each subtable in
        // isolation, then merge: earlier (higher-priority) entries win.
        for sub in &self.cmap {
            let mut local: std::collections::BTreeMap<u16, u32> =
                std::collections::BTreeMap::new();
            self.collect_cmap_entries(sub.offset, sub.platform == 1, &mut local);
            for (gid, cp) in local {
                map.entry(gid).or_insert(cp);
            }
        }
        map
    }

    /// Walk one cmap subtable, inserting `gid → codepoint` pairs (keeping the
    /// lowest codepoint already recorded for a glyph). `mac` marks a Macintosh
    /// (platform 1) subtable whose single-byte codes are Mac OS Roman and must
    /// be mapped to Unicode before being recorded.
    fn collect_cmap_entries(
        &self,
        sub: usize,
        mac: bool,
        map: &mut std::collections::BTreeMap<u16, u32>,
    ) {
        let mut record = |gid: u16, cp: u32| {
            let cp = if mac {
                match u8::try_from(cp) {
                    Ok(byte) => crate::font::encoding::mac_roman_to_char(byte) as u32,
                    Err(_) => return, // a Mac subtable never maps codes > 0xFF
                }
            } else {
                cp
            };
            if gid != 0 {
                map.entry(gid)
                    .and_modify(|e| {
                        if cp < *e {
                            *e = cp;
                        }
                    })
                    .or_insert(cp);
            }
        };
        match be16(&self.data, sub) {
            0 => {
                for cp in 0u32..256 {
                    let gid = self.data.get(sub + 6 + cp as usize).copied().unwrap_or(0) as u16;
                    record(gid, cp);
                }
            }
            6 => {
                let first = be16(&self.data, sub + 6) as u32;
                let count = be16(&self.data, sub + 8) as u32;
                for i in 0..count {
                    let gid = be16(&self.data, sub + 10 + i as usize * 2);
                    record(gid, first + i);
                }
            }
            4 => {
                let seg_x2 = be16(&self.data, sub + 6) as usize;
                let segs = seg_x2 / 2;
                let end_codes = sub + 14;
                let start_codes = end_codes + seg_x2 + 2;
                for i in 0..segs {
                    let start = be16(&self.data, start_codes + i * 2);
                    let end = be16(&self.data, end_codes + i * 2);
                    if start == 0xFFFF {
                        continue;
                    }
                    for cp in start..=end {
                        if let Some(gid) = self.cmap_format4(sub, cp as u32) {
                            record(gid, cp as u32);
                        }
                    }
                }
            }
            12 => {
                let n = be32(&self.data, sub + 12) as usize;
                for i in 0..n {
                    let g = sub + 16 + i * 12;
                    let start = be32(&self.data, g);
                    let end = be32(&self.data, g + 4);
                    let start_gid = be32(&self.data, g + 8);
                    // Guard pathological group counts (corrupt fonts) by capping
                    // the span we expand per group.
                    let span = end.saturating_sub(start).min(0x10_FFFF);
                    for off in 0..=span {
                        record((start_gid + off) as u16, start + off);
                    }
                }
            }
            _ => {}
        }
    }

    fn cmap_lookup(&self, sub: usize, cp: u32) -> Option<u16> {
        let format = be16(&self.data, sub);
        match format {
            0 => {
                if cp < 256 {
                    Some(self.data.get(sub + 6 + cp as usize).copied().unwrap_or(0) as u16)
                } else {
                    None
                }
            }
            6 => {
                let first = be16(&self.data, sub + 6) as u32;
                let count = be16(&self.data, sub + 8) as u32;
                if cp >= first && cp < first + count {
                    Some(be16(&self.data, sub + 10 + (cp - first) as usize * 2))
                } else {
                    None
                }
            }
            4 => self.cmap_format4(sub, cp),
            12 => {
                let n = be32(&self.data, sub + 12) as usize;
                for i in 0..n {
                    let g = sub + 16 + i * 12;
                    let start = be32(&self.data, g);
                    let end = be32(&self.data, g + 4);
                    let start_gid = be32(&self.data, g + 8);
                    if cp >= start && cp <= end {
                        return Some((start_gid + (cp - start)) as u16);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn cmap_format4(&self, sub: usize, cp: u32) -> Option<u16> {
        if cp > 0xFFFF {
            return None;
        }
        let cp = cp as u16;
        let seg_x2 = be16(&self.data, sub + 6) as usize;
        let segs = seg_x2 / 2;
        let end_codes = sub + 14;
        let start_codes = end_codes + seg_x2 + 2;
        let id_deltas = start_codes + seg_x2;
        let id_ranges = id_deltas + seg_x2;
        for i in 0..segs {
            let end = be16(&self.data, end_codes + i * 2);
            if cp <= end {
                let start = be16(&self.data, start_codes + i * 2);
                if cp < start {
                    return Some(0);
                }
                let delta = be16(&self.data, id_deltas + i * 2);
                let range_off = be16(&self.data, id_ranges + i * 2);
                if range_off == 0 {
                    return Some(cp.wrapping_add(delta));
                }
                let gi = id_ranges + i * 2 + range_off as usize + (cp - start) as usize * 2;
                let g = be16(&self.data, gi);
                if g == 0 {
                    return Some(0);
                }
                return Some(g.wrapping_add(delta));
            }
        }
        None
    }

    /// Flattened glyph contours in font units, ready to fill (each a closed
    /// polygon). Resolves composite glyphs recursively.
    pub fn glyph_polygons(&self, gid: u16) -> Vec<Vec<(f64, f64)>> {
        let mut contours = Vec::new();
        self.collect_glyph(gid, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0, &mut contours);
        contours
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_glyph(
        &self,
        gid: u16,
        dx: f64,
        dy: f64,
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        depth: usize,
        out: &mut Vec<Vec<(f64, f64)>>,
    ) {
        if depth > 6 || gid as usize + 1 >= self.loca.len() {
            return;
        }
        let start = self.glyf + self.loca[gid as usize] as usize;
        let end = self.glyf + self.loca[gid as usize + 1] as usize;
        if end <= start || end > self.data.len() {
            return; // empty glyph (e.g. space)
        }
        let num_contours = bei16(&self.data, start);
        let xf = |x: f64, y: f64| (a * x + c * y + dx, b * x + d * y + dy);

        if num_contours < 0 {
            self.collect_composite(start + 10, dx, dy, a, b, c, d, depth, out);
            return;
        }
        let nc = num_contours as usize;
        let mut p = start + 10;
        let mut end_pts = Vec::with_capacity(nc);
        for _ in 0..nc {
            end_pts.push(be16(&self.data, p));
            p += 2;
        }
        let num_points = end_pts.last().map(|&e| e as usize + 1).unwrap_or(0);
        let instr_len = be16(&self.data, p) as usize;
        p += 2 + instr_len;

        // Flags (with repeat compression).
        let mut flags = Vec::with_capacity(num_points);
        while flags.len() < num_points {
            let f = self.data.get(p).copied().unwrap_or(0);
            p += 1;
            flags.push(f);
            if f & 0x08 != 0 {
                let repeat = self.data.get(p).copied().unwrap_or(0);
                p += 1;
                for _ in 0..repeat {
                    if flags.len() < num_points {
                        flags.push(f);
                    }
                }
            }
        }

        // X then Y coordinates (delta-encoded per the flag bits).
        let mut xs = Vec::with_capacity(num_points);
        let mut x = 0i32;
        for &f in &flags {
            if f & 0x02 != 0 {
                let dxv = self.data.get(p).copied().unwrap_or(0) as i32;
                p += 1;
                x += if f & 0x10 != 0 { dxv } else { -dxv };
            } else if f & 0x10 == 0 {
                x += bei16(&self.data, p) as i32;
                p += 2;
            }
            xs.push(x);
        }
        let mut ys = Vec::with_capacity(num_points);
        let mut y = 0i32;
        for &f in &flags {
            if f & 0x04 != 0 {
                let dyv = self.data.get(p).copied().unwrap_or(0) as i32;
                p += 1;
                y += if f & 0x20 != 0 { dyv } else { -dyv };
            } else if f & 0x20 == 0 {
                y += bei16(&self.data, p) as i32;
                p += 2;
            }
            ys.push(y);
        }

        // Walk each contour, reconstructing implied on-curve midpoints, and
        // flatten the quadratic segments.
        let mut start_idx = 0usize;
        for &endp in &end_pts {
            let endp = endp as usize;
            if endp < start_idx || endp >= num_points {
                break;
            }
            let n = endp - start_idx + 1;
            let pts: Vec<(f64, f64, bool)> = (0..n)
                .map(|i| {
                    let idx = start_idx + i;
                    let (px, py) = xf(xs[idx] as f64, ys[idx] as f64);
                    (px, py, flags[idx] & 0x01 != 0)
                })
                .collect();
            out.push(flatten_quadratic_contour(&pts));
            start_idx = endp + 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_composite(
        &self,
        mut p: usize,
        dx: f64,
        dy: f64,
        pa: f64,
        pb: f64,
        pc: f64,
        pd: f64,
        depth: usize,
        out: &mut Vec<Vec<(f64, f64)>>,
    ) {
        loop {
            let flags = be16(&self.data, p);
            let comp_gid = be16(&self.data, p + 2);
            p += 4;
            let (arg1, arg2);
            if flags & 0x0001 != 0 {
                arg1 = bei16(&self.data, p) as f64;
                arg2 = bei16(&self.data, p + 2) as f64;
                p += 4;
            } else {
                arg1 = (self.data.get(p).copied().unwrap_or(0) as i8) as f64;
                arg2 = (self.data.get(p + 1).copied().unwrap_or(0) as i8) as f64;
                p += 2;
            }
            let (mut a, mut b, mut c, mut d) = (1.0, 0.0, 0.0, 1.0);
            if flags & 0x0008 != 0 {
                a = f2dot14(&self.data, p);
                d = a;
                p += 2;
            } else if flags & 0x0040 != 0 {
                a = f2dot14(&self.data, p);
                d = f2dot14(&self.data, p + 2);
                p += 4;
            } else if flags & 0x0080 != 0 {
                a = f2dot14(&self.data, p);
                b = f2dot14(&self.data, p + 2);
                c = f2dot14(&self.data, p + 4);
                d = f2dot14(&self.data, p + 6);
                p += 8;
            }
            // ARGS_ARE_XY_VALUES (0x0002): arg1/arg2 are an offset.
            let (ox, oy) = if flags & 0x0002 != 0 {
                (arg1, arg2)
            } else {
                (0.0, 0.0)
            };
            // Compose parent transform with this component's.
            let ndx = pa * ox + pc * oy + dx;
            let ndy = pb * ox + pd * oy + dy;
            let na = pa * a + pc * b;
            let nb = pb * a + pd * b;
            let nc = pa * c + pc * d;
            let nd = pb * c + pd * d;
            self.collect_glyph(comp_gid, ndx, ndy, na, nb, nc, nd, depth + 1, out);

            if flags & 0x0020 == 0 {
                break; // no MORE_COMPONENTS
            }
        }
    }

    /// The component glyph IDs referenced by a composite glyph (empty for simple
    /// or empty glyphs). Used to keep a composite's parts when subsetting.
    fn composite_components(&self, gid: u16) -> Vec<u16> {
        let mut out = Vec::new();
        let gi = gid as usize;
        if gi + 1 >= self.loca.len() {
            return out;
        }
        let start = self.glyf + self.loca[gi] as usize;
        let end = self.glyf + self.loca[gi + 1] as usize;
        if end <= start || end > self.data.len() || bei16(&self.data, start) >= 0 {
            return out; // empty or simple glyph
        }
        let mut p = start + 10;
        loop {
            if p + 4 > self.data.len() {
                break;
            }
            let flags = be16(&self.data, p);
            out.push(be16(&self.data, p + 2));
            p += 4;
            p += if flags & 0x0001 != 0 { 4 } else { 2 }; // ARG_1_AND_2_ARE_WORDS
            if flags & 0x0008 != 0 {
                p += 2; // WE_HAVE_A_SCALE
            } else if flags & 0x0040 != 0 {
                p += 4; // WE_HAVE_AN_X_AND_Y_SCALE
            } else if flags & 0x0080 != 0 {
                p += 8; // WE_HAVE_A_TWO_BY_TWO
            }
            if flags & 0x0020 == 0 {
                break; // no MORE_COMPONENTS
            }
        }
        out
    }

    /// Build a subsetted copy keeping only the outlines for `used` glyph IDs
    /// (always including `.notdef` and any composite components). **Glyph IDs are
    /// preserved** — unused `glyf` entries become zero-length — so Identity-H
    /// content streams written against the original GIDs stay valid; only the
    /// outline data shrinks. All other tables are copied verbatim, `loca` is
    /// rewritten in the long (32-bit) format, and the checksums are recomputed.
    /// Returns `None` if the font can't be rebuilt.
    pub fn subset(&self, used: &std::collections::BTreeSet<u16>) -> Option<Vec<u8>> {
        use std::collections::BTreeSet;
        let num = self.num_glyphs as usize;

        // 1. Closure over composite components (+ .notdef).
        let mut keep: BTreeSet<u16> = used
            .iter()
            .copied()
            .filter(|g| (*g as usize) < num)
            .collect();
        keep.insert(0);
        let mut stack: Vec<u16> = keep.iter().copied().collect();
        while let Some(g) = stack.pop() {
            for c in self.composite_components(g) {
                if (c as usize) < num && keep.insert(c) {
                    stack.push(c);
                }
            }
        }

        // 2. Rebuild glyf + loca (long format). GIDs are preserved up to the
        // highest used glyph; the glyph table is *truncated* to `new_num` so the
        // GID-indexed `loca`/`hmtx`/`maxp` shrink too (every used GID is < new_num
        // by construction, so Identity-H content stays valid).
        let new_num = (keep.iter().max().copied().unwrap_or(0) as usize + 1).min(num);
        let orig_nhm = self.num_h_metrics as usize;
        let new_nhm = orig_nhm.min(new_num);
        let mut new_glyf: Vec<u8> = Vec::new();
        let mut new_loca: Vec<u32> = Vec::with_capacity(new_num + 1);
        new_loca.push(0);
        for gid in 0..new_num {
            if keep.contains(&(gid as u16)) && gid + 1 < self.loca.len() {
                let s = self.glyf + self.loca[gid] as usize;
                let e = self.glyf + self.loca[gid + 1] as usize;
                if e > s && e <= self.data.len() {
                    new_glyf.extend_from_slice(&self.data[s..e]);
                    if !new_glyf.len().is_multiple_of(2) {
                        new_glyf.push(0); // keep glyphs word-aligned
                    }
                }
            }
            new_loca.push(new_glyf.len() as u32);
        }
        let mut loca_bytes = Vec::with_capacity(new_loca.len() * 4);
        for &v in &new_loca {
            loca_bytes.extend_from_slice(&v.to_be_bytes());
        }

        // 3. Original table directory.
        let base = if self.data.get(0..4)? == b"ttcf" {
            be32(&self.data, 12) as usize
        } else {
            0
        };
        let num_tables = be16(&self.data, base + 4) as usize;
        let mut out_tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        for i in 0..num_tables {
            let rec = base + 12 + i * 16;
            if rec + 16 > self.data.len() {
                break;
            }
            let mut tag = [0u8; 4];
            tag.copy_from_slice(&self.data[rec..rec + 4]);
            // Keep the tables a PDF Identity-H viewer needs to rasterise glyph
            // outlines, PLUS `cmap` (so extracted/copied text round-trips when no
            // `/ToUnicode` is written) and the OpenType-Layout tables `GPOS` /
            // `GSUB` / `GDEF` (so the embedded subset still kerns and ligates).
            // Glyph IDs are preserved by the subsetter, so these GID-indexed
            // tables stay valid against the truncated glyph range. Drop the rest —
            // OS/2 / name / post / DSIG and the hinting programs (cvt/fpgm/prep/
            // gasp), none of which the embedding consults, and which dominate a
            // full font's size. (Hinting only refines small-size rendering;
            // viewers rasterise unhinted outlines fine.)
            if !matches!(
                &tag,
                b"head"
                    | b"hhea"
                    | b"maxp"
                    | b"hmtx"
                    | b"loca"
                    | b"glyf"
                    | b"cmap"
                    | b"GPOS"
                    | b"GSUB"
                    | b"GDEF"
            ) {
                continue;
            }
            let off = be32(&self.data, rec + 8) as usize;
            let len = be32(&self.data, rec + 12) as usize;
            if off + len > self.data.len() {
                continue;
            }
            let bytes: Vec<u8> = match &tag {
                b"glyf" => new_glyf.clone(),
                b"loca" => loca_bytes.clone(),
                b"head" => {
                    let mut h = self.data[off..off + len].to_vec();
                    if h.len() >= 54 {
                        // Zero checkSumAdjustment (set after assembly); long loca.
                        h[8..12].fill(0);
                        h[50] = 0;
                        h[51] = 1;
                    }
                    h
                }
                b"maxp" => {
                    // Truncate the glyph count to the subset size.
                    let mut m = self.data[off..off + len].to_vec();
                    if m.len() >= 6 {
                        m[4..6].copy_from_slice(&(new_num as u16).to_be_bytes());
                    }
                    m
                }
                b"hhea" => {
                    // Cap numberOfHMetrics to the truncated glyph range.
                    let mut hh = self.data[off..off + len].to_vec();
                    if hh.len() >= 36 {
                        hh[34..36].copy_from_slice(&(new_nhm as u16).to_be_bytes());
                    }
                    hh
                }
                b"hmtx" => {
                    // hmtx = nhm longHorMetrics (4B) then trailing lsb (2B). After
                    // truncation the byte length follows the same layout for the
                    // smaller glyph count, so a prefix slice is exact.
                    let new_len = if new_num <= orig_nhm {
                        new_num * 4
                    } else {
                        orig_nhm * 4 + (new_num - orig_nhm) * 2
                    };
                    self.data[off..off + new_len.min(len)].to_vec()
                }
                _ => self.data[off..off + len].to_vec(),
            };
            out_tables.push((tag, bytes));
        }
        if !out_tables.iter().any(|(t, _)| t == b"glyf")
            || !out_tables.iter().any(|(t, _)| t == b"loca")
        {
            return None;
        }
        out_tables.sort_by(|a, b| a.0.cmp(&b.0));

        // 4. Assemble: 12-byte header + 16*n directory + 4-aligned tables.
        let n = out_tables.len();
        let mut entry_selector = 0u16;
        let mut pow = 1usize;
        while pow * 2 <= n {
            pow *= 2;
            entry_selector += 1;
        }
        let search_range = (pow * 16) as u16;
        let range_shift = (n as u16).wrapping_mul(16).wrapping_sub(search_range);

        let mut offset = 12 + n * 16;
        // (tag, checksum, offset, padded bytes)
        let mut placed: Vec<([u8; 4], u32, u32, Vec<u8>)> = Vec::with_capacity(n);
        for (tag, bytes) in &out_tables {
            let mut padded = bytes.clone();
            while !padded.len().is_multiple_of(4) {
                padded.push(0);
            }
            let checksum = table_checksum(&padded);
            let padded_len = padded.len();
            placed.push((*tag, checksum, offset as u32, padded));
            offset += padded_len;
        }

        let mut out: Vec<u8> = Vec::with_capacity(offset);
        out.extend_from_slice(&self.data[base..base + 4]); // sfnt version
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out.extend_from_slice(&search_range.to_be_bytes());
        out.extend_from_slice(&entry_selector.to_be_bytes());
        out.extend_from_slice(&range_shift.to_be_bytes());
        let mut head_pos = None;
        for ((tag, bytes), (_, checksum, toff, _)) in out_tables.iter().zip(placed.iter()) {
            out.extend_from_slice(tag);
            out.extend_from_slice(&checksum.to_be_bytes());
            out.extend_from_slice(&toff.to_be_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            if tag == b"head" {
                head_pos = Some(*toff as usize);
            }
        }
        for (_, _, _, padded) in &placed {
            out.extend_from_slice(padded);
        }

        // 5. head.checkSumAdjustment = 0xB1B0AFBA - checksum(whole font).
        if let Some(hp) = head_pos {
            if hp + 12 <= out.len() {
                let total = table_checksum(&out);
                let adj = 0xB1B0_AFBA_u32.wrapping_sub(total);
                out[hp + 8..hp + 12].copy_from_slice(&adj.to_be_bytes());
            }
        }

        Some(out)
    }
}

fn table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < data.len() {
        let word = ((*data.get(i).unwrap_or(&0) as u32) << 24)
            | ((*data.get(i + 1).unwrap_or(&0) as u32) << 16)
            | ((*data.get(i + 2).unwrap_or(&0) as u32) << 8)
            | (*data.get(i + 3).unwrap_or(&0) as u32);
        sum = sum.wrapping_add(word);
        i += 4;
    }
    sum
}

fn f2dot14(d: &[u8], o: usize) -> f64 {
    bei16(d, o) as f64 / 16384.0
}

/// Flatten a TrueType quadratic contour (with implied on-curve midpoints) into
/// a closed polygon.
fn flatten_quadratic_contour(pts: &[(f64, f64, bool)]) -> Vec<(f64, f64)> {
    if pts.is_empty() {
        return Vec::new();
    }
    // Build a normalized point list that starts on-curve, inserting implied
    // midpoints between consecutive off-curve control points.
    let n = pts.len();
    let start = pts.iter().position(|p| p.2).unwrap_or(0);
    let mut seq: Vec<(f64, f64, bool)> = Vec::with_capacity(n + 4);
    // If no on-curve point exists, synthesize one at the midpoint of [0,1].
    if !pts[start].2 {
        let a = pts[0];
        let b = pts[1 % n];
        seq.push(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0, true));
    }
    for i in 0..n {
        let cur = pts[(start + i) % n];
        if let Some(&prev) = seq.last() {
            if !prev.2 && !cur.2 {
                // Two consecutive off-curve points → implied on-curve midpoint.
                seq.push(((prev.0 + cur.0) / 2.0, (prev.1 + cur.1) / 2.0, true));
            }
        }
        seq.push(cur);
    }

    let mut poly = Vec::new();
    let first = seq[0];
    poly.push((first.0, first.1));
    let mut i = 0;
    while i < seq.len() {
        let next = seq[(i + 1) % seq.len()];
        if next.2 {
            // on-curve → straight line
            poly.push((next.0, next.1));
            i += 1;
        } else {
            // off-curve control → quadratic to the following on-curve point
            let ctrl = next;
            let after = seq[(i + 2) % seq.len()];
            let p0 = *poly.last().unwrap();
            flatten_quadratic(p0, (ctrl.0, ctrl.1), (after.0, after.1), &mut poly);
            i += 2;
        }
    }
    poly
}

fn flatten_quadratic(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), out: &mut Vec<(f64, f64)>) {
    const STEPS: usize = 8;
    for i in 1..=STEPS {
        let t = i as f64 / STEPS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * p0.0 + 2.0 * mt * t * c.0 + t * t * p1.0;
        let y = mt * mt * p0.1 + 2.0 * mt * t * c.1 + t * t * p1.1;
        out.push((x, y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::cff_to_otf::assemble_sfnt;

    /// A minimal TrueType program whose ONLY `cmap` subtable is Macintosh
    /// (platform 1, encoding 0), format 0 — the shape of the subset fonts PDF
    /// producers emit (no Unicode subtable at all). `pairs` maps Mac OS Roman
    /// bytes to glyph ids.
    fn mac_only_font(pairs: &[(u8, u8)], num_glyphs: u16) -> Vec<u8> {
        let mut sub = Vec::with_capacity(262);
        sub.extend_from_slice(&0u16.to_be_bytes()); // format 0
        sub.extend_from_slice(&262u16.to_be_bytes()); // length
        sub.extend_from_slice(&0u16.to_be_bytes()); // language
        let mut ids = [0u8; 256];
        for &(code, gid) in pairs {
            ids[code as usize] = gid;
        }
        sub.extend_from_slice(&ids);

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes()); // version
        cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
        cmap.extend_from_slice(&1u16.to_be_bytes()); // platformID = Macintosh
        cmap.extend_from_slice(&0u16.to_be_bytes()); // encodingID = Roman
        cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
        cmap.extend_from_slice(&sub);

        let mut head = Vec::with_capacity(54);
        head.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        head.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        head.extend_from_slice(&0u32.to_be_bytes());
        head.extend_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head.extend_from_slice(&0x000Bu16.to_be_bytes());
        head.extend_from_slice(&1000u16.to_be_bytes());
        head.extend_from_slice(&0u64.to_be_bytes());
        head.extend_from_slice(&0u64.to_be_bytes());
        head.extend_from_slice(&0i16.to_be_bytes());
        head.extend_from_slice(&(-200i16).to_be_bytes());
        head.extend_from_slice(&1000i16.to_be_bytes());
        head.extend_from_slice(&800i16.to_be_bytes());
        head.extend_from_slice(&0u16.to_be_bytes());
        head.extend_from_slice(&8u16.to_be_bytes());
        head.extend_from_slice(&2i16.to_be_bytes());
        head.extend_from_slice(&0i16.to_be_bytes()); // short loca
        head.extend_from_slice(&0i16.to_be_bytes());

        let mut hhea = Vec::with_capacity(36);
        hhea.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea.extend_from_slice(&800i16.to_be_bytes());
        hhea.extend_from_slice(&(-200i16).to_be_bytes());
        hhea.extend_from_slice(&0i16.to_be_bytes());
        hhea.extend_from_slice(&500u16.to_be_bytes());
        for _ in 0..11 {
            hhea.extend_from_slice(&0i16.to_be_bytes());
        }
        hhea.extend_from_slice(&num_glyphs.to_be_bytes());

        let mut hmtx = Vec::new();
        for _ in 0..num_glyphs {
            hmtx.extend_from_slice(&500u16.to_be_bytes());
            hmtx.extend_from_slice(&0i16.to_be_bytes());
        }

        let mut maxp = Vec::with_capacity(32);
        maxp.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp.extend_from_slice(&num_glyphs.to_be_bytes());
        for _ in 0..13 {
            maxp.extend_from_slice(&0u16.to_be_bytes());
        }

        let loca = vec![0u8; (num_glyphs as usize + 1) * 2];

        let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"cmap", cmap),
            (b"glyf", Vec::new()),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
        ];
        tables.sort_by(|a, b| a.0.cmp(b.0));
        assemble_sfnt(0x0001_0000, &mut tables)
    }

    /// A Macintosh subtable's codes are Mac OS Roman BYTES, not Unicode
    /// scalars: looking `é` (U+00E9) up as code 0xE9 returns the glyph of Mac
    /// byte 0xE9 (`È`), which paints the wrong letter.
    #[test]
    fn gid_for_unicode_translates_mac_roman_subtable_codes() {
        let ttf = mac_only_font(&[(0x8E, 7), (0xE9, 9), (0x41, 3)], 16);
        let font = TrueTypeFont::parse(&ttf).expect("mac-only sfnt parses");
        assert_eq!(
            font.gid_for_unicode(0xE9),
            Some(7),
            "e-acute must resolve through its Mac byte 0x8E"
        );
        assert_eq!(
            font.gid_for_unicode(0xC8),
            Some(9),
            "E-grave must resolve through its Mac byte 0xE9"
        );
        assert_eq!(
            font.gid_for_unicode(0x41),
            Some(3),
            "ASCII coincides with Mac Roman"
        );
        assert_eq!(
            font.gid_for_unicode(0x4E2D),
            None,
            "a scalar with no Mac Roman byte resolves to nothing"
        );
    }
}
