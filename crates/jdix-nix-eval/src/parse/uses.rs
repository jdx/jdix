//! Where the user's own flake uses a name, for an error about one that isn't there. The
//! innermost binding of such an error is often in nixpkgs, which only got the value.
use super::{Name, Position};
use crate::bundle::Origin;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// The address of text in the syntax tree, which stays in place as long as the tree, and
/// where the expression starts.
pub(super) type Recorded = Vec<(usize, Position)>;

/// More than a flake has that people write, and a few MiB. A larger one only gets less
/// exact errors. nixpkgs reaches this where it is the flake itself, as in
/// `jdix build nixpkgs#hello`.
const MAX_USES: usize = 1 << 16;

#[derive(Default)]
pub(crate) struct Uses {
    /// Set by the root's `flake.nix`. A tool selected from the files of nixpkgs doesn't
    /// read that, and needs none of this.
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
        let full = self.places.borrow().len() >= MAX_USES;
        (self.flake.get() && !full).then(Vec::new)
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

#[test]
fn records_nothing_more_once_it_is_full() {
    use super::position::File;

    let uses = Uses::default();
    let file = std::rc::Rc::new(File {
        name: "flake.nix".into(),
        issued: None,
    });
    let at = |line| Position {
        file: file.clone(),
        line,
        column: 1,
    };
    let recorded = || uses.record(&Origin::root());
    assert!(recorded().is_some());
    uses.keep(Some((1..MAX_USES).map(|place| (place, at(1))).collect()));
    assert!(recorded().is_some());
    uses.keep(Some(vec![(MAX_USES, at(2)), (MAX_USES + 1, at(3))]));
    assert!(recorded().is_none());
    assert_eq!(uses.position(MAX_USES).map(|at| at.line), Some(2));
    assert!(uses.position(MAX_USES + 1).is_none());
}
