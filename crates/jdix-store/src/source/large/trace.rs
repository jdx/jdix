//! Record which parts of a source tree a reader observed.
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

/// The archive paths a traced [super::LargeSource] has observed. Attach one
/// with [super::LargeSource::traced]. Every lookup, listing and subtree copy
/// through that index is recorded, including lookups of missing paths.
///
/// Identity accessors ([super::LargeSource::nar_hash] and the store path
/// helpers) are not recorded, because evaluators compute them for every
/// tree before reading anything. A reader that exposes the identity calls
/// [super::LargeSource::record_identity], and one that exposes metadata
/// supplied with the archive calls [super::LargeSource::record_metadata].
/// Indices derived from a traced one,
/// such as directory copies and filtered views, are not traced: creating
/// them records the bytes they can expose.
#[derive(Debug, Default)]
pub struct SourceTrace(Mutex<SourceReads>, Mutex<Option<String>>);

/// A snapshot of the reads recorded in a [SourceTrace]. Paths are canonical
/// archive paths as raw bytes, never host paths. The empty path is the root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceReads {
    /// Paths whose node was looked up: whether it exists, its type and,
    /// for a regular file or symlink, its contents or target.
    pub entries: BTreeSet<Vec<u8>>,
    /// Directories whose immediate children were listed by name and type.
    pub listings: BTreeSet<Vec<u8>>,
    /// Paths whose complete subtree was observed, such as a copy or hash.
    pub subtrees: BTreeSet<Vec<u8>>,
    /// Whether the identity of the whole archive was exposed, such as its
    /// store path or hash. That depends on every node.
    pub identity: bool,
    /// Whether caller-supplied metadata about the archive was exposed, such
    /// as a Git revision, or only whether it has some, as with `self ? rev`.
    /// The archive's bytes do not determine it.
    pub metadata: bool,
}

impl SourceTrace {
    /// An empty trace.
    pub fn new() -> Self {
        Self::default()
    }

    /// The reads recorded so far.
    pub fn reads(&self) -> SourceReads {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The path that [super::LargeSource::record_missing] noted last.
    pub fn missing(&self) -> Option<String> {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn miss(&self, path: &str) {
        *self.1.lock().unwrap_or_else(PoisonError::into_inner) = Some(path.to_owned());
    }

    fn with(&self, f: impl FnOnce(&mut SourceReads)) {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(super) fn entry(&self, path: &[u8]) {
        self.with(|reads| {
            if !reads.entries.contains(path) {
                reads.entries.insert(path.to_vec());
            }
        });
    }

    pub(super) fn listing(&self, path: &[u8]) {
        self.with(|reads| {
            if !reads.listings.contains(path) {
                reads.listings.insert(path.to_vec());
            }
        });
    }

    pub(super) fn subtree(&self, path: &[u8]) {
        self.with(|reads| {
            if !reads.subtrees.contains(path) {
                reads.subtrees.insert(path.to_vec());
            }
        });
    }

    pub(super) fn identity(&self) {
        self.with(|reads| reads.identity = true);
    }

    pub(super) fn metadata(&self) {
        self.with(|reads| reads.metadata = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{LargeSource, nar_from_files, nar_hash};

    fn paths(set: &BTreeSet<Vec<u8>>) -> Vec<&str> {
        set.iter()
            .map(|path| std::str::from_utf8(path).unwrap())
            .collect()
    }

    #[test]
    fn records_lookups_listings_and_copies_through_the_traced_index_only() {
        let nar = nar_from_files([
            ("a/b.nix", b"b".as_slice(), false),
            ("a/c.txt", b"c".as_slice(), false),
            ("d/e", b"e".as_slice(), true),
        ])
        .unwrap();
        let hash = nar_hash(&nar);
        let trace = SourceTrace::new();
        let untraced = LargeSource::verify(&nar, &hash).unwrap();
        let source = LargeSource::verify(&nar, &hash).unwrap().traced(&trace);
        untraced.file("a/b.nix").unwrap();
        assert_eq!(trace.reads(), SourceReads::default());

        source.file("a/b.nix").unwrap();
        assert!(source.file("missing").is_err());
        source.read_dir("d").unwrap().for_each(drop);
        source.copied_path("d").unwrap();
        // The identity accessors are left to the reader.
        source.nar_hash();
        source.source_path().unwrap();
        let reads = trace.reads();
        assert_eq!(paths(&reads.entries), ["a", "a/b.nix", "d", "missing"]);
        assert_eq!(paths(&reads.listings), ["d"]);
        assert_eq!(paths(&reads.subtrees), ["d"]);
        assert!(!reads.identity && !reads.metadata);

        // A filtered copy records the listings it walked and the leaves it kept.
        let trace = SourceTrace::new();
        let source = LargeSource::verify(&nar, &hash).unwrap().traced(&trace);
        source
            .filtered_path("a", "a", |path, _, _| Ok(path != b"a/c.txt"))
            .unwrap();
        let reads = trace.reads();
        assert_eq!(paths(&reads.entries), ["a", "a/b.nix"]);
        assert_eq!(paths(&reads.listings), ["a"]);
        assert!(reads.subtrees.is_empty());

        // Copying or listing the whole archive observes every node.
        let trace = SourceTrace::new();
        let source = LargeSource::verify(&nar, &hash).unwrap().traced(&trace);
        source.copied_path("").unwrap();
        source.entries().for_each(drop);
        source.record_identity();
        source.record_metadata();
        let reads = trace.reads();
        assert_eq!(paths(&reads.subtrees), [""]);
        assert!(reads.identity && reads.metadata);
        // Copies made from a traced index do not record later reads.
        let mut budget = 1 << 20;
        let copy = source
            .copied_directory_metered("a", &mut budget, |_| Ok(()))
            .unwrap()
            .unwrap();
        let before = trace.reads();
        copy.file("c.txt").unwrap();
        assert!(!copy.is_traced());
        assert_eq!(trace.reads(), before);
    }
}
