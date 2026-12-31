//! Fields that Nix might omit.
//!
//! jdix cannot always tell whether Nix would give a set a certain field. The
//! set then has the field with a value that cannot be read. No result may
//! depend on whether the field exists, so every operation on sets does one
//! of the following:
//!
//! - One that finds a field by its name uses `lookup`, which refuses such a
//!   field and finds all others.
//! - One that makes a set keeps the same thunk under the same name in its
//!   result. Removing or replacing the field settles the question.
//! - One that needs all the names or their number calls `all_certain`, or
//!   compares sizes with `same_size`. One that forces every value uses
//!   `observed`. It fails without a check, since the thunk does.
//!
//! The thunk therefore only ever has a name from `MAYBE_ABSENT_FIELDS`, and
//! a set can be checked without visiting its other fields.
//!
//! The same operations record whether code learned of a traced tree's Git
//! metadata, see `revision`.

use crate::eval::{Eval, FieldName, Fields, Id, MAYBE_ABSENT, MAYBE_ABSENT_FIELDS, Thunk};
use crate::{Error, Result};

const REFUSED: Error = Error::Unsupported(MAYBE_ABSENT);

impl<'a> Eval<'a> {
    pub(in crate::eval) fn is_optional(&self, id: Id) -> bool {
        self.optional_fields
            && matches!(self.heap[id], Thunk::Unsupported(feature) if feature == MAYBE_ABSENT)
    }

    /// Refuse to reveal whether this field exists when Nix might omit it.
    pub(in crate::eval) fn certain(&self, id: Id) -> Result<()> {
        if self.is_optional(id) {
            return Err(REFUSED);
        }
        Ok(())
    }

    /// Refuse to reveal the names or the number of a set's fields when Nix
    /// might omit one of them. Otherwise give all fields.
    pub(in crate::eval) fn all_certain<'f>(
        &mut self,
        fields: &'f Fields<'a>,
    ) -> Result<impl Iterator<Item = &'f (FieldName<'a>, Id)> + use<'a, 'f>> {
        let all = self.observed(fields)?;
        if self.optional_count(fields)? > 0 {
            return Err(REFUSED);
        }
        Ok(all)
    }

    /// How many of a set's fields Nix might omit.
    pub(in crate::eval) fn optional_count(&mut self, fields: &Fields<'a>) -> Result<usize> {
        let mut count = 0;
        if self.optional_fields {
            for name in MAYBE_ABSENT_FIELDS {
                if let Some(id) = self.find(fields, name)? {
                    count += usize::from(self.is_optional(id));
                }
            }
        }
        Ok(count)
    }

    /// Whether two sets have equally many fields. This is known to be false
    /// if it is false whichever fields Nix omits.
    pub(in crate::eval) fn same_size(&mut self, a: &Fields<'a>, b: &Fields<'a>) -> Result<bool> {
        self.observe_names(a)?;
        self.observe_names(b)?;
        let fewest_a = a.len() - self.optional_count(a)?;
        let fewest_b = b.len() - self.optional_count(b)?;
        if a.len() < fewest_b || b.len() < fewest_a {
            return Ok(false);
        }
        if fewest_a < a.len() || fewest_b < b.len() {
            return Err(REFUSED);
        }
        Ok(true)
    }
}
