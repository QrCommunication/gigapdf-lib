//! Spreadsheet content for the unified editable document model.
//!
//! A [`SheetBlock`] holds one or more [`Sheet`]s; each is a grid of typed
//! [`SheetCell`]s with optional merge ranges and per-column widths. This is the
//! editable counterpart of the XLSX/ODS reconstruction path — typed values, not
//! a rasterised table.

use crate::model::style::{Align, CellVAlign, CharStyle, Direction};
use crate::model::BorderStyle;

/// A block of spreadsheet content: one or more named sheets.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SheetBlock {
    pub sheets: Vec<Sheet>,
}

/// A single named worksheet.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sheet {
    pub name: String,
    pub rows: Vec<SheetRow>,
    pub merges: Vec<MergeRange>,
    /// Per-column widths in points; shorter than the widest row ⇒ defaults.
    pub col_widths: Vec<f64>,
    /// Frozen panes as `(rows, cols)`: the number of leading rows and columns
    /// pinned while the rest of the sheet scrolls (XLSX `<pane ySplit xSplit
    /// state="frozen">`). `(1, 0)` freezes the header row. `None` ⇒ no freeze.
    /// Additive: never serialized when unset.
    pub freeze: Option<(u32, u32)>,
}

/// One row of cells, with an optional fixed height (points).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SheetRow {
    pub cells: Vec<SheetCell>,
    /// Fixed row height in points. `None` ⇒ the suite's default/auto height.
    pub height: Option<f64>,
}

/// A single cell: a typed value plus optional number format, fill, and style.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SheetCell {
    pub value: CellValue,
    /// The cell's formula expression without the leading `=` (e.g. `"SUM(A1:A9)"`),
    /// as authored in the source (`<f>` in XLSX). `None` ⇒ a literal cell. The
    /// cached or locally evaluated result is kept in [`value`](SheetCell::value) for display.
    pub formula: Option<String>,
    /// Spreadsheet number format code (e.g. `"0.00"`, `"yyyy-mm-dd"`).
    pub number_format: Option<String>,
    /// RGB cell background, components `0.0..=1.0`. `None` = no fill.
    pub fill: Option<[f64; 3]>,
    pub style: CharStyle,
    /// Cell border (all four edges). `None` ⇒ no border.
    pub border: Option<BorderStyle>,
    /// Horizontal text alignment. `None` ⇒ the suite's default (general).
    pub align: Option<Align>,
    /// Vertical text alignment within the cell. `None` ⇒ the suite's default
    /// (`Bottom` for spreadsheet cells, per the OOXML `CT_CellAlignment@vertical`
    /// default). Round-trips XLSX `xf/alignment@vertical` and ODS
    /// `style:table-cell-properties@style:vertical-align`.
    pub vertical_align: Option<CellVAlign>,
    /// Wrap text within the cell. `false` ⇒ no wrapping (default).
    pub wrap: bool,
    /// Cell hyperlink target (an external URL, or an in-workbook `#Sheet!A1`
    /// location). `None` ⇒ no link.
    pub hyperlink: Option<String>,
    /// Text rotation in **signed degrees counter-clockwise** (`+45` slants
    /// up-right, `-45` down-right), from XLSX `alignment@textRotation` (whose
    /// `0..=90` maps to `+0..=+90` and `91..=180` to `-1..=-90`; the vertical
    /// marker `255` is not modelled). `None` ⇒ horizontal. Additive.
    pub rotation_deg: Option<i32>,
    /// Diagonal border line(s) across the cell (XLSX `border/diagonal` with
    /// `@diagonalUp`/`@diagonalDown`). `None` ⇒ none. Additive.
    pub diagonal: Option<DiagonalBorder>,
    /// Base reading direction of the cell's text, from XLSX
    /// `alignment@readingOrder` (`2` ⇒ right-to-left, `1` ⇒ left-to-right, `0`
    /// / absent ⇒ context-dependent) and ODS
    /// `style:table-cell-properties@style:writing-mode` (`rl-tb` ⇒ RTL). `None`
    /// ⇒ unspecified (reads left-to-right). Reuses the model [`Direction`] enum.
    /// Additive: never serialized when unset.
    pub direction: Option<Direction>,
}

/// A diagonal cell border: which diagonal(s) are drawn and the line to draw
/// them with. `up` runs bottom-left → top-right (XLSX `@diagonalUp`), `down`
/// top-left → bottom-right (`@diagonalDown`); both may be set (an X).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DiagonalBorder {
    pub up: bool,
    pub down: bool,
    pub border: BorderStyle,
}

/// A cell's typed value.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CellValue {
    #[default]
    Empty,
    Text(String),
    Number(f64),
    Bool(bool),
}

/// An inclusive merged-cell rectangle, `(r0, c0)`..=`(r1, c1)`, zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MergeRange {
    pub r0: usize,
    pub c0: usize,
    pub r1: usize,
    pub c1: usize,
}

use std::collections::{BTreeMap, BTreeSet};

const MAX_FORMULA_DEPTH: usize = 256;
const MAX_FORMULA_RANGE_CELLS: usize = 100_000;

pub(crate) fn evaluate_missing_formulas(sheet: &mut Sheet) {
    let source = sheet.clone();
    let mut evaluator = FormulaEvaluator {
        sheet: &source,
        memo: BTreeMap::new(),
        visiting: BTreeSet::new(),
    };
    for (r, row) in sheet.rows.iter_mut().enumerate() {
        for (c, cell) in row.cells.iter_mut().enumerate() {
            if cell.value != CellValue::Empty {
                continue;
            }
            let Some(formula) = cell.formula.clone() else {
                continue;
            };
            cell.value = match evaluator.cell(r, c, 0) {
                Some(CellValue::Empty) | None => CellValue::Text(format!("={formula}")),
                Some(value) => value,
            };
        }
    }
}

struct FormulaEvaluator<'a> {
    sheet: &'a Sheet,
    memo: BTreeMap<(usize, usize), CellValue>,
    visiting: BTreeSet<(usize, usize)>,
}

impl FormulaEvaluator<'_> {
    fn cell(&mut self, r: usize, c: usize, depth: usize) -> Option<CellValue> {
        let Some(cell) = self.sheet.rows.get(r).and_then(|row| row.cells.get(c)) else {
            return Some(CellValue::Empty);
        };
        if cell.formula.is_none() || cell.value != CellValue::Empty {
            return Some(cell.value.clone());
        }
        if let Some(value) = self.memo.get(&(r, c)) {
            return Some(value.clone());
        }
        if depth >= MAX_FORMULA_DEPTH || !self.visiting.insert((r, c)) {
            return None;
        }
        let value = cell.formula.as_deref().and_then(|formula| {
            FormulaParser::new(formula, self, depth + 1)
                .parse()
                .and_then(FormulaValue::into_cell)
        });
        self.visiting.remove(&(r, c));
        if let Some(value) = value {
            self.memo.insert((r, c), value.clone());
            Some(value)
        } else {
            None
        }
    }

    fn range(
        &mut self,
        start: (usize, usize),
        end: (usize, usize),
        depth: usize,
    ) -> Option<Vec<CellValue>> {
        let r0 = start.0.min(end.0);
        let r1 = start.0.max(end.0);
        let c0 = start.1.min(end.1);
        let c1 = start.1.max(end.1);
        let count = r1
            .checked_sub(r0)?
            .checked_add(1)?
            .checked_mul(c1.checked_sub(c0)?.checked_add(1)?)?;
        if count > MAX_FORMULA_RANGE_CELLS {
            return None;
        }
        let mut values = Vec::new();
        for r in r0..=r1 {
            for c in c0..=c1 {
                let cell = self.sheet.rows.get(r).and_then(|row| row.cells.get(c));
                let value = if cell
                    .is_some_and(|cell| cell.value == CellValue::Empty && cell.formula.is_some())
                {
                    self.cell(r, c, depth + 1)?
                } else {
                    cell.map(|cell| cell.value.clone())
                        .unwrap_or(CellValue::Empty)
                };
                values.push(value);
            }
        }
        Some(values)
    }
}

#[derive(Debug, Clone)]
enum FormulaValue {
    Empty,
    Number(f64),
    Text(String),
    Bool(bool),
    Range(Vec<CellValue>),
}

impl FormulaValue {
    fn number(&self) -> Option<f64> {
        match self {
            Self::Empty => Some(0.0),
            Self::Number(n) if n.is_finite() => Some(*n),
            Self::Text(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
            Self::Bool(v) => Some(if *v { 1.0 } else { 0.0 }),
            Self::Range(values) if values.len() == 1 => Self::from_cell(values[0].clone()).number(),
            _ => None,
        }
    }

    fn from_cell(value: CellValue) -> Self {
        match value {
            CellValue::Empty => Self::Empty,
            CellValue::Number(n) => Self::Number(n),
            CellValue::Text(s) => Self::Text(s),
            CellValue::Bool(v) => Self::Bool(v),
        }
    }

    fn into_cell(self) -> Option<CellValue> {
        match self {
            Self::Empty => Some(CellValue::Empty),
            Self::Number(n) if n.is_finite() => Some(CellValue::Number(n)),
            Self::Text(s) => Some(CellValue::Text(s)),
            Self::Bool(v) => Some(CellValue::Bool(v)),
            Self::Range(mut values) if values.len() == 1 => Some(values.remove(0)),
            _ => None,
        }
    }
}

struct FormulaParser<'a, 'b> {
    input: &'a [u8],
    pos: usize,
    evaluator: &'b mut FormulaEvaluator<'a>,
    depth: usize,
}

impl<'a, 'b> FormulaParser<'a, 'b> {
    fn new(input: &'a str, evaluator: &'b mut FormulaEvaluator<'a>, depth: usize) -> Self {
        Self {
            input: input
                .trim()
                .strip_prefix('=')
                .unwrap_or(input.trim())
                .as_bytes(),
            pos: 0,
            evaluator,
            depth,
        }
    }

    fn parse(mut self) -> Option<FormulaValue> {
        let value = self.sum()?;
        self.space();
        (self.pos == self.input.len()).then_some(value)
    }

    fn sum(&mut self) -> Option<FormulaValue> {
        let mut left = self.product()?;
        loop {
            self.space();
            let Some(op @ (b'+' | b'-')) = self.input.get(self.pos).copied() else {
                return Some(left);
            };
            self.pos += 1;
            let right = self.product()?;
            let a = left.number()?;
            let b = right.number()?;
            left = FormulaValue::Number(if op == b'+' { a + b } else { a - b });
        }
    }

    fn product(&mut self) -> Option<FormulaValue> {
        let mut left = self.unary()?;
        loop {
            self.space();
            let Some(op @ (b'*' | b'/')) = self.input.get(self.pos).copied() else {
                return Some(left);
            };
            self.pos += 1;
            let right = self.unary()?;
            let a = left.number()?;
            let b = right.number()?;
            if op == b'/' && b == 0.0 {
                return None;
            }
            left = FormulaValue::Number(if op == b'*' { a * b } else { a / b });
        }
    }

    fn unary(&mut self) -> Option<FormulaValue> {
        self.space();
        if let Some(op @ (b'+' | b'-')) = self.input.get(self.pos).copied() {
            self.pos += 1;
            let n = self.unary()?.number()?;
            return Some(FormulaValue::Number(if op == b'-' { -n } else { n }));
        }
        self.power()
    }

    fn power(&mut self) -> Option<FormulaValue> {
        let left = self.postfix()?;
        self.space();
        if self.input.get(self.pos) == Some(&b'^') {
            self.pos += 1;
            let right = self.unary()?;
            return Some(FormulaValue::Number(left.number()?.powf(right.number()?)));
        }
        Some(left)
    }

    fn postfix(&mut self) -> Option<FormulaValue> {
        let mut value = self.primary()?;
        loop {
            self.space();
            if self.input.get(self.pos) != Some(&b'%') {
                return Some(value);
            }
            self.pos += 1;
            value = FormulaValue::Number(value.number()? / 100.0);
        }
    }

    fn primary(&mut self) -> Option<FormulaValue> {
        self.space();
        match self.input.get(self.pos).copied()? {
            b'(' => {
                self.pos += 1;
                let value = self.sum()?;
                self.space();
                self.expect(b')')?;
                Some(value)
            }
            b'"' => self.string().map(FormulaValue::Text),
            b'0'..=b'9' | b'.' => self.number().map(FormulaValue::Number),
            b'[' | b'$' | b'A'..=b'Z' | b'a'..=b'z' => self.reference_or_name(),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<f64> {
        let start = self.pos;
        while matches!(self.input.get(self.pos), Some(b'0'..=b'9' | b'.')) {
            self.pos += 1;
        }
        if matches!(self.input.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.input.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.input.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        std::str::from_utf8(&self.input[start..self.pos])
            .ok()?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    }

    fn string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.input.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                if self.input.get(self.pos) == Some(&b'"') {
                    self.pos += 1;
                    out.push('"');
                } else {
                    return Some(out);
                }
            } else {
                let start = self.pos - 1;
                let width = utf8_char_width(b);
                if width == 0 || start + width > self.input.len() {
                    return None;
                }
                out.push_str(std::str::from_utf8(&self.input[start..start + width]).ok()?);
                self.pos = start + width;
            }
        }
        None
    }

    fn reference_or_name(&mut self) -> Option<FormulaValue> {
        let saved = self.pos;
        if let Some(start) = self.cell_ref() {
            self.space();
            if self.input.get(self.pos) == Some(&b':') {
                self.pos += 1;
                let end = self.cell_ref()?;
                return self
                    .evaluator
                    .range(start, end, self.depth)
                    .map(FormulaValue::Range);
            }
            return self
                .evaluator
                .cell(start.0, start.1, self.depth)
                .map(FormulaValue::from_cell);
        }
        self.pos = saved;
        let name = self.identifier()?.to_ascii_uppercase();
        self.space();
        if self.input.get(self.pos) != Some(&b'(') {
            return match name.as_str() {
                "TRUE" => Some(FormulaValue::Bool(true)),
                "FALSE" => Some(FormulaValue::Bool(false)),
                _ => None,
            };
        }
        self.pos += 1;
        let mut args = Vec::new();
        self.space();
        if self.input.get(self.pos) == Some(&b')') {
            self.pos += 1;
        } else {
            loop {
                args.push(self.sum()?);
                self.space();
                match self.input.get(self.pos).copied()? {
                    b',' | b';' => self.pos += 1,
                    b')' => {
                        self.pos += 1;
                        break;
                    }
                    _ => return None,
                }
            }
        }
        aggregate(&name, &args)
    }

    fn identifier(&mut self) -> Option<&'a str> {
        let start = self.pos;
        while matches!(
            self.input.get(self.pos),
            Some(b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'.')
        ) {
            self.pos += 1;
        }
        (self.pos > start)
            .then(|| std::str::from_utf8(&self.input[start..self.pos]).ok())
            .flatten()
    }

    fn cell_ref(&mut self) -> Option<(usize, usize)> {
        self.space();
        let start = self.pos;
        if self.input.get(self.pos) == Some(&b'[') {
            self.pos += 1;
        }
        if self.input.get(self.pos) == Some(&b'.') {
            self.pos += 1;
        }
        if self.input.get(self.pos) == Some(&b'$') {
            self.pos += 1;
        }
        let col_start = self.pos;
        while matches!(self.input.get(self.pos), Some(b'A'..=b'Z' | b'a'..=b'z')) {
            self.pos += 1;
        }
        if self.pos == col_start {
            self.pos = start;
            return None;
        }
        let col = self.input[col_start..self.pos].iter().fold(0usize, |n, b| {
            n.saturating_mul(26)
                .saturating_add((b.to_ascii_uppercase() - b'A' + 1) as usize)
        });
        if self.input.get(self.pos) == Some(&b'$') {
            self.pos += 1;
        }
        let row_start = self.pos;
        while matches!(self.input.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == row_start {
            self.pos = start;
            return None;
        }
        let row = std::str::from_utf8(&self.input[row_start..self.pos])
            .ok()?
            .parse::<usize>()
            .ok()?
            .checked_sub(1)?;
        if self.input.get(self.pos) == Some(&b']') {
            self.pos += 1;
        }
        Some((row, col - 1))
    }

    fn expect(&mut self, expected: u8) -> Option<()> {
        (self.input.get(self.pos) == Some(&expected)).then(|| self.pos += 1)
    }

    fn space(&mut self) {
        while matches!(self.input.get(self.pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }
}

fn aggregate(name: &str, args: &[FormulaValue]) -> Option<FormulaValue> {
    if !matches!(name, "SUM" | "AVERAGE" | "MIN" | "MAX") {
        return None;
    }
    let mut numbers = Vec::new();
    for arg in args {
        collect_numbers(arg, &mut numbers);
    }
    if numbers.is_empty() && name != "SUM" {
        return None;
    }
    let value = match name {
        "SUM" => numbers.iter().sum(),
        "AVERAGE" => numbers.iter().sum::<f64>() / numbers.len() as f64,
        "MIN" => numbers.into_iter().fold(f64::INFINITY, f64::min),
        "MAX" => numbers.into_iter().fold(f64::NEG_INFINITY, f64::max),
        _ => return None,
    };
    value.is_finite().then_some(FormulaValue::Number(value))
}

fn collect_numbers(value: &FormulaValue, out: &mut Vec<f64>) {
    match value {
        FormulaValue::Number(n) => out.push(*n),
        FormulaValue::Text(s) => {
            if let Ok(n) = s.trim().parse::<f64>() {
                out.push(n);
            }
        }
        FormulaValue::Bool(v) => out.push(if *v { 1.0 } else { 0.0 }),
        FormulaValue::Range(values) => {
            for value in values {
                collect_numbers(&FormulaValue::from_cell(value.clone()), out);
            }
        }
        FormulaValue::Empty => {}
    }
}

fn utf8_char_width(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}
