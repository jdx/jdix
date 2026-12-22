use super::{Archive, Archives, Bundle, Error, ErrorKind, Rc, Result, Storage, TreeId};
use std::cell::{Cell, OnceCell, RefCell};

impl<'a> Bundle<'a> {
    #[cfg(test)]
    pub(crate) fn set_copy_index_for_test(&self, remaining: usize) {
        if let Some(archive) = &self.archive {
            archive.copy_index.set(remaining);
        }
    }

    /// Resolve an issued copy only within its originating input. Identical
    /// root and dependency subtrees must retain separate module caches.
    /// A filtered view and an ordinary copy with the same store path stay
    /// apart, because only the ordinary copy keeps its subdirectories'
    /// archive bytes.
    pub(crate) fn copy_tree(&self, origin: TreeId, root: &str, filtered: bool) -> Option<TreeId> {
        let archives = self.archive.as_ref()?;
        let source = archives.tree(origin).ok()?.source;
        archives
            .trees
            .iter()
            .map_while(OnceCell::get)
            .position(|entry| {
                entry.source == source && entry.root == root && entry.filtered.is_some() == filtered
            })
            .map(TreeId)
    }

    /// The filtered copy a mounted read-only view shows, if any.
    pub(crate) fn filtered_copy(&self, tree: TreeId) -> Option<Rc<crate::eval::FilteredCopy>> {
        self.archive.as_ref()?.tree(tree).ok()?.filtered.clone()
    }

    /// Full root copies share their source and retain independent module
    /// caches. A copy of a filtered view stays a filtered view.
    pub(crate) fn register_root_copy(&self, tree: TreeId, root: &str) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(tree)?;
        if !original.copied.get() {
            archives.mount(
                original.source,
                original.storage.clone(),
                root,
                original.filtered.clone(),
            )?;
            original.copied.set(true);
        }
        Ok(())
    }

    /// Interpolating a subdirectory changes its store identity and lexical
    /// root, as does `builtins.path` with any `name`. Materialize only the
    /// index on first access, never its file bodies. `root` must be the
    /// store path of the directory at `path` copied as `name`.
    pub(crate) fn register_directory_copy(
        &self,
        tree: TreeId,
        path: &str,
        name: &str,
        root: &str,
        mut charge: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(tree)?;
        let source = original.storage.source();
        let budget_exhausted = Cell::new(false);
        let mut charge = |bytes| {
            charge(bytes).inspect_err(|err| {
                if err.kind() == ErrorKind::QuotaExceeded {
                    budget_exhausted.set(true);
                }
            })
        };
        let invalid = |error: std::io::Error| match error.kind() {
            ErrorKind::QuotaExceeded if budget_exhausted.get() => Error::Limit,
            ErrorKind::QuotaExceeded => Error::Capacity,
            _ => Error::InvalidSourcePath,
        };
        if path.is_empty() {
            // A whole tree under another name shares its storage. A
            // filtered view is never copied this way.
            if original.filtered.is_some()
                || source
                    .named_path_metered("", name, &mut charge)
                    .map_err(invalid)?
                    != root
            {
                return Err(Error::InvalidSourcePath);
            }
            return archives.mount(original.source, original.storage.clone(), root, None);
        }
        let mut remaining = archives.copy_index.get();
        let result = source.copied_directory_metered(path, &mut remaining, &mut charge);
        archives.copy_index.set(remaining);
        let Some(directory) = result.map_err(invalid)? else {
            return Ok(());
        };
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
            None,
        )
    }

    /// Mount a read-only view of a filtered directory copy at its store
    /// path. Lookups see only entries the filter kept. The view keeps no
    /// archive bytes for its subdirectories, so evaluation copies them by
    /// serializing their entries. See [jdix_store::source::LargeSource::filtered_directory_metered].
    pub(crate) fn register_filtered_copy(
        &self,
        copy: &Rc<crate::eval::FilteredCopy>,
        root: &str,
        mut charge: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let original = archives.tree(copy.tree)?;
        let budget_exhausted = Cell::new(false);
        let mut charge = |bytes| {
            charge(bytes).inspect_err(|err| {
                if err.kind() == ErrorKind::QuotaExceeded {
                    budget_exhausted.set(true);
                }
            })
        };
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
        let invalid = |error: std::io::Error| match error.kind() {
            ErrorKind::QuotaExceeded if budget_exhausted.get() => Error::Limit,
            ErrorKind::QuotaExceeded => Error::Capacity,
            _ => Error::InvalidSourcePath,
        };
        let Some(directory) = result.map_err(invalid)? else {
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
            .map_err(invalid)?
            != root
        {
            return Err(Error::InvalidSourcePath);
        }
        archives.mount(
            original.source,
            Storage::Directory(Rc::new(directory)),
            root,
            Some(copy.clone()),
        )
    }
}

impl<'a> Archives<'a> {
    pub(super) fn mount(
        &self,
        source: usize,
        storage: Storage<'a>,
        root: &str,
        filtered: Option<Rc<crate::eval::FilteredCopy>>,
    ) -> Result<()> {
        self.fill(Archive {
            source,
            storage,
            root: root.into(),
            copied: Cell::new(false),
            filtered,
            closure: None,
            references: None,
            paths: RefCell::default(),
        })
    }

    // Put a tree in the next free slot of the arena.
    pub(super) fn fill(&self, archive: Archive<'a>) -> Result<()> {
        let index = self.trees.partition_point(|slot| slot.get().is_some());
        self.trees
            .get(index)
            .ok_or(Error::Capacity)?
            .set(archive)
            .map_err(|_| Error::Capacity)
    }
}
#[test]
fn copied_directories_verify_identity_and_refuse_an_exhausted_shared_index() {
    use crate::archive::Limits;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([("sub/module.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let path = source.copied_path("sub").unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &Limits::verified_closure()).unwrap();
    let register =
        |root: &str| bundle.register_directory_copy(TreeId(0), "sub", "sub", root, |_| Ok(()));
    assert_eq!(
        register(&source.source_path().unwrap()),
        Err(Error::InvalidSourcePath)
    );
    bundle.archive.as_ref().unwrap().copy_index.set(1);
    assert_eq!(register(&path), Err(Error::Capacity));
    assert!(bundle.archive_tree(&path).is_none());
    let mut charged = 0;
    let err = bundle.register_directory_copy(TreeId(0), "sub", "sub", &path, |_| {
        charged += 1;
        Err(ErrorKind::QuotaExceeded.into())
    });
    assert_eq!(err, Err(Error::Limit));
    assert!(charged > 0);
}

#[test]
fn identical_directory_copies_remain_local_to_their_input() {
    use crate::archive::Limits;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([("sub/default.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let path = source.copied_path("sub").unwrap();
    let (bundle, _) =
        Bundle::from_archives("1", &[&source, &source], &Limits::verified_closure()).unwrap();
    for origin in [TreeId(0), TreeId(1)] {
        assert!(bundle.copy_tree(origin, &path, false).is_none());
        bundle
            .register_directory_copy(origin, "sub", "sub", &path, |_| Ok(()))
            .unwrap();
        let tree = bundle.copy_tree(origin, &path, false).unwrap();
        let (dir, _) = bundle.archive(tree).unwrap();
        let alias = dir
            .named_path_metered("", path.rsplit('/').next().unwrap(), |_| Ok(()))
            .unwrap();
        bundle.register_root_copy(tree, &alias).unwrap();
        assert!(bundle.copy_tree(origin, &alias, false).is_some());
        let copy = bundle.copy_tree(tree, &alias, false).unwrap();
        assert_eq!(
            bundle.archive.as_ref().unwrap().tree(copy).unwrap().source,
            origin.0
        );
    }
    assert!(bundle.copy_tree(TreeId(0), &path, false) != bundle.copy_tree(TreeId(1), &path, false));
}

#[test]
fn filtered_views_and_ordinary_copies_keep_separate_mounts() {
    use crate::archive::Limits;
    use crate::eval::FilteredCopy;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([("sub/inner/default.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let path = source.copied_path("sub").unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &Limits::verified_closure()).unwrap();
    // A filter that keeps everything gives the ordinary copy's store path.
    let mut kept = std::collections::BTreeSet::new();
    let (copied, digest, nar_size) = source
        .filtered_digest("sub", "sub", |child, _, _| {
            kept.insert(Box::from(child));
            Ok(true)
        })
        .unwrap();
    assert_eq!(copied, path);
    let copy = Rc::new(FilteredCopy {
        tree: TreeId(0),
        path: "sub".into(),
        digest,
        nar_size,
        kept,
    });
    bundle
        .register_filtered_copy(&copy, &path, |_| Ok(()))
        .unwrap();
    let view = bundle.copy_tree(TreeId(0), &path, true).unwrap();
    assert!(bundle.filtered_copy(view).is_some());
    assert!(bundle.copy_tree(TreeId(0), &path, false).is_none());
    bundle
        .register_directory_copy(TreeId(0), "sub", "sub", &path, |_| Ok(()))
        .unwrap();
    let ordinary = bundle.copy_tree(TreeId(0), &path, false).unwrap();
    assert!(view != ordinary);
    assert!(bundle.filtered_copy(ordinary).is_none());
    // Only the ordinary copy keeps its subdirectories' archive bytes.
    let mut remaining = usize::MAX;
    let (dir, _) = bundle.archive(ordinary).unwrap();
    assert!(
        dir.copied_directory_metered("inner", &mut remaining, |_| Ok(()))
            .unwrap()
            .is_some()
    );
    let (dir, _) = bundle.archive(view).unwrap();
    assert!(
        dir.copied_directory_metered("inner", &mut remaining, |_| Ok(()))
            .is_err()
    );
}

#[test]
fn filtered_views_keep_their_tag_and_cannot_be_named_by_text() {
    use crate::archive::Limits;
    use crate::eval::FilteredCopy;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let bytes = nar_from_files([
        ("keep", b"1".as_slice(), false),
        ("drop", b"2".as_slice(), false),
    ])
    .unwrap();
    let source = LargeSource::verify(&bytes, &nar_hash(&bytes)).unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &Limits::verified_closure()).unwrap();
    let mut kept = std::collections::BTreeSet::new();
    let (root, nar) = source
        .filtered_path("", "view", |child, _, _| {
            let keep = child == b"keep";
            if keep {
                kept.insert(Box::from(child));
            }
            Ok(keep)
        })
        .unwrap();
    let copy = Rc::new(FilteredCopy {
        tree: TreeId(0),
        path: String::new(),
        digest: <sha2::Sha256 as sha2::Digest>::digest(&nar).into(),
        nar_size: nar.len(),
        kept,
    });
    bundle
        .register_filtered_copy(&copy, &root, |_| Ok(()))
        .unwrap();
    let view = bundle.copy_tree(TreeId(0), &root, true).unwrap();
    // A plain string cannot reach the view or its retained file.
    assert!(bundle.archive_tree(&root).is_none());
    assert!(bundle.archive_tree(&format!("{root}/keep")).is_none());
    // Copying the view's root makes another filtered view, which ordinary
    // copies with the same store path do not reuse.
    let alias = "/nix/store/00000000000000000000000000000000-alias";
    bundle.register_root_copy(view, alias).unwrap();
    let copied = bundle.copy_tree(view, alias, true).unwrap();
    assert!(bundle.filtered_copy(copied).is_some());
    assert!(bundle.copy_tree(view, alias, false).is_none());
    assert!(bundle.archive_tree(alias).is_none());
}

#[test]
fn only_inputs_and_fetched_trees_are_held_sources() {
    use crate::archive::Limits;
    use crate::verified::ImportedOutput;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let nar = |text: &str| nar_from_files([("sub/file", text.as_bytes(), false)]).unwrap();
    let nars = ["input", "extra", "output", "fetched"].map(nar);
    let [input, extra, output, fetched] = nars
        .each_ref()
        .map(|n| LargeSource::verify(n, &nar_hash(n)).unwrap());
    let path = |source: &LargeSource<'_>| source.source_path().unwrap();
    let output_path = path(&output);
    let imported = ImportedOutput {
        drv: "/nix/store/00000000000000000000000000000000-x.drv",
        name: "out",
        path: &output_path,
        archive: &output,
        references: Default::default(),
        closure: None,
    };
    let (bundle, _) = Bundle::from_archives_with_extras(
        "1",
        &[&input],
        [&extra].into_iter(),
        &[imported],
        &Limits::verified_closure(),
        (true, 0),
    )
    .unwrap();
    let fetched_path = path(&fetched);
    assert!(bundle.held_source(&fetched_path).is_none());
    let tree = bundle.mount_fetched(Rc::new(fetched), "source").unwrap();
    assert!(bundle.held_source(&fetched_path) == Some(tree));
    assert!(bundle.held_source(&path(&input)) == Some(TreeId(0)));
    assert!(bundle.held_source(&path(&extra)).is_none());
    assert!(bundle.held_source(&output_path).is_none());

    // Neither a directory's copy nor the whole tree's under another name.
    let copy = input.copied_path("sub").unwrap();
    bundle
        .register_directory_copy(TreeId(0), "sub", "sub", &copy, |_| Ok(()))
        .unwrap();
    let alias = input.named_source_path("other").unwrap();
    bundle.register_root_copy(TreeId(0), &alias).unwrap();
    for copy in [copy, alias] {
        assert!(bundle.copy_tree(TreeId(0), &copy, false).is_some());
        assert!(bundle.held_source(&copy).is_none());
    }
}
