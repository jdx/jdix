use super::{Eval, FieldName, Id, Rc};
use crate::Result;
use std::ops::{Index, Range};

type Pair<'a> = (FieldName<'a>, Id);

/// Sorted, immutable fields. Sparse updates share ranges of flat sets.
/// Ranges never reference other ranges, even after repeated updates.
pub(super) enum Fields<'a> {
    Flat(Vec<Pair<'a>>),
    Spans { parts: Box<[Part<'a>]> },
}

// Logical positions start..end correspond to the same number of entries
// in owner, beginning at offset. Together the parts cover 0..len exactly.
pub(super) struct Part<'a> {
    owner: Rc<Fields<'a>>,
    start: usize,
    end: usize,
    offset: usize,
}

impl<'a> Fields<'a> {
    pub(super) fn get(&self, index: usize) -> Option<&Pair<'a>> {
        match self {
            Self::Flat(v) => v.get(index),
            _ => (index < self.len()).then(|| &self[index]),
        }
    }

    // append copies slices of the original backing vector, including when
    // updating an already segmented set. No range ever points to another.
    fn underlying(&self) -> &[Pair<'a>] {
        let Self::Flat(v) = self else { unreachable!() };
        v
    }
    // Use the same logical indices as a flat array, including when searching
    // a suffix during a merge. This keeps comparison charges identical.
    pub(super) fn index_from(
        &self,
        eval: &mut Eval<'a>,
        start: usize,
        name: impl AsRef<[u8]>,
    ) -> Result<(usize, bool)> {
        let name = name.as_ref();
        match self {
            Self::Flat(v) => eval.key_index(start, v.len(), name, |i| v[i].0.as_ref()),
            Self::Spans { .. } => eval.key_index(start, self.len(), name, |i| self[i].0.as_ref()),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Flat(v) => v.len(),
            Self::Spans { parts, .. } => parts.last().map_or(0, |p| p.end),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every field, without a record that code learned which ones there are.
    /// Evaluation uses `Eval::observed` or `Eval::all_certain` instead. Use
    /// this only where the names don't reach a result, or where they are
    /// recorded in another way, and say which at the call.
    pub(super) fn iter_unobserved(&self) -> impl Iterator<Item = &Pair<'a>> {
        let (first, tail) = match self {
            Self::Flat(f) => (f.as_slice(), &[][..]),
            Self::Spans { parts, .. } => (&[][..], parts.as_ref()),
        };
        let mut rows = first.iter();
        let mut parts = tail.iter();
        std::iter::from_fn(move || {
            if let Some(row) = rows.next() {
                return Some(row);
            }
            let p = parts.next()?;
            rows = p.owner.underlying()[p.offset..p.offset + (p.end - p.start)].iter();
            rows.next()
        })
    }

    fn append(self: &Rc<Self>, mut range: Range<usize>, out: &mut Vec<Part<'a>>) {
        if range.is_empty() {
            return;
        }
        let mut start = out.last().map_or(0, |p| p.end);
        match self.as_ref() {
            Self::Flat(_) => out.push(Part {
                owner: self.clone(),
                start,
                end: start + range.len(),
                offset: range.start,
            }),
            Self::Spans { parts, .. } => {
                let first = parts.partition_point(|p| p.end <= range.start);
                for p in &parts[first..] {
                    let len = range.end.min(p.end) - range.start;
                    out.push(Part {
                        owner: p.owner.clone(),
                        start,
                        end: start + len,
                        offset: p.offset + (range.start - p.start),
                    });
                    start += len;
                    range.start += len;
                    if range.is_empty() {
                        break;
                    }
                }
            }
        }
    }
}

impl<'a> Index<usize> for Fields<'a> {
    type Output = Pair<'a>;
    fn index(&self, index: usize) -> &Self::Output {
        match self {
            Self::Flat(v) => &v[index],
            Self::Spans { parts, .. } => {
                let p = &parts[parts.partition_point(|p| p.end <= index)];
                &p.owner.underlying()[p.offset + (index - p.start)]
            }
        }
    }
}

impl<'a> Default for Fields<'a> {
    fn default() -> Self {
        Self::Flat(Vec::new())
    }
}

impl<'a> FromIterator<Pair<'a>> for Fields<'a> {
    fn from_iter<T: IntoIterator<Item = Pair<'a>>>(iter: T) -> Self {
        Self::Flat(iter.into_iter().collect())
    }
}

impl<'a> From<Vec<Pair<'a>>> for Fields<'a> {
    fn from(v: Vec<Pair<'a>>) -> Self {
        Self::Flat(v)
    }
}

impl<'a> Eval<'a> {
    pub(super) fn sparse_update(
        &mut self,
        left: Rc<Fields<'a>>,
        right: Rc<Fields<'a>>,
    ) -> Result<Rc<Fields<'a>>> {
        let small_is_right = left.len() >= right.len();
        let (large, small) = if small_is_right {
            (left, right)
        } else {
            (right, left)
        };
        let existing = match large.as_ref() {
            Fields::Flat(_) => 1,
            Fields::Spans { parts } => parts.len(),
        };
        // Each incoming field can add itself and split at most one range. The
        // large set's own fields stay where they are, so they cost nothing.
        let most = existing + small.len() * 2;
        self.charge(most * size_of::<Part>())?;
        let mut parts = Vec::with_capacity(most);
        let mut start = 0;
        for (i, (key, _)) in small.iter_unobserved().enumerate() {
            let (index, found) = large.index_from(self, start, key)?;
            large.append(start..index, &mut parts);
            start = index;
            if !found || small_is_right {
                small.append(i..i + 1, &mut parts);
                start += usize::from(found);
            }
        }
        large.append(start..large.len(), &mut parts);
        // Once metadata exceeds a quarter of the equivalent flat vector,
        // compact it, which copies every field.
        let compact = parts.len() > large.len() / 8;
        let fields = Fields::Spans {
            parts: parts.into_boxed_slice(),
        };
        if compact {
            self.charge(fields.len() * size_of::<Pair>())?;
            let mut result = Vec::with_capacity(fields.len());
            result.extend(fields.iter_unobserved().cloned());
            return Ok(Rc::new(Fields::Flat(result)));
        }
        Ok(Rc::new(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{Expr, IdentifierOrder};

    fn fields(keys: impl IntoIterator<Item = usize>, offset: usize) -> Rc<Fields<'static>> {
        Rc::new(
            keys.into_iter()
                .map(|i| (format!("{i:05}").into(), offset + i))
                .collect(),
        )
    }

    #[test]
    fn sparse_updates_preserve_order_ids_and_lookup_charges() {
        let order = IdentifierOrder::default();
        let (mut eval, _) = Eval::new(&Expr::Int(0), &order, false, None).unwrap();
        let original = fields((0..8192).step_by(2), 0);
        let overlay = fields([0, 1, 2, 33, 8189, 8190, 8191, 8192], 10_000);
        for (left, right) in [(original.clone(), overlay.clone()), (overlay, original)] {
            let start = eval.budget;
            let result = eval.sparse_update(left.clone(), right.clone()).unwrap();
            let mid = eval.budget;
            let contiguous = eval
                .small_update(left.underlying(), right.underlying())
                .unwrap();
            // The same comparisons, plus a flat set's one range and two for
            // each of the eight incoming fields.
            let ranges = (1 + 2 * 8) * size_of::<Part>();
            assert_eq!(start - mid, mid - eval.budget + ranges);
            assert!(result.iter_unobserved().eq(contiguous.iter_unobserved()));
            let expected: std::collections::BTreeMap<_, _> = left
                .iter_unobserved()
                .chain(right.iter_unobserved())
                .cloned()
                .collect();
            let flat: Fields = expected.into_iter().collect();
            assert!(matches!(result.as_ref(), Fields::Spans { .. }));
            assert_eq!(result.len(), flat.len());
            assert!(result.iter_unobserved().eq(flat.iter_unobserved()));
            for i in 0..8194 {
                let key = format!("{i:05}");
                let start = eval.budget;
                let actual = eval.lookup(&result, &key).unwrap();
                let mid = eval.budget;
                assert_eq!(actual, eval.lookup(&flat, &key).unwrap());
                assert_eq!(start - mid, mid - eval.budget);
            }
        }
    }

    #[test]
    fn chained_overlays_share_only_flat_ranges() {
        let order = IdentifierOrder::default();
        let (mut eval, _) = Eval::new(&Expr::Int(0), &order, false, None).unwrap();
        let mut set = fields(0..4096, 0);
        let mut flattened = false;
        for i in 0..300 {
            let start = eval.budget;
            set = eval.sparse_update(set, fields([2 * i], 5000)).unwrap();
            let paid = start - eval.budget;
            match set.as_ref() {
                Fields::Flat(v) => {
                    assert!(paid >= size_of_val(v.as_slice()));
                    flattened = true;
                }
                Fields::Spans { parts } => {
                    assert!(parts.len() <= set.len() / 8);
                    assert!(paid >= size_of_val(parts.as_ref()));
                    assert!(
                        parts
                            .iter()
                            .all(|p| matches!(p.owner.as_ref(), Fields::Flat(_)))
                    );
                }
            }
        }
        assert!(flattened);
        assert_eq!(set.len(), 4096);
        for i in 0..4096 {
            assert_eq!(set[i].1, if i < 600 && i % 2 == 0 { 5000 + i } else { i });
        }
    }
}
