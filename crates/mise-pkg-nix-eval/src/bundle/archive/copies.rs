use super::{Archive, Archives, Bundle, Error, ErrorKind, Rc, Result, Storage, TreeId};
use std::cell::{Cell, OnceCell, RefCell};

impl<'a> Bundle<'a> {
    /// Resolve an issued copy only within its originating input. Identical
    /// root and dependency subtrees must retain separate module caches.
    pub(crate) fn copy_tree(&self, origin: TreeId, root: &str) -> Option<TreeId> {
        let archives = self.archive.as_ref()?;
        let source = archives.tree(origin).ok()?.source;
        archives
            .trees
            .iter()
            .map_while(OnceCell::get)
            .position(|entry| entry.source == source && entry.root == root)
            .map(TreeId)
    }

    /// Full root copies share their source and retain independent module caches.
    pub(crate) fn register_root_copy(&self, tree: TreeId, root: &str) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(tree)?;
        if !original.copied.get() {
            archives.mount(original.source, original.storage.clone(), root)?;
            original.copied.set(true);
        }
        Ok(())
    }

    /// Interpolating a subdirectory changes its store identity and lexical
    /// root. Materialize only the index on first access, never its file bodies.
    pub(crate) fn register_directory_copy(
        &self,
        tree: TreeId,
        path: &str,
        root: &str,
        mut charge: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(tree)?;
        let source = original.storage.source();
        let mut remaining = archives.copy_index.get();
        let result = source.copied_directory_metered(path, &mut remaining, &mut charge);
        archives.copy_index.set(remaining);
        let invalid = |error: std::io::Error| match error.kind() {
            ErrorKind::QuotaExceeded => Error::Limit,
            _ => Error::InvalidSourcePath,
        };
        let Some(directory) = result.map_err(invalid)? else {
            return Ok(());
        };
        let name = path.rsplit('/').next().unwrap_or_default();
        if directory
            .named_path_metered("", name, charge)
            .map_err(invalid)?
            != root
        {
            return Err(Error::InvalidSourcePath);
        }
        archives.mount(
            original.source,
            Storage::Directory(Rc::new(directory)),
            root,
        )
    }

    /// Mount a read-only view of a filtered directory copy at its store
    /// path. Lookups see only entries the filter kept, and copies of its
    /// subdirectories fail. See [mise_pkg_store::source::LargeSource::filtered_directory_metered].
    pub(crate) fn register_filtered_copy(
        &self,
        copy: &crate::eval::FilteredCopy,
        root: &str,
        mut charge: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(copy.tree)?;
        let mut remaining = archives.copy_index.get();
        let result = original.storage.source().filtered_directory_metered(
            &copy.path,
            copy.digest,
            copy.nar_size,
            |path| copy.kept.contains(path),
            &mut remaining,
            &mut charge,
        );
        archives.copy_index.set(remaining);
        let Some(directory) = result.map_err(|error| match error.kind() {
            ErrorKind::QuotaExceeded => Error::Limit,
            _ => Error::InvalidSourcePath,
        })?
        else {
            return Ok(());
        };
        // The copy's store name follows the hash in its basename.
        let name = root
            .rsplit('/')
            .next()
            .and_then(|base| base.split_once('-'))
            .map(|(_, name)| name)
            .ok_or(Error::InvalidSourcePath)?;
        if directory
            .named_path_metered("", name, charge)
            .map_err(|_| Error::InvalidSourcePath)?
            != root
        {
            return Err(Error::InvalidSourcePath);
        }
        archives.mount(
            original.source,
            Storage::Directory(Rc::new(directory)),
            root,
        )
    }
}

impl<'a> Archives<'a> {
    fn mount(&self, source: usize, storage: Storage<'a>, root: &str) -> Result<()> {
        let index = self.trees.partition_point(|slot| slot.get().is_some());
        self.trees
            .get(index)
            .ok_or(Error::Limit)?
            .set(Archive {
                source,
                storage,
                root: root.into(),
                copied: Cell::new(false),
                paths: RefCell::default(),
            })
            .map_err(|_| Error::Limit)
    }
}
#[test]
fn copied_directories_verify_identity_and_refuse_an_exhausted_shared_index() {
    use crate::archive::Limits;
    use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([("sub/module.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let path = source.copied_path("sub").unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &Limits::verified_closure()).unwrap();
    let register = |root: &str| bundle.register_directory_copy(TreeId(0), "sub", root, |_| Ok(()));
    assert_eq!(
        register(&source.source_path().unwrap()),
        Err(Error::InvalidSourcePath)
    );
    bundle.archive.as_ref().unwrap().copy_index.set(1);
    assert_eq!(register(&path), Err(Error::Limit));
    assert!(bundle.archive_tree(&path).is_none());
}

#[test]
fn identical_directory_copies_remain_local_to_their_input() {
    use crate::archive::Limits;
    use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([("sub/default.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let path = source.copied_path("sub").unwrap();
    let (bundle, _) =
        Bundle::from_archives("1", &[&source, &source], &Limits::verified_closure()).unwrap();
    for origin in [TreeId(0), TreeId(1)] {
        assert!(bundle.copy_tree(origin, &path).is_none());
        bundle
            .register_directory_copy(origin, "sub", &path, |_| Ok(()))
            .unwrap();
        let tree = bundle.copy_tree(origin, &path).unwrap();
        let (dir, _) = bundle.archive(tree).unwrap();
        let alias = dir
            .named_path_metered("", path.rsplit('/').next().unwrap(), |_| Ok(()))
            .unwrap();
        bundle.register_root_copy(tree, &alias).unwrap();
        assert!(bundle.copy_tree(origin, &alias).is_some());
        let copy = bundle.copy_tree(tree, &alias).unwrap();
        assert_eq!(
            bundle.archive.as_ref().unwrap().tree(copy).unwrap().source,
            origin.0
        );
    }
    assert!(bundle.copy_tree(TreeId(0), &path) != bundle.copy_tree(TreeId(1), &path));
}
