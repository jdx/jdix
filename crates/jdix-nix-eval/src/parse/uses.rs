//! Where the user's own flake uses a name, for an error about one that isn't there. The
//! innermost binding of such an error is often in nixpkgs, which only got the value.
use super::{Name, Position};
use crate::bundle::Origin;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// The address of text in the syntax tree, which stays in place as long as the tree, and
/// where the expression starts.
pub(super) type Recorded = Vec<(usize, Position)>;

/// More than a flake has that people write. A large one only gets less exact errors.
const MAX_USES: usize = 1 << 16;

#[derive(Default)]
pub(crate) struct Uses {
    /// Set by the root's `flake.nix`. nixpkgs is the root when a tool is selected from it,
    /// and none of its many files needs this.
    flake: Cell<bool>,
    places: RefCell<HashMap<usize, Position>>,
}

impl Uses {
    /// A new list if the file at `origin` is the user's own.
    pub(super) fn record(&self, origin: &Origin) -> Option<Recorded> {
        let path = origin.root_path()?;
        if path == "flake.nix" || path.ends_with("/flake.nix") {
            self.flake.set(true);
        }
        self.flake.get().then(Vec::new)
    }

    pub(super) fn keep(&self, uses: Option<Recorded>) {
        let mut places = self.places.borrow_mut();
        let room = MAX_USES.saturating_sub(places.len());
        places.extend(uses.into_iter().flatten().take(room));
    }

    pub(crate) fn position(&self, place: usize) -> Option<Position> {
        self.places.borrow().get(&place).cloned()
    }
}

pub(crate) fn variable(name: &str) -> usize {
    name.as_ptr() as usize
}

pub(crate) fn selection(path: &[Name]) -> usize {
    path.as_ptr() as usize
}
