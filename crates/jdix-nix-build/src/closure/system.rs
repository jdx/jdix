//! Realize a closure in the user's system store, where every object stays
//! at its original path and nothing is relocated.
use super::{ClosurePlan, SystemReport};
use crate::{BuildCache, BuildError, LocalObject};
use jdix_store::system::SystemStore;
use std::io::{self, Read, Seek};

impl ClosurePlan {
    /// Like [Self::execute_trusted] for a plan whose store is the user's
    /// [jdix_store::system::SystemStore], with nothing relocated. Cached
    /// objects are already at their original paths. Each output that is
    /// built or fetched here is published there too, verbatim, checked
    /// against the NAR hash the build reported, before the report names it.
    /// The package is usable where the report says, at its store path.
    pub fn execute_in_system_store_trusted<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<SystemReport, BuildError> {
        self.require_package()?;
        let result = self.realize(cache, upstream)?;
        self.system_report(result)
    }

    /// Like [Self::execute_in_system_store_trusted] with a [crate::Request]
    /// transport as for [crate::Fetcher::with_requests].
    pub fn execute_in_system_store_trusted_with_requests<R: Read>(
        &self,
        cache: &mut BuildCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<SystemReport, BuildError> {
        self.require_package()?;
        let result = self.realize_with_requests(cache, send)?;
        self.system_report(result)
    }
}

/// Publish every object of `closure` that is not yet at its original path,
/// a local build or fetch, in the system store, and point it there. The
/// objects were audited where they are, and their NAR is checked again as
/// it is extracted into the store.
pub(crate) fn publish(closure: Vec<LocalObject>) -> Result<Vec<LocalObject>, BuildError> {
    publish_with(closure, SystemStore::open)
}

/// [publish] into a store this process opened already, for tests that put
/// an input in the store first.
#[cfg(all(target_os = "linux", test))]
pub(crate) fn publish_into(
    closure: Vec<LocalObject>,
    store: &SystemStore,
) -> Result<Vec<LocalObject>, BuildError> {
    publish_with(closure, || Ok(store.clone()))
}

fn publish_with(
    closure: Vec<LocalObject>,
    open: impl Fn() -> Result<SystemStore, jdix_store::system::Refusal>,
) -> Result<Vec<LocalObject>, BuildError> {
    let mut store = None;
    closure
        .into_iter()
        .map(|mut object| {
            if object.path.as_os_str() == object.store_path.as_str() {
                return Ok(object);
            }
            let store = match &store {
                Some(store) => store,
                None => store.insert(open().map_err(io::Error::from)?),
            };
            object.path = import(store, &object)?;
            Ok(object)
        })
        .collect()
}

fn import(store: &SystemStore, object: &LocalObject) -> Result<std::path::PathBuf, BuildError> {
    // Spool the archive next to the object, on the same private volume.
    let parent = object
        .path
        .parent()
        .ok_or_else(|| BuildError::Invalid("expected a private object path".into()))?;
    let mut writer = Counted(io::BufWriter::new(tempfile::tempfile_in(parent)?), 0);
    crate::output::nar_write(&object.path, &mut writer)?;
    let size = writer.1;
    let mut spool = writer
        .0
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    spool.rewind()?;
    let references: Vec<_> = object.references.iter().cloned().collect();
    let imported = store.import_nar(
        &object.store_path,
        size,
        &object.nar_hash,
        &references,
        io::BufReader::new(spool),
    );
    imported.map_err(|error| {
        let context = format!("cannot add {} to the store: {error}", object.store_path);
        io::Error::new(error.kind(), context).into()
    })
}

/// A caller root for each of `objects`, as an install receipt would be.
pub(super) fn roots(objects: &[LocalObject]) -> Vec<jdix_store::gc::Root<'_>> {
    objects
        .iter()
        .map(|object| jdix_store::gc::Root {
            kind: jdix_store::gc::RootKind::Receipt,
            store_path: &object.store_path,
            nar_hash: &object.nar_hash,
        })
        .collect()
}

/// Counts the bytes written through it.
struct Counted<W>(W, u64);

impl<W: io::Write> io::Write for Counted<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.0.write(bytes)?;
        self.1 += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derivation::store::{nix32, store_dir};
    use crate::test_support::{TempDir, temp_dir};
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::path::Path;

    const BUILT: &str = "/nix/store/00000000000000000000000000000000-built";
    const DEP: &str = "/nix/store/11111111111111111111111111111111-dep";

    /// A system store for the current user under a temporary root.
    fn system_root() -> (TempDir, SystemStore) {
        let root = temp_dir();
        let nix = root.path().join("nix");
        fs::DirBuilder::new().mode(0o755).create(&nix).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let marker = nix.join(".mise-pkg-store");
        fs::write(&marker, format!("mise-pkg-store v1\nuid {uid}\n")).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(nix.join("store"))
            .unwrap();
        let store = SystemStore::open_in(root.path()).unwrap();
        (root, store)
    }

    /// A build output in a private build directory, as the audit left it.
    fn built(builds: &Path, script: &str) -> LocalObject {
        let path = builds.join(&BUILT[11..]);
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::write(path.join("bin/tool"), script).unwrap();
        fs::set_permissions(path.join("bin/tool"), fs::Permissions::from_mode(0o555)).unwrap();
        symlink(format!("{DEP}/lib"), path.join("lib")).unwrap();
        let digest = crate::output::nar_digest::<sha2::Sha256>(&path).unwrap();
        LocalObject {
            store_path: BUILT.into(),
            nar_hash: nix32(&digest.into()),
            path,
            references: [DEP.to_owned()].into(),
        }
    }

    #[test]
    fn publishes_local_outputs_at_their_store_paths() {
        let (_root, store) = system_root();
        let builds = temp_dir();
        let object = built(builds.path(), "#!/bin/sh\necho built\n");
        // A cached object is already in place and is left alone.
        let cached = LocalObject {
            store_path: DEP.into(),
            nar_hash: object.nar_hash.clone(),
            path: DEP.into(),
            references: Default::default(),
        };
        let open = || SystemStore::open_in(_root.path());
        let published = publish_with(vec![object.clone(), cached.clone()], open).unwrap();
        let path = store.path().join(&BUILT[11..]);
        assert_eq!(published[0].path, path);
        assert_eq!(published[0].nar_hash, object.nar_hash);
        assert_eq!(published[1], cached);
        assert_eq!(
            fs::read(path.join("bin/tool")).unwrap(),
            b"#!/bin/sh\necho built\n"
        );
        assert_eq!(
            fs::read_link(path.join("lib")).unwrap(),
            Path::new(&format!("{DEP}/lib"))
        );
        // The executable bit survives; the copy is sealed read-only.
        let mode = fs::metadata(path.join("bin/tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o555);
        // Publishing again reuses the verified object.
        publish_with(vec![object], open).unwrap();
    }

    #[test]
    fn a_built_output_survives_reclaim_while_its_report_roots_it() {
        use jdix_store::gc::Registry;
        let (root, store) = system_root();
        let registry = Registry::initialize(&store.path()).unwrap();
        let builds = temp_dir();
        // Only regular files: a store outside /nix keeps no links verbatim.
        let path = builds.path().join(&BUILT[11..]);
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::write(
            path.join("bin/tool"),
            "#!/bin/sh
",
        )
        .unwrap();
        let digest = crate::output::nar_digest::<sha2::Sha256>(&path).unwrap();
        let object = LocalObject {
            store_path: BUILT.into(),
            nar_hash: nix32(&digest.into()),
            path,
            references: Default::default(),
        };
        let open = || SystemStore::open_in(root.path());
        let published = publish_with(vec![object], open).unwrap();
        let installed = store.path().join(&BUILT[11..]);
        assert_eq!(
            registry.local(BUILT).unwrap().unwrap().nar_hash,
            published[0].nar_hash
        );
        let client = jdix_store::Client::default();
        let reclaim = |now, kept: bool| {
            let roots = if kept { roots(&published) } else { vec![] };
            registry
                .reclaim(&client, now, 10, 10, || Ok(roots))
                .unwrap()
                .objects
        };
        // Rooted by its report, it stays long past the grace period.
        for now in [1, 20, 100] {
            assert_eq!(reclaim(now, true), 0);
        }
        assert!(installed.join("bin/tool").exists());
        // A lease keeps it as well, as for a build's imported input.
        let leased = registry.local(BUILT).unwrap().unwrap();
        let lease = registry.lease(&leased).unwrap();
        for now in [101, 200] {
            assert_eq!(reclaim(now, false), 0);
        }
        drop(lease);
        // Unrooted, it goes only once the grace period has passed.
        assert_eq!(reclaim(201, false), 0);
        assert_eq!(reclaim(205, false), 0);
        assert!(installed.join("bin/tool").exists());
        assert_eq!(reclaim(212, false), 1);
        assert!(!installed.exists());
    }

    #[test]
    fn refuses_an_output_that_differs_from_its_reported_hash() {
        let (root, store) = system_root();
        let builds = temp_dir();
        let mut object = built(builds.path(), "#!/bin/sh\n");
        object.nar_hash = nix32(&[7; 32]);
        let open = || SystemStore::open_in(root.path());
        assert!(publish_with(vec![object], open).is_err());
        assert!(!store.path().join(&BUILT[11..]).exists());
    }

    #[test]
    fn publishing_needs_a_system_store() {
        let builds = temp_dir();
        let object = built(builds.path(), "#!/bin/sh\n");
        let missing = temp_dir();
        let error = publish_with(vec![object], || SystemStore::open_in(missing.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not exist"), "{error}");
    }

    #[test]
    fn plans_accept_no_other_store_under_nix() {
        for path in ["/nix", "/nix/var/nix", "/nix/store/x"] {
            assert!(store_dir(Path::new(path)).is_err(), "{path}");
        }
        // Accepted only where this host has a mise-pkg system store.
        assert_eq!(
            store_dir(Path::new("/nix/store")).is_ok(),
            SystemStore::open().is_ok()
        );
    }
}
