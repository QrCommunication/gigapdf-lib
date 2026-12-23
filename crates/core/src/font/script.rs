//! Which script a character belongs to — the input of the catalog's
//! script → family table ([`super::catalog::fallback_families`]).
//!
//! The HTML renderer resolves **one** face per style, so a document whose
//! declared family carries no CJK or Arabic glyph draws `.notdef` (or `?`) for
//! every character of that script. Knowing a character's script is what lets
//! the engine fall back to a family that covers it, and what lets
//! [`crate::html::needed_fonts`] ask the host for that family even when the
//! document declares nothing but `sans-serif`.
//!
//! Classification is by Unicode block ranges (Unicode 15), which is enough for
//! font selection: a face that covers a script's blocks covers its letters.
//! Characters that belong to no script in particular — digits, punctuation,
//! spaces, combining marks — return `None` and stay with the run's own face.

/// A writing system the engine can route to a covering family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Script {
    Latin,
    Greek,
    Cyrillic,
    Armenian,
    Georgian,
    Hebrew,
    Arabic,
    Syriac,
    Devanagari,
    Bengali,
    Gurmukhi,
    Gujarati,
    Oriya,
    Tamil,
    Telugu,
    Kannada,
    Malayalam,
    Sinhala,
    Thai,
    Lao,
    Tibetan,
    Myanmar,
    Khmer,
    Ethiopic,
    Han,
    Hiragana,
    Katakana,
    Hangul,
}

/// The script `c` belongs to, or `None` for script-neutral characters
/// (digits, punctuation, spaces, combining marks, symbols).
pub fn script_of(c: char) -> Option<Script> {
    let u = c as u32;
    Some(match u {
        // Latin: Basic Latin letters, Latin-1 Supplement, Extended-A/B,
        // IPA, Latin Extended Additional, Latin Extended-C/D/E, ligatures.
        0x0041..=0x005A
        | 0x0061..=0x007A
        | 0x00C0..=0x024F
        | 0x1E00..=0x1EFF
        | 0x2C60..=0x2C7F
        | 0xA720..=0xA7FF
        | 0xFB00..=0xFB06 => Script::Latin,
        // Greek and Coptic, Greek Extended.
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Script::Greek,
        // Cyrillic, Cyrillic Supplement, Cyrillic Extended-A/B.
        0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => Script::Cyrillic,
        0x0530..=0x058F => Script::Armenian,
        // Georgian, Georgian Supplement.
        0x10A0..=0x10FF | 0x1C90..=0x1CBF | 0x2D00..=0x2D2F => Script::Georgian,
        // Hebrew, Hebrew presentation forms.
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => Script::Hebrew,
        // Arabic, Arabic Supplement/Extended, presentation forms A/B.
        0x0600..=0x06FF
        | 0x0750..=0x077F
        | 0x08A0..=0x08FF
        | 0xFB50..=0xFDFF
        | 0xFE70..=0xFEFF => Script::Arabic,
        0x0700..=0x074F => Script::Syriac,
        0x0900..=0x097F => Script::Devanagari,
        0x0980..=0x09FF => Script::Bengali,
        0x0A00..=0x0A7F => Script::Gurmukhi,
        0x0A80..=0x0AFF => Script::Gujarati,
        0x0B00..=0x0B7F => Script::Oriya,
        0x0B80..=0x0BFF => Script::Tamil,
        0x0C00..=0x0C7F => Script::Telugu,
        0x0C80..=0x0CFF => Script::Kannada,
        0x0D00..=0x0D7F => Script::Malayalam,
        0x0D80..=0x0DFF => Script::Sinhala,
        0x0E00..=0x0E7F => Script::Thai,
        0x0E80..=0x0EFF => Script::Lao,
        0x0F00..=0x0FFF => Script::Tibetan,
        0x1000..=0x109F => Script::Myanmar,
        0x1780..=0x17FF => Script::Khmer,
        0x1200..=0x137F | 0x1380..=0x139F | 0x2D80..=0x2DDF => Script::Ethiopic,
        // Han: CJK radicals, kangxi, CJK symbols and punctuation, hiragana is
        // separate below, CJK Unified Ideographs (incl. extensions A–G),
        // compatibility ideographs, the full-width forms that only a CJK face
        // carries.
        0x2E80..=0x2FDF
        | 0x3005
        | 0x3007
        | 0x3021..=0x3029
        | 0x3038..=0x303B
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x2A6DF
        | 0x2A700..=0x2EBEF
        | 0x2F800..=0x2FA1F
        | 0x30000..=0x3134F => Script::Han,
        0x3040..=0x309F => Script::Hiragana,
        // Katakana, katakana phonetic extensions, half-width katakana.
        0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Script::Katakana,
        // Hangul jamo, compatibility jamo, extended-A/B, syllables.
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF => {
            Script::Hangul
        }
        _ => return None,
    })
}

/// Every script `text` contains, in a stable order (first appearance).
pub fn scripts_in(text: &str) -> Vec<Script> {
    let mut out: Vec<Script> = Vec::new();
    for c in text.chars() {
        if let Some(s) = script_of(c) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_the_scripts_the_renderer_routes() {
        assert_eq!(script_of('a'), Some(Script::Latin));
        assert_eq!(script_of('é'), Some(Script::Latin));
        assert_eq!(script_of('Ω'), Some(Script::Greek));
        assert_eq!(script_of('д'), Some(Script::Cyrillic));
        assert_eq!(script_of('ש'), Some(Script::Hebrew));
        assert_eq!(script_of('م'), Some(Script::Arabic));
        assert_eq!(script_of('日'), Some(Script::Han));
        assert_eq!(script_of('本'), Some(Script::Han));
        assert_eq!(script_of('語'), Some(Script::Han));
        assert_eq!(script_of('の'), Some(Script::Hiragana));
        assert_eq!(script_of('ア'), Some(Script::Katakana));
        assert_eq!(script_of('한'), Some(Script::Hangul));
        assert_eq!(script_of('ก'), Some(Script::Thai));
        assert_eq!(script_of('द'), Some(Script::Devanagari));
    }

    #[test]
    fn script_neutral_characters_have_no_script() {
        for c in [' ', '0', '9', '.', ',', '-', '—', '€', '\n', '\u{200B}'] {
            assert_eq!(script_of(c), None, "{c:?} must stay with the run's face");
        }
    }

    #[test]
    fn scripts_in_keeps_first_appearance_order() {
        assert_eq!(
            scripts_in("abc 日本語のテキスト مرحبا"),
            vec![
                Script::Latin,
                Script::Han,
                Script::Hiragana,
                Script::Katakana,
                Script::Arabic,
            ]
        );
        assert!(scripts_in("123 — €").is_empty());
    }
}
