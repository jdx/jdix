//! What a traced tree's Git metadata shows without being read.
//!
//! `self` has `rev` only if the tree has no changes, and `dirtyRev` only if
//! it has some. A tree without a commit has neither. Forcing such a field is
//! recorded by its own thunk (`Thunk::Observed`), but code also learns from
//! whether one exists. Every operation on sets that shows this either finds
//! the field by its name with `lookup`, or goes through all of them. Both
//! record it here, as the metadata of the tree. This holds even for one that
//! forces every field, such as `toJSON`: the fields that are there may be
//! only those that every tree has.
//!
//! `Fields` therefore has no plain iterator. `observed` goes through the
//! fields and records it, and so does `all_certain`. `iter_unobserved` is for
//! the few places that need no record, each of which says why. Matching on
//! `Fields::Flat` for its vector avoids this, so only do it where
//! `iter_unobserved` would be right.
//!
//! A set is known to have come from a traced tree by its `narHash`, which
//! every tree has. An operation that keeps this thunk under its name leaves
//! the question open for the next one. One that drops or replaces it records
//! the metadata at once, since its result can still lack a field.

use crate::Result;
use crate::bundle::TreeId;
use crate::eval::{Eval, FieldName, Fields, Id};

const WITNESS: &str = "narHash";

/// Whether a tree has a field of this name or not depends on its metadata.
fn is_metadata(name: &[u8]) -> bool {
    matches!(
        name,
        b"rev"
            | b"shortRev"
            | b"dirtyRev"
            | b"dirtyShortRev"
            | b"revCount"
            | b"lastModified"
            | b"lastModifiedDate"
            | b"submodules"
    )
}

impl<'a> Eval<'a> {
    /// Record that code learned whether a set has the field `name`.
    #[inline]
    pub(in crate::eval) fn observe_name(&mut self, fields: &Fields<'a>, name: &[u8]) -> Result<()> {
        if !self.traced_hashes.is_empty() && is_metadata(name) {
            return self.observe_names(fields);
        }
        Ok(())
    }

    /// All fields of a set, for code that learns which ones there are.
    pub(in crate::eval) fn observed<'f>(
        &mut self,
        fields: &'f Fields<'a>,
    ) -> Result<impl Iterator<Item = &'f (FieldName<'a>, Id)> + use<'a, 'f>> {
        self.observe_names(fields)?;
        Ok(fields.iter_unobserved())
    }

    /// Record that code learned the names or the number of a set's fields,
    /// or that a set made from it no longer tells where it came from.
    pub(in crate::eval) fn observe_names(&mut self, fields: &Fields<'a>) -> Result<()> {
        if let Some(id) = self.witness(fields)? {
            self.observe_tree(id)?;
        }
        Ok(())
    }

    /// Record the metadata of `left` if `left // right` loses its witness.
    /// Another witness of the same tree, as of a flake in it, does as well.
    pub(in crate::eval) fn observe_update(
        &mut self,
        left: &Fields<'a>,
        right: &Fields<'a>,
    ) -> Result<()> {
        if !self.traced_hashes.is_empty()
            && let Some(new) = self.find(right, WITNESS)?
            && let Some(old) = self.witness(left)?
            && self.witnessed(new) != self.witnessed(old)
        {
            self.observe_tree(old)?;
        }
        Ok(())
    }

    fn witnessed(&self, id: Id) -> Option<TreeId> {
        let mut hashes = self.traced_hashes.iter();
        hashes.find(|(hash, _)| *hash == id).map(|(_, tree)| *tree)
    }

    fn witness(&mut self, fields: &Fields<'a>) -> Result<Option<Id>> {
        if self.traced_hashes.is_empty() {
            return Ok(None);
        }
        let id = self.find(fields, WITNESS)?;
        Ok(id.filter(|id| self.witnessed(*id).is_some()))
    }

    fn observe_tree(&mut self, witness: Id) -> Result<()> {
        #[cfg(feature = "verified-sources")]
        if let Some(tree) = self.witnessed(witness) {
            self.archive_unobserved(tree)?.0.record_metadata();
        }
        #[cfg(not(feature = "verified-sources"))]
        let _ = witness;
        Ok(())
    }
}
