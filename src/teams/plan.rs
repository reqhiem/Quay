use gpui_kit::*;

use crate::tmux::{self, Layout, PaneId};

/// The room the view has, as last painted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Metrics {
    pub(super) size: Size<Pixels>,
    pub(super) cell: Size<Pixels>,
    /// Each pane's header and padding: the space above and left of its terminal grid.
    pub(super) chrome: Size<Pixels>,
}

/// `total` split into `n` spans with 1px dividers between them, in whole pixels but for the last
/// span, which takes what is left.
pub(super) fn spans(total: Pixels, n: usize) -> impl Iterator<Item = (Pixels, Pixels)> {
    let each = ((total - px((n - 1) as f32)) * (1. / n as f32))
        .floor()
        .max(px(0.));
    (0..n).map(move |i| {
        let start = (each + px(1.)) * i as f32;
        (start, if i + 1 == n { total - start } else { each })
    })
}

/// `caps` cut down, the largest first, until they add up to `total`; `None` if one reaches 0.
pub(super) fn fit(mut caps: Vec<u16>, total: u16) -> Option<Vec<u16>> {
    while caps.iter().sum::<u16>() > total {
        *caps.iter_mut().max()? -= 1;
    }
    caps.iter().all(|&c| c > 0).then_some(caps)
}

/// Our layout for the panes in window order `order` (lead first): each pane's rectangle in the
/// view, the lead in a column two fifths wide and teammates in a grid filled row by row, and the
/// tmux layout giving each pane the cells that fit in its rectangle. `None` for the layout when a
/// pane has no room for a cell.
pub(super) fn plan(order: &[PaneId], metrics: Metrics) -> (Vec<Bounds<Pixels>>, Option<Layout>) {
    let Some(mates) = order.len().checked_sub(1) else {
        return (Vec::new(), None);
    };
    let grid_cols = (1..=mates).find(|c| c * c >= mates).unwrap_or(1);
    let mut rects = vec![Bounds::new(Point::default(), metrics.size)];
    if mates > 0 {
        let lead_w = (metrics.size.width * 0.4).floor();
        rects[0].size.width = lead_w;
        let grid_x = lead_w + px(1.);
        for (row, (y, height)) in spans(metrics.size.height, mates.div_ceil(grid_cols)).enumerate()
        {
            let in_row = (mates - row * grid_cols).min(grid_cols);
            for (x, width) in spans(metrics.size.width - grid_x, in_row) {
                rects.push(Bounds::new(point(grid_x + x, y), size(width, height)));
            }
        }
    }
    let layout = cells(order, &rects, metrics, grid_cols);
    (rects, layout)
}

/// The tmux layout for `rects`: no pane gets more cells than fit in its rectangle, and the sizes
/// add up as tmux needs. Where a pane has room for more than its row or column allows, the rest
/// stays blank.
pub(super) fn cells(
    order: &[PaneId],
    rects: &[Bounds<Pixels>],
    metrics: Metrics,
    grid_cols: usize,
) -> Option<Layout> {
    let Metrics { cell, chrome, .. } = metrics;
    let fits: Vec<(u16, u16)> = rects
        .iter()
        .map(|r| {
            let cols = (r.size.width - chrome.width) / cell.width;
            let rows = (r.size.height - chrome.height) / cell.height;
            (cols as u16, rows as u16)
        })
        .collect();
    if fits.iter().any(|&(cols, rows)| cols == 0 || rows == 0) {
        return None;
    }
    let (&(lead_cols, lead_rows), mates) = fits.split_first()?;
    if mates.is_empty() {
        return tmux::lead_and_grid(order, lead_cols, lead_rows, &[]);
    }
    let grid: Vec<&[(u16, u16)]> = mates.chunks(grid_cols).collect();
    let borders = |n: usize| n as u16 - 1;
    let heights: Vec<u16> = grid
        .iter()
        .map(|row| row.iter().map(|&(_, rows)| rows).min().unwrap_or(0))
        .collect();
    let rows = lead_rows.min(heights.iter().sum::<u16>() + borders(grid.len()));
    let heights = fit(heights, rows.checked_sub(borders(grid.len()))?)?;
    let width = grid
        .iter()
        .map(|row| row.iter().map(|&(cols, _)| cols).sum::<u16>() + borders(row.len()))
        .min()?;
    let grid = heights
        .into_iter()
        .zip(&grid)
        .map(|(height, row)| {
            let widths = row.iter().map(|&(cols, _)| cols).collect();
            Some((height, fit(widths, width.checked_sub(borders(row.len()))?)?))
        })
        .collect::<Option<Vec<_>>>()?;
    tmux::lead_and_grid(order, lead_cols, rows, &grid)
}
