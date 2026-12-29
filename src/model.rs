// SPDX-License-Identifier: GPL-3.0-only

//! How the overview is arranged, apart from drawing it.

use std::ops::Range;

/// A run of previews drawn side by side, all shrunk by the same factor.
#[derive(Debug, PartialEq)]
pub struct Row {
    pub items: Range<usize>,
    pub scale: f32,
}

/// The factor which fits `sizes` side by side in `width` by `height`. `caption`
/// is the height over each preview, which does not shrink. Never enlarges.
fn fit(sizes: &[(f32, f32)], (width, height): (f32, f32), gap: f32, caption: f32) -> f32 {
    let gaps = gap * sizes.len().saturating_sub(1) as f32;
    let widths: f32 = sizes.iter().map(|size| size.0).sum();
    let tallest = sizes.iter().map(|size| size.1).fold(1.0, f32::max);
    ((width - gaps) / widths.max(1.0))
        .min((height - caption) / tallest)
        .clamp(0.0, 1.0)
}

/// Puts windows of these sizes in one row, or in two if that shows them larger.
pub fn arrange(sizes: &[(f32, f32)], area: (f32, f32), gap: f32, caption: f32) -> Vec<Row> {
    if sizes.is_empty() {
        return Vec::new();
    }
    let one = fit(sizes, area, gap, caption);
    let half = (area.0, (area.1 - gap) / 2.0);
    let two = (1..sizes.len())
        .map(|split| {
            let top = fit(&sizes[..split], half, gap, caption);
            let bottom = fit(&sizes[split..], half, gap, caption);
            (split, top, bottom)
        })
        .max_by(|a, b| a.1.min(a.2).total_cmp(&b.1.min(b.2)));
    match two {
        Some((split, top, bottom)) if top.min(bottom) > one => vec![
            Row {
                items: 0..split,
                scale: top,
            },
            Row {
                items: split..sizes.len(),
                scale: bottom,
            },
        ],
        _ => vec![Row {
            items: 0..sizes.len(),
            scale: one,
        }],
    }
}

/// The size of a workspace's picture: a fixed height if it is wider than tall,
/// else a fixed width.
pub fn thumbnail_size((width, height): (f32, f32)) -> (f32, f32) {
    let (width, height) = (width.max(1.0), height.max(1.0));
    if width > height {
        (126.0 * width / height, 126.0)
    } else {
        (160.0, 160.0 * height / width)
    }
}

/// The workspace `steps` after the one at `current`, going round.
pub fn cycle(current: usize, steps: isize, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (current as isize + steps).rem_euclid(count as isize) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_windows_keep_their_size_in_one_row() {
        let rows = arrange(&[(100.0, 80.0); 2], (1000.0, 600.0), 16.0, 40.0);
        assert_eq!(
            rows,
            vec![Row {
                items: 0..2,
                scale: 1.0
            }]
        );
    }

    #[test]
    fn wide_windows_take_two_rows() {
        let rows = arrange(&[(800.0, 400.0); 4], (1000.0, 800.0), 16.0, 40.0);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].items.clone(), rows[1].items.clone()), (0..2, 2..4));
        assert!(rows[0].scale > fit(&[(800.0, 400.0); 4], (1000.0, 800.0), 16.0, 40.0));
    }

    #[test]
    fn no_windows_no_rows_and_no_room_no_size() {
        assert!(arrange(&[], (10.0, 10.0), 16.0, 40.0).is_empty());
        let rows = arrange(&[(800.0, 400.0)], (0.0, 0.0), 16.0, 40.0);
        assert_eq!(rows[0].scale, 0.0);
    }

    #[test]
    fn scrolling_goes_round_the_workspaces() {
        assert_eq!(cycle(0, -1, 3), 2);
        assert_eq!(cycle(2, 1, 3), 0);
        assert_eq!(cycle(0, 1, 0), 0);
    }
}
