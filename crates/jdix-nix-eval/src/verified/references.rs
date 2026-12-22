//! The references of an imported output, and which of them a file mentions.
use crate::{Error, Result};
use jdix_store::identity::hash_part;
use std::collections::BTreeSet;

const STORE: &str = "/nix/store/";
const HASH: usize = 32;

/// Which bytes can be part of a store path hash.
const NIX32: [bool; 256] = {
    let digits = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut table = [false; 256];
    let mut i = 0;
    while i < digits.len() {
        table[digits[i] as usize] = true;
        i += 1;
    }
    table
};

/// What the caller said about an output's references.
#[derive(Default)]
pub(crate) enum References {
    /// Nothing. A context for text with store paths would be a guess.
    #[default]
    Unknown,
    /// Checked store paths, sorted. They differ first in their hash part, so
    /// they are also sorted by it.
    Known(Vec<String>),
}

impl References {
    pub(super) fn new<R: AsRef<str>>(paths: impl IntoIterator<Item = R>) -> Result<Self> {
        let mut known = Vec::new();
        for path in paths {
            let path = path.as_ref();
            if hash_part(path).is_none() {
                return Err(Error::InvalidPackage(
                    "invalid reference of an import from derivation output",
                ));
            }
            known.push(path.to_owned());
        }
        known.sort_unstable();
        known.dedup();
        Ok(Self::Known(known))
    }

    /// The references whose hash part occurs anywhere in `text`, whatever
    /// surrounds it, in path order. Passes over the text once, and looks up
    /// only runs of 32 characters that could be a hash.
    pub(crate) fn mentioned(
        &self,
        text: &str,
        mut charge: impl FnMut(usize) -> Result<()>,
    ) -> Result<Vec<&str>> {
        let known = match self {
            Self::Unknown => {
                charge(text.len())?;
                return match names_store_path(text) {
                    true => Err(Error::Unsupported(
                        "readFile of a store path without the output's references",
                    )),
                    false => Ok(Vec::new()),
                };
            }
            Self::Known(known) if known.is_empty() => return Ok(Vec::new()),
            Self::Known(known) => known,
        };
        charge(text.len())?;
        let bytes = text.as_bytes();
        // One full comparison, and a step for each level of the search.
        let lookup = HASH + known.len().ilog2() as usize;
        let mut found = BTreeSet::new();
        let mut run = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            run = if NIX32[usize::from(byte)] { run + 1 } else { 0 };
            if run < HASH {
                continue;
            }
            charge(lookup)?;
            let hash = &bytes[i + 1 - HASH..=i];
            let first = known.partition_point(|path| hash_of(path) < hash);
            for (index, path) in known.iter().enumerate().skip(first) {
                if hash_of(path) != hash {
                    break;
                }
                charge(lookup)?;
                found.insert(index);
            }
        }
        Ok(found.into_iter().map(|i| known[i].as_str()).collect())
    }
}

// Only for paths that `References::new` checked.
fn hash_of(path: &str) -> &[u8] {
    &path.as_bytes()[STORE.len()..STORE.len() + HASH]
}

fn names_store_path(text: &str) -> bool {
    text.match_indices(STORE).any(|(start, _)| {
        let rest = &text.as_bytes()[start + STORE.len()..];
        rest.get(HASH) == Some(&b'-') && rest[..HASH].iter().all(|&b| NIX32[usize::from(b)])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEP: &str = "/nix/store/4ziy7flad8ykpi4gdf84ariarl9lp4hq-dep";

    #[test]
    fn work_is_charged_before_it_is_done_and_grows_with_the_text() {
        let references = References::new([DEP]).unwrap();
        let cost = |text: &str| {
            let mut total = 0;
            references
                .mentioned(text, |cost| {
                    total += cost;
                    Ok(())
                })
                .unwrap();
            total
        };
        // Prose costs its length. Only a possible hash costs a lookup.
        assert_eq!(cost(&"some text ".repeat(100)), 1000);
        assert_eq!(cost(&"0".repeat(31)), 31);
        assert_eq!(cost(&"0".repeat(1031)), 1031 + 1000 * HASH);
        // Each step can stop the scan.
        for limit in 0..3 {
            let mut left = limit;
            let result = references.mentioned(DEP, |_| {
                left = usize::checked_sub(left, 1).ok_or(Error::Limit)?;
                Ok(())
            });
            assert_eq!(result, Err(Error::Limit));
        }
        // An output without references needs no scan at all.
        let none = References::new::<&str>([]).unwrap();
        assert_eq!(none.mentioned(DEP, |_| Err(Error::Limit)), Ok(vec![]));
    }

    #[test]
    fn references_that_share_a_hash_all_count() {
        let other = format!("{DEP}-2");
        let references = References::new([other.as_str(), DEP, DEP]).unwrap();
        assert_eq!(
            references.mentioned(DEP, |_| Ok(())),
            Ok(vec![DEP, other.as_str()])
        );
    }
}
