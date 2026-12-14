//! Refine the recognizer's column estimates against the captured glyphs.

use super::{Image, Word};

/// Paddle emits individual Han characters. Keep punctuation, Latin, spaces
/// and changes of line height out of the fixed-pitch fit.
pub(super) fn refine(image: &Image, words: &mut [Word]) {
    for run in words.chunk_by_mut(|a, b| {
        han(a) && han(b) && !b.spaced && a.rect[1] == b.rect[1] && a.rect[3] == b.rect[3]
    }) {
        if run.len() >= 3 {
            fit(image, run);
        }
    }
    for i in 1..words.len() {
        let (before, after) = words.split_at_mut(i);
        let (a, b) = (&mut before[i - 1], &mut after[0]);
        if b.spaced || a.carets.len() != 2 || b.carets.len() != 2 {
            continue;
        }
        let width = (a.carets[1] - a.carets[0]).max(b.carets[1] - b.carets[0]);
        if (a.carets[1] - b.carets[0]).abs() > width * 0.5 || a.carets[0] >= b.carets[0] || a.carets[1] >= b.carets[1] {
            continue;
        }
        // The peak of a full-width stop sits near its ink, often well
        // left of the cell center. Use the neighboring Han edge for both
        // hit testing and painting so dragging cannot jump backwards.
        if han(a) && punctuation(b) && b.carets[0] <= a.carets[1] {
            a.rect[2] = a.carets[1];
            b.rect[0] = a.carets[1];
            b.carets[0] = a.carets[1];
        } else if punctuation(a) && han(b) {
            b.rect[0] = b.carets[0];
            a.rect[2] = b.carets[0];
            a.carets[1] = b.carets[0];
        }
    }
}

fn han(word: &Word) -> bool {
    word.carets.len() == 2
        && matches!(word.text.chars().next(), Some('\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'))
}

fn punctuation(word: &Word) -> bool {
    "，。、；：！？（）【】《》「」『』".contains(word.text.as_str())
}

/// The vertical projection measures how much ink a cut would cross. Use
/// the box's top and bottom margins to estimate the background, including
/// on dark themes.
fn projection(image: &Image, left: i32, right: i32, top: i32, bottom: i32) -> Vec<f32> {
    let gray = |x: i32, y: i32| {
        let i = (y as usize * image.width as usize + x as usize) * 4;
        let p = &image.pixels[i..i + 3];
        ((p[0] as u16 + 2 * p[1] as u16 + p[2] as u16) / 4) as u8
    };
    let mut margins: Vec<_> = (left..right).flat_map(|x| [gray(x, top), gray(x, bottom - 1)]).collect();
    let background = *margins.select_nth_unstable((right - left) as usize).1;
    (left..right).map(|x| {
        let sum: u32 = (top..bottom).map(|y| gray(x, y).abs_diff(background) as u32).sum();
        sum as f32 / (bottom - top) as f32
    }).collect()
}

/// Search nearby offsets and pitches jointly. A single low-ink column
/// inside a character cannot pull one cut away from its neighbors.
fn fit(image: &Image, run: &mut [Word]) {
    let n = run.len();
    let top = run[0].rect[1] as i32;
    let bottom = run[0].rect[3] as i32;
    let center = |word: &Word| (word.carets[0] + word.carets[1]) * 0.5;
    let pitch = (center(&run[n - 1]) - center(&run[0])) / (n - 1) as f32;
    if top < 0 || bottom > image.height || pitch < 6.0 || pitch > (bottom - top) as f32 * 1.25 {
        return;
    }
    let first = (center(&run[0]) - pitch / 2.0).round() as i32;
    let last = (center(&run[n - 1]) + pitch / 2.0).round() as i32;
    let radius = (pitch * 0.35).round().min(8.0) as i32;
    let left = (first - radius).max(0);
    let right = (last + radius + 1).min(image.width);
    if right <= left {
        return;
    }
    let ink = projection(image, left, right, top, bottom);
    let mean = ink.iter().sum::<f32>() / ink.len() as f32;
    if mean < 6.0 {
        return;
    }
    // Keep the recognizer's estimates unless the cuts are substantially
    // clearer than an average column. Prefer centers close to its peaks.
    let mut best = None;
    let mut limit = (n + 1) as f32 * 0.6;
    for start in left..=first + radius {
        for end in last - radius..right {
            let step = (end - start) as f32 / n as f32;
            let mut cost = 0.0;
            for i in 0..=n {
                let x = start as f32 + step * i as f32;
                cost += ink[(x.round() as i32 - left) as usize] / mean;
                if i < n {
                    let error = (x + step / 2.0 - center(&run[i])) / pitch;
                    cost += 2.0 * error * error;
                }
                if cost >= limit {
                    break;
                }
            }
            if cost < limit {
                best = Some((start, step));
                limit = cost;
            }
        }
    }
    if let Some((start, step)) = best {
        let cut = |i: usize| (start as f32 + step * i as f32).round();
        for (i, word) in run.iter_mut().enumerate() {
            word.rect[0] = cut(i);
            word.rect[2] = cut(i + 1);
            word.carets.copy_from_slice(&[word.rect[0], word.rect[2]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Word> {
        "春夏秋冬，A".chars().zip([11., 24., 43., 55., 72., 88.]).map(|(c, x)| Word {
            text: c.to_string(),
            rect: [x, 0., x + 15., 22.],
            spaced: false,
            carets: vec![x, x + 15.],
        }).collect()
    }

    #[test]
    fn adjacent_ideographs_share_a_cut_in_the_gutter() {
        for background in [30u8, 235] {
            let mut image = Image { width: 110, height: 22, pixels: vec![background; 110 * 22 * 4] };
            for y in 3..19 {
                for x in 8..72 {
                    // One clear column between glyphs, with a gap inside one glyph too.
                    if (x - 8) % 16 != 0 && x != 29 {
                        let start = (y * 110 + x) * 4;
                        image.pixels[start..start + 3].fill(255 - background);
                    }
                }
            }
            let mut words = sample();
            refine(&image, &mut words);
            for (i, word) in words[..4].iter().enumerate() {
                let left = 8. + 16. * i as f32;
                assert_eq!(word.carets, [left, left + 16.]);
                assert_eq!(word.rect, [left, 0., left + 16., 22.]);
            }
            assert_eq!(words[4..], sample()[4..], "leave punctuation and Latin alone");
        }
    }

    #[test]
    fn punctuation_shares_the_cut_with_the_adjacent_character() {
        let image = Image { width: 140, height: 22, pixels: vec![60; 140 * 22 * 4] };
        let mut words: Vec<_> = "山，水。".chars().zip([8., 19., 40., 52.]).map(|(c, x)| Word {
            text: c.to_string(),
            rect: [x, 0., x + 16., 22.],
            spaced: false,
            carets: vec![x, x + 16.],
        }).collect();
        refine(&image, &mut words);
        assert_eq!(words[1].carets, [24., 40.]);
        assert_eq!(words[3].carets, [56., 68.]);
        for pair in words.windows(2) {
            assert_eq!(pair[0].rect[2], pair[1].rect[0]);
        }
    }

    #[test]
    fn no_contrast_keeps_the_recognizers_estimate() {
        let mut words = sample();
        let image = Image { width: 110, height: 22, pixels: vec![64; 110 * 22 * 4] };
        refine(&image, &mut words);
        assert_eq!(words, sample());
    }
}
