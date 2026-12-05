use rustlayout_core::{LayoutOverlay, thermal_rgba};

const PANEL_WIDTH: i64 = 208;
const PANEL_HEIGHT: i64 = 42;
const PANEL_EDGE: [u8; 4] = [61, 75, 90, 255];
const PANEL_BACKGROUND: [u8; 4] = [14, 21, 30, 255];
const TEXT: [u8; 4] = [234, 241, 248, 255];

pub(super) fn paint_legends(
    width: i64,
    height: i64,
    overlays: &[LayoutOverlay],
    mut paint: impl FnMut([i64; 4], [u8; 4]),
) {
    let margin = 8.min(width / 8).min(height / 8);
    let right = width - margin;
    let panel_width = (right - margin).min(PANEL_WIDTH);
    let left = right - panel_width;
    let mut bottom = height - margin;
    let labeled = panel_width >= 104 && bottom >= PANEL_HEIGHT;
    let row_height = if labeled { PANEL_HEIGHT } else { bottom.min(6) };
    if panel_width <= 0 || row_height <= 0 {
        return;
    }

    for (overlay, heatmap) in overlays
        .iter()
        .filter_map(|overlay| overlay.heatmap.as_ref().map(|heatmap| (overlay, heatmap)))
    {
        let top = bottom - row_height;
        if top < 0 {
            break;
        }
        let constant = heatmap.min_value == heatmap.max_value;
        if labeled {
            paint([left, top, right, bottom], PANEL_EDGE);
            paint([left + 1, top + 1, right - 1, bottom - 1], PANEL_BACKGROUND);
            let x0 = left + 7;
            let x1 = right - 7;
            let scale = if panel_width >= 180 { 2 } else { 1 };
            let capacity = ((x1 - x0) / (4 * scale)) as usize;
            let unit = heatmap.unit.chars().take(capacity / 2);
            let unit_chars = unit.clone().count();
            let unit_width = text_width(unit_chars, scale);
            paint_text(
                &mut paint,
                x0,
                top + 5,
                scale,
                overlay
                    .title
                    .chars()
                    .take(capacity.saturating_sub(unit_chars + 1)),
            );
            paint_text(&mut paint, x1 - unit_width, top + 5, scale, unit);
            paint_ramp(&mut paint, [x0, top + 18, x1, top + 25], constant);

            let min = scale_label(heatmap.min_value);
            let max = (!constant).then(|| scale_label(heatmap.max_value));
            let label_chars = min.len() + max.as_ref().map_or(0, |value| value.len() + 1);
            let label_scale = if text_width(label_chars, scale) <= x1 - x0 {
                scale
            } else {
                1
            };
            paint_text(&mut paint, x0, top + 28, label_scale, min.chars());
            if let Some(max) = max {
                let x = x1 - text_width(max.len(), label_scale);
                paint_text(&mut paint, x, top + 28, label_scale, max.chars());
            }
        } else {
            paint_ramp(&mut paint, [left, top, right, bottom], constant);
        }
        bottom = top - 4;
    }
}

fn paint_ramp(
    paint: &mut impl FnMut([i64; 4], [u8; 4]),
    [left, top, right, bottom]: [i64; 4],
    constant: bool,
) {
    let denominator = (right - left - 1).max(1) as f64;
    for x in left..right {
        let t = if constant {
            0.5
        } else {
            (x - left) as f64 / denominator
        };
        paint([x, top, x + 1, bottom], thermal_rgba(t, 255));
    }
}

fn scale_label(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let decimal = value.to_string();
    if decimal.len() <= 10 {
        decimal
    } else {
        format!("{value:.3e}")
    }
}

fn text_width(chars: usize, scale: i64) -> i64 {
    (4 * chars as i64 - 1).max(0) * scale
}

fn paint_text(
    paint: &mut impl FnMut([i64; 4], [u8; 4]),
    mut x: i64,
    y: i64,
    scale: i64,
    chars: impl Iterator<Item = char>,
) {
    for character in chars {
        let bitmap = glyph(character);
        for row in 0..5 {
            for col in 0..3 {
                if bitmap & (1 << ((4 - row) * 3 + (2 - col))) != 0 {
                    let left = x + col * scale;
                    let top = y + row * scale;
                    paint([left, top, left + scale, top + scale], TEXT);
                }
            }
        }
        x += 4 * scale;
    }
}

// Each octal digit is one row of a 3×5 bitmap, with the highest bit on the left.
fn glyph(character: char) -> u16 {
    match character {
        '0' => 0o75557,
        '1' => 0o26227,
        '2' => 0o71747,
        '3' => 0o71717,
        '4' => 0o55711,
        '5' => 0o74717,
        '6' => 0o74757,
        '7' => 0o71111,
        '8' => 0o75757,
        '9' => 0o75717,
        'A' => 0o25755,
        'B' => 0o65656,
        'C' => 0o74447,
        'D' => 0o65556,
        'E' => 0o74647,
        'F' => 0o74644,
        'G' => 0o74557,
        'H' => 0o55755,
        'I' => 0o72227,
        'J' => 0o31156,
        'K' => 0o55655,
        'L' => 0o44447,
        'M' => 0o57755,
        'N' => 0o57775,
        'O' => 0o25552,
        'P' => 0o75644,
        'Q' => 0o75573,
        'R' => 0o75655,
        'S' => 0o34716,
        'T' => 0o72222,
        'U' => 0o55557,
        'V' => 0o55552,
        'W' => 0o55575,
        'X' => 0o55255,
        'Y' => 0o55222,
        'Z' => 0o71247,
        'a' => 0o03757,
        'b' => 0o46556,
        'c' => 0o03443,
        'd' => 0o13553,
        'e' => 0o02743,
        'f' => 0o12722,
        'g' => 0o03536,
        'h' => 0o46555,
        'i' => 0o20222,
        'j' => 0o10116,
        'k' => 0o45655,
        'l' => 0o62223,
        'm' => 0o07555,
        'n' => 0o06555,
        'o' => 0o02552,
        'p' => 0o06564,
        'q' => 0o03531,
        'r' => 0o05644,
        's' => 0o03416,
        't' => 0o27223,
        'u' => 0o05553,
        'v' => 0o05552,
        'w' => 0o05575,
        'x' => 0o05225,
        'y' => 0o05536,
        'z' => 0o07127,
        '.' => 0o00002,
        ',' => 0o00024,
        ':' => 0o02020,
        '-' | '−' => 0o00700,
        '+' => 0o02720,
        '/' => 0o11244,
        '_' => 0o00007,
        '%' => 0o51245,
        '°' => 0o22000,
        'µ' | 'μ' => 0o05574,
        'Ω' => 0o25577,
        ' ' | '\t' | '\r' | '\n' => 0,
        _ => 0o71202,
    }
}
