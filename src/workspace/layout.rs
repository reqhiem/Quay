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
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::Layout;
    use gpui_kit::Axis;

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
