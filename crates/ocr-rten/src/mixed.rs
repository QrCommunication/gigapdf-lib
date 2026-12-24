use image::RgbImage;

use super::Script;

pub(crate) struct GlyphGroup {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
    pub components: usize,
}

#[derive(Clone, Copy)]
struct Component {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    area: usize,
}

struct Group {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    components: Vec<Component>,
}

fn otsu(image: &image::GrayImage) -> u8 {
    let mut histogram = [0u64; 256];
    for pixel in image.pixels() {
        histogram[pixel[0] as usize] += 1;
    }
    let total = image.width() as u64 * image.height() as u64;
    let sum: f64 = histogram
        .iter()
        .enumerate()
        .map(|(i, n)| i as f64 * *n as f64)
        .sum();
    let (mut weight, mut acc, mut best, mut threshold) = (0u64, 0.0, -1.0, 0u8);
    for (i, count) in histogram.iter().enumerate() {
        weight += count;
        if weight == 0 || weight == total {
            continue;
        }
        acc += i as f64 * *count as f64;
        let w0 = weight as f64;
        let w1 = (total - weight) as f64;
        let score = (sum * w0 - acc).powi(2) / (w0 * w1);
        if score > best {
            best = score;
            threshold = i as u8;
        }
    }
    threshold
}

fn components(image: &image::GrayImage, threshold: u8) -> Vec<Component> {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let ink: Vec<bool> = image.pixels().map(|p| p[0] < threshold).collect();
    let mut seen = vec![false; w * h];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for sy in 0..h {
        for sx in 0..w {
            let start = sy * w + sx;
            if !ink[start] || seen[start] {
                continue;
            }
            seen[start] = true;
            stack.push((sx, sy));
            let (mut x0, mut y0, mut x1, mut y1, mut area) = (sx, sy, sx, sy, 0);
            while let Some((x, y)) = stack.pop() {
                area += 1;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                    for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                        let i = ny * w + nx;
                        if ink[i] && !seen[i] {
                            seen[i] = true;
                            stack.push((nx, ny));
                        }
                    }
                }
            }
            out.push(Component {
                x0: x0 as u32,
                y0: y0 as u32,
                x1: x1 as u32,
                y1: y1 as u32,
                area,
            });
        }
    }
    out
}

fn mode(values: impl Iterator<Item = u32>) -> Option<u32> {
    let mut values: Vec<u32> = values.collect();
    values.sort_unstable();
    let mut best = None;
    let mut i = 0;
    while i < values.len() {
        let mut j = i + 1;
        while j < values.len() && values[j] == values[i] {
            j += 1;
        }
        if best.is_none_or(|(_, count)| j - i > count) {
            best = Some((values[i], j - i));
        }
        i = j;
    }
    best.map(|(value, _)| value)
}

fn group_components(components: &[Component], gap: u32) -> Vec<Group> {
    let mut sorted: Vec<Component> = components.to_vec();
    sorted.sort_by_key(|c| (c.x0, c.y0));
    let mut groups: Vec<Group> = Vec::new();
    for component in sorted {
        let joins = groups.last().is_some_and(|group| {
            i64::from(component.x0) - i64::from(group.x1) - 1 <= i64::from(gap)
        });
        if joins {
            let group = groups.last_mut().expect("a group exists");
            group.x0 = group.x0.min(component.x0);
            group.y0 = group.y0.min(component.y0);
            group.x1 = group.x1.max(component.x1);
            group.y1 = group.y1.max(component.y1);
            group.components.push(component);
        } else {
            groups.push(Group {
                x0: component.x0,
                y0: component.y0,
                x1: component.x1,
                y1: component.y1,
                components: vec![component],
            });
        }
    }
    groups
}

fn digit_shaped(group: &Group, baseline: u32, band_top: u32, band_h: f32) -> bool {
    let cs = &group.components;
    if cs.len() < 2 {
        return false;
    }
    let tops: Vec<u32> = cs.iter().map(|c| c.y0).collect();
    let bottoms: Vec<u32> = cs.iter().map(|c| c.y1).collect();
    let top = *tops.iter().min().expect("components exist");
    let bottom = *bottoms.iter().max().expect("components exist");
    let top_spread = *tops.iter().max().expect("components exist") - top;
    let bottom_spread = *bottoms.iter().max().expect("components exist")
        - *bottoms.iter().min().expect("components exist");
    let (mut min_aspect, mut max_aspect) = (f32::INFINITY, 0.0f32);
    for c in cs {
        let aspect = (c.x1 - c.x0 + 1) as f32 / (c.y1 - c.y0 + 1) as f32;
        min_aspect = min_aspect.min(aspect);
        max_aspect = max_aspect.max(aspect);
    }
    bottom <= baseline + (0.25 * band_h) as u32
        && top + (0.25 * band_h) as u32 >= band_top
        && top_spread as f32 <= 0.30 * band_h
        && bottom_spread as f32 <= 0.30 * band_h
        && (0.18..=1.05).contains(&min_aspect)
        && max_aspect <= 1.05
}

pub(crate) fn digit_shaped_groups(line: &RgbImage) -> Vec<GlyphGroup> {
    let gray = image::imageops::grayscale(line);
    let all = components(&gray, otsu(&gray));
    if all.is_empty() {
        return Vec::new();
    }
    let mut heights: Vec<u32> = all.iter().map(|c| c.y1 - c.y0 + 1).collect();
    heights.sort_unstable();
    let middle = heights.len() / 2;
    let median_h = if heights.len().is_multiple_of(2) {
        (heights[middle - 1] + heights[middle]) as f32 / 2.0
    } else {
        heights[middle] as f32
    };
    let Some(baseline) = mode(all.iter().map(|c| c.y1)) else {
        return Vec::new();
    };
    let tolerance = (0.12 * median_h).max(2.0) as u32;
    let on_baseline: Vec<Component> = all
        .iter()
        .copied()
        .filter(|c| c.y1.abs_diff(baseline) <= tolerance)
        .collect();
    let band_top = mode(on_baseline.iter().map(|c| c.y0)).unwrap_or(baseline);
    let band_h = (baseline + 1).saturating_sub(band_top).max(1) as f32;
    let kept: Vec<Component> = all
        .into_iter()
        .filter(|c| c.area >= 4 && (c.y1 - c.y0 + 1) as f32 >= 0.18 * median_h)
        .collect();
    let gap = (0.28 * median_h).round().max(2.0) as u32;
    group_components(&kept, gap)
        .into_iter()
        .filter(|group| digit_shaped(group, baseline, band_top, band_h))
        .map(|group| GlyphGroup {
            x0: group.x0,
            y0: group.y0,
            x1: group.x1,
            y1: group.y1,
            components: group.components.len(),
        })
        .collect()
}

pub(crate) struct NumericZone {
    pub components: usize,
    pub text: String,
    pub confidence: f32,
}

fn is_ltr(c: char) -> bool {
    c.is_alphanumeric() && !Script::Hebrew.contains(c) && !Script::Arabic.contains(c)
}

fn numeric_reading(zone: &NumericZone) -> bool {
    let text: String = zone.text.chars().filter(|c| *c != ' ').collect();
    zone.confidence >= 0.95
        && text.chars().any(|c| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '/' | '-'))
        && text.chars().filter(|c| c.is_ascii_digit()).count() <= zone.components
}

fn ltr_runs(chars: &[char]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut start = None;
    for (i, c) in chars.iter().enumerate() {
        if is_ltr(*c) {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            runs.push((s, i - 1));
        }
    }
    if let Some(s) = start {
        runs.push((s, chars.len() - 1));
    }
    runs
}

fn component_cost(zone: &NumericZone, run_len: usize) -> f32 {
    zone.components.abs_diff(run_len) as f32 / zone.components.max(run_len).max(1) as f32
}

#[derive(Clone, Copy)]
struct Step {
    prev: (usize, usize),
    replacement: Option<(usize, usize, f32)>,
}

pub(crate) fn merge_numeric_zones(text: &str, zones: &[NumericZone]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let runs = ltr_runs(&chars);
    let readings: Vec<&NumericZone> = zones
        .iter()
        .filter(|zone| numeric_reading(zone))
        .rev()
        .collect();
    if readings.is_empty() || runs.is_empty() || readings.len() > runs.len() {
        return text.to_string();
    }

    let (n, m) = (readings.len(), runs.len());
    let mut costs = vec![vec![f32::INFINITY; m + 1]; n + 1];
    let mut steps: Vec<Vec<Option<Step>>> = vec![vec![None; m + 1]; n + 1];
    costs[0].fill(0.0);
    for i in 1..=n {
        for j in 1..=m {
            let skip = costs[i][j - 1];
            let (s, e) = runs[j - 1];
            let run_len = chars[s..=e].iter().filter(|c| is_ltr(**c)).count();
            let cost = component_cost(readings[i - 1], run_len);
            let matched = costs[i - 1][j - 1] + cost;
            if skip <= matched {
                costs[i][j] = skip;
                steps[i][j] = Some(Step {
                    prev: (i, j - 1),
                    replacement: None,
                });
            } else {
                costs[i][j] = matched;
                steps[i][j] = Some(Step {
                    prev: (i - 1, j - 1),
                    replacement: Some((j - 1, i - 1, cost)),
                });
            }
        }
    }

    let mut replacements = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        let Some(step) = steps[i][j] else {
            return text.to_string();
        };
        if let Some((run, reading, cost)) = step.replacement {
            if cost <= 0.75 {
                replacements.push((run, reading));
            }
        }
        (i, j) = step.prev;
    }
    if i != 0 {
        return text.to_string();
    }

    replacements.sort_by_key(|(run, _)| std::cmp::Reverse(runs[*run].0));
    let mut merged = chars;
    for (run, reading) in replacements {
        let (s, e) = runs[run];
        merged.splice(s..=e, readings[reading].text.chars().filter(|c| *c != ' '));
    }
    merged.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use image::Rgb;

    use super::*;

    fn zone(components: usize, text: &str, confidence: f32) -> NumericZone {
        NumericZone {
            components,
            text: text.to_string(),
            confidence,
        }
    }

    #[test]
    fn component_count_selects_the_matching_run() {
        let merged = merge_numeric_zones("ג6ב  43", &[zone(2, "34", 0.99)]);
        assert_eq!(merged, "ג6ב  34");
    }

    #[test]
    fn low_confidence_zone_keeps_the_hebrew_reading() {
        let text = "ג6ב  43";
        assert_eq!(merge_numeric_zones(text, &[zone(2, "34", 0.94)]), text);
    }

    #[test]
    fn more_digits_than_components_keeps_the_hebrew_reading() {
        let text = "ג6ב  43";
        assert_eq!(merge_numeric_zones(text, &[zone(2, "343", 0.99)]), text);
    }

    #[test]
    fn non_numeric_zone_keeps_the_hebrew_reading() {
        let text = "ג6ב  43";
        assert_eq!(merge_numeric_zones(text, &[zone(2, "AB", 0.99)]), text);
    }

    #[test]
    fn multiple_zones_keep_hebrew_characters_and_stable_offsets() {
        let zones = [zone(4, "2026", 0.99), zone(2, "34", 0.99)];
        let merged = merge_numeric_zones("א1 ב22", &zones);
        assert_eq!(merged, "א34 ב2026");
        assert_eq!(
            "א1 ב22"
                .chars()
                .filter(|c| Script::Hebrew.contains(*c))
                .collect::<String>(),
            merged
                .chars()
                .filter(|c| Script::Hebrew.contains(*c))
                .collect::<String>()
        );
    }

    #[test]
    fn segmentation_groups_glyphs_and_rejects_an_ascender_group() {
        let mut image = RgbImage::from_pixel(60, 16, Rgb([255, 255, 255]));
        image.put_pixel(59, 15, Rgb([128, 128, 128]));
        for (x0, x1, y0) in [(2, 4, 4), (6, 8, 4), (22, 24, 0), (26, 28, 4)] {
            for y in y0..=11 {
                for x in x0..=x1 {
                    image.put_pixel(x, y, Rgb([0, 0, 0]));
                }
            }
        }
        let groups = digit_shaped_groups(&image);
        assert_eq!(groups.len(), 1);
        assert_eq!((groups[0].x0, groups[0].x1), (2, 8));
        assert_eq!(groups[0].components, 2);
    }
}
