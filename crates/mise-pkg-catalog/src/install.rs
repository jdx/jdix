use crate::{Result, digest};
use mise_pkg_index::{InstallRecord, Resolution};
use mise_pkg_store::Client;
use std::{collections::BTreeMap, io, path::Path};

pub(crate) fn record(
    cache: &Path,
    compare: Option<&Path>,
    resolution: Resolution,
) -> Result<InstallRecord> {
    // Client::resolve visits the exact requested root first. Hash the same
    // bounded bytes it verifies, including unsigned transport fields and LF.
    let mut root_hash = None;
    let closure = Client::default().resolve(&resolution.store_path, |key| {
        let bytes = crate::read(&cache.join(key), 64 * 1024)?;
        if let Some(other) = compare
            && crate::read(&other.join(key), 64 * 1024)? != bytes
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "serving cache metadata differs from staging",
            ));
        }
        root_hash.get_or_insert_with(|| digest(&bytes));
        Ok(io::Cursor::new(bytes))
    })?;
    let max_prefix_bytes = prefix_limit(closure.iter().map(|object| object.store_path.len()))?;
    Ok(InstallRecord {
        resolution,
        narinfo_sha256: root_hash.ok_or("missing root narinfo")?,
        max_prefix_bytes,
    })
}

// Relocation transform 2 assigns compact base32 aliases per path width.
// Reserve a slash and enough digits for the highest zero-based rank.
fn prefix_limit(lengths: impl Iterator<Item = usize>) -> Result<usize> {
    let mut counts = BTreeMap::<usize, usize>::new();
    for width in lengths {
        *counts.entry(width).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(width, count)| {
            let digits = (count - 1).max(1).ilog(32) as usize + 1;
            width - 1 - digits
        })
        .min()
        .ok_or_else(|| "empty closure".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_width_aliases_share_capacity() {
        for (count, expected) in [(1, 50), (32, 50), (33, 49), (1024, 49), (1025, 48)] {
            assert_eq!(
                prefix_limit(std::iter::repeat_n(52, count)).unwrap(),
                expected
            );
        }
        assert_eq!(
            prefix_limit(std::iter::repeat_n(53, 33).chain([52])).unwrap(),
            50
        );
    }
}
