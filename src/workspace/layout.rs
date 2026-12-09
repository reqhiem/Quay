use gpui_kit::Axis;

use super::PaneId;

/// A split's id is the id of the pane that created it,
/// so ids never repeat and key the resizable group's state.
#[derive(Clone, Debug)]
pub(super) enum Layout {
    Pane(PaneId),
    Split {
        id: PaneId,
        axis: Axis,
        a: Box<Layout>,
        b: Box<Layout>,
    },
}

impl Layout {
    pub(super) fn split(&mut self, target: PaneId, new: PaneId, axis: Axis) {
        match self {
            Layout::Pane(id) if *id == target => {
                *self = Layout::Split {
                    id: new,
                    axis,
                    a: Box::new(Layout::Pane(target)),
                    b: Box::new(Layout::Pane(new)),
                }
            }
            Layout::Pane(_) => {}
            Layout::Split { a, b, .. } => {
                a.split(target, new, axis);
                b.split(target, new, axis);
            }
        }
    }

    pub(super) fn remove(self, target: PaneId) -> Option<Layout> {
        match self {
            Layout::Pane(id) if id == target => None,
            Layout::Split { id, axis, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Layout::Split {
                    id,
                    axis,
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (a, b) => a.or(b),
            },
            pane => Some(pane),
        }
    }

    /// Pane ids in visual order.
    pub(super) fn panes(&self) -> Vec<PaneId> {
        match self {
            Layout::Pane(id) => vec![*id],
            Layout::Split { a, b, .. } => [a.panes(), b.panes()].concat(),
        }
    }

    pub(super) fn splits(&self) -> Vec<PaneId> {
        match self {
            Layout::Pane(_) => Vec::new(),
            Layout::Split { id, a, b, .. } => [vec![*id], a.splits(), b.splits()].concat(),
        }
    }

    /// The same panes split the same ways, whatever the splits' ids.
    pub(super) fn same_shape(&self, other: &Layout) -> bool {
        match (self, other) {
            (Layout::Pane(id), Layout::Pane(other)) => id == other,
            (
                Layout::Split { axis, a, b, .. },
                Layout::Split {
                    axis: other,
                    a: c,
                    b: d,
                    ..
                },
            ) => axis == other && a.same_shape(c) && b.same_shape(d),
            _ => false,
        }
    }
}

/// How Quay first lays out a team: `lead` in a column on the left, its `mates` in a grid of
/// equal rows on the right, and the ratio each split starts at. A split's id is the first pane
/// of its second half, so no two share one.
pub(super) fn team(lead: PaneId, mates: &[PaneId]) -> (Layout, Vec<(PaneId, f32)>) {
    let mut ratios = Vec::new();
    let Some(&first) = mates.first() else {
        return (Layout::Pane(lead), ratios);
    };
    let cols = (1..=mates.len())
        .find(|c| c * c >= mates.len())
        .unwrap_or(1);
    let rows = mates
        .chunks(cols)
        .map(|row| {
            line(
                Axis::Horizontal,
                row.iter().map(|id| Layout::Pane(*id)),
                &mut ratios,
            )
        })
        .collect::<Vec<_>>();
    let grid = line(Axis::Vertical, rows, &mut ratios);
    ratios.push((first, 0.4));
    let layout = Layout::Split {
        id: first,
        axis: Axis::Horizontal,
        a: Box::new(Layout::Pane(lead)),
        b: Box::new(grid),
    };
    (layout, ratios)
}

/// `parts` in equal shares along `axis`.
fn line(
    axis: Axis,
    parts: impl IntoIterator<Item = Layout>,
    ratios: &mut Vec<(PaneId, f32)>,
) -> Layout {
    let mut parts: Vec<Layout> = parts.into_iter().collect();
    let first = parts.remove(0);
    let Some(id) = parts.first().map(|b| b.panes()[0]) else {
        return first;
    };
    ratios.push((id, 1. / (parts.len() + 1) as f32));
    Layout::Split {
        id,
        axis,
        a: Box::new(first),
        b: Box::new(line(axis, parts, ratios)),
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::{Layout, team};
    use gpui_kit::Axis;

    fn shape(layout: &Layout) -> String {
        match layout {
            Layout::Pane(id) => id.to_string(),
            Layout::Split { axis, a, b, .. } => {
                let sep = if *axis == Axis::Horizontal { '|' } else { '/' };
                format!("({}{sep}{})", shape(a), shape(b))
            }
        }
    }

    #[test]
    fn team_should_put_the_lead_left_and_teammates_in_rows() {
        let shapes = [1, 2, 3, 4, 5].map(|n| shape(&team(0, &(1..=n).collect::<Vec<_>>()).0));
        assert_eq!(
            shapes,
            [
                "(0|1)",
                "(0|(1|2))",
                "(0|((1|2)/3))",
                "(0|((1|2)/(3|4)))",
                "(0|((1|(2|3))/(4|5)))",
            ]
        );
    }

    #[test]
    fn team_should_give_each_split_its_own_id_and_equal_shares() {
        let (layout, mut ratios) = team(0, &[1, 2, 3, 4, 5]);
        ratios.sort_by_key(|(id, _)| *id);
        assert_eq!(
            ratios,
            [(1, 0.4), (2, 1. / 3.), (3, 0.5), (4, 0.5), (5, 0.5)]
        );
        assert_eq!(layout.panes(), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn same_shape_should_ignore_split_ids_only() {
        let (planned, _) = team(0, &[1, 2]);
        let mut split = Layout::Pane(0);
        split.split(0, 1, Axis::Horizontal);
        split.split(1, 2, Axis::Horizontal);
        assert!(planned.same_shape(&split));
        split.split(2, 3, Axis::Vertical);
        assert!(!planned.same_shape(&split));
    }

    #[test]
    pub(super) fn split_then_close_collapses() {
        let mut layout = Layout::Pane(0);
        layout.split(0, 1, Axis::Horizontal);
        layout.split(1, 2, Axis::Vertical);
        assert_eq!(layout.panes(), [0, 1, 2]);

        let layout = layout.remove(1).unwrap();
        assert_eq!(layout.panes(), [0, 2]);
        assert!(matches!(&layout, Layout::Split { b, .. } if matches!(**b, Layout::Pane(2))));

        let layout = layout.remove(0).unwrap();
        assert!(matches!(layout, Layout::Pane(2)));
        assert!(layout.remove(2).is_none());
    }

    #[test]
    fn split_should_keep_the_pane_the_tab_opened_with_first() {
        let mut layout = Layout::Pane(0);
        layout.split(0, 1, Axis::Horizontal);
        layout.split(1, 2, Axis::Vertical);
        layout.split(0, 3, Axis::Vertical);
        assert_eq!(layout.panes().first(), Some(&0));
        let layout = layout.remove(0).unwrap();
        assert_eq!(layout.panes().first(), Some(&3));
    }
}
