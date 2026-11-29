/// Back/forward through the tabs that have been active, like a browser's history.
const CAP: usize = 50;

#[derive(Debug)]
pub struct History<T> {
    places: Vec<T>,
    /// Index of the current place; the active tab is always `places[at]`.
    at: usize,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            places: Vec::new(),
            at: 0,
        }
    }
}

impl<T: Copy + PartialEq> History<T> {
    /// `place` became active. Where history already points (what going back or forward
    /// itself causes) records nothing; anywhere else drops the forward entries.
    pub fn visit(&mut self, place: T) {
        if self.places.get(self.at) == Some(&place) {
            return;
        }
        self.places.truncate((self.at + 1).min(self.places.len()));
        self.places.push(place);
        if self.places.len() > CAP {
            self.places.remove(0);
        }
        self.at = self.places.len() - 1;
    }

    pub fn back(&mut self) -> Option<T> {
        self.at = self.at.checked_sub(1)?;
        Some(self.places[self.at])
    }

    pub fn forward(&mut self) -> Option<T> {
        let at = self.at + 1;
        let place = *self.places.get(at)?;
        self.at = at;
        Some(place)
    }

    pub fn can_go_back(&self) -> bool {
        self.at > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.at + 1 < self.places.len()
    }

    /// `place` was closed: drop it, and merge the neighbours it leaves equal so Back
    /// never lands on the place you are already on.
    pub fn remove(&mut self, place: T) {
        let mut kept: Vec<T> = Vec::with_capacity(self.places.len());
        let mut at = 0;
        for (i, &p) in self.places.iter().enumerate() {
            if p != place && kept.last() != Some(&p) {
                kept.push(p);
            }
            // The current place falls back to the nearest kept one before it.
            if i <= self.at && !kept.is_empty() {
                at = kept.len() - 1;
            }
        }
        self.places = kept;
        self.at = at;
    }
}

#[cfg(test)]
mod tests {
    use super::{CAP, History};

    fn visited(places: &[u32]) -> History<u32> {
        let mut h = History::default();
        places.iter().for_each(|&p| h.visit(p));
        h
    }

    #[test]
    fn back_and_forward_roundtrip_without_recording() {
        let mut h = visited(&[1, 2, 3]);
        assert_eq!(h.back(), Some(2));
        h.visit(2); // what navigating does: no new entry
        assert_eq!(h.back(), Some(1));
        assert_eq!(h.back(), None);
        assert!(!h.can_go_back() && h.can_go_forward());
        assert_eq!(h.forward(), Some(2));
        assert_eq!(h.forward(), Some(3));
        assert_eq!(h.forward(), None);
        assert!(!h.can_go_forward());
    }

    #[test]
    fn dedupes_consecutive_and_new_visit_drops_forward() {
        let mut h = visited(&[1, 1, 2]);
        assert_eq!(h.back(), Some(1));
        assert_eq!(h.back(), None);
        h.forward();
        h.back();
        h.visit(3);
        assert!(!h.can_go_forward());
        assert_eq!(h.back(), Some(1));
    }

    #[test]
    fn closing_drops_the_tab_and_back_never_lands_on_current() {
        // A, B, A, then close B: [A, A] must merge so Back has nowhere to go.
        let mut h = visited(&[1, 2, 1]);
        h.remove(2);
        assert!(!h.can_go_back() && !h.can_go_forward());

        // Closing the current tab falls back to the previous entry.
        let mut h = visited(&[1, 2, 3]);
        h.remove(3);
        assert!(!h.can_go_forward());
        assert_eq!(h.back(), Some(1)); // current fell back to 2
    }

    #[test]
    fn closing_a_forward_tab_keeps_position() {
        let mut h = visited(&[1, 2, 3, 4]);
        h.back();
        h.back(); // at 2
        h.remove(3);
        assert_eq!(h.forward(), Some(4));
        assert_eq!(h.back(), Some(2));
        assert_eq!(h.back(), Some(1));
    }

    #[test]
    fn bounded() {
        let mut h = History::default();
        for p in 0..(CAP as u32 * 3) {
            h.visit(p);
        }
        let mut steps = 0;
        while h.back().is_some() {
            steps += 1;
        }
        assert_eq!(steps, CAP - 1);
    }
}
