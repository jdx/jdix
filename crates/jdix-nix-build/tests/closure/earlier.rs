//! Stores that jdix 1.4.0 wrote, which fetched the dependencies of npm, pnpm,
//! Yarn Berry and Composer itself. Their builders run now, but a replay must
//! still accept what is there.
//!
//! The fixtures are what the library of 1.4.0 left behind for these closures:
//! its receipts for a package, a development shell and an evaluation source,
//! and its store and build directories.
use super::child::child;
use super::*;
use jdix_nix_build::{DevShellPlan, LocalBuildReceipt, LocalFlake};
use std::os::unix::fs::symlink;

const FIXTURES: [(&str, &str); 4] = [
    ("npm", include_str!("../fixtures/earlier/npm.json")),
    ("pnpm", include_str!("../fixtures/earlier/pnpm.json")),
    (
        "yarn-berry",
        include_str!("../fixtures/earlier/yarn-berry.json"),
    ),
    (
        "composer",
        include_str!("../fixtures/earlier/composer.json"),
    ),
];

fn flake() -> LocalFlake {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    LocalFlake::snapshot(dir.path(), |_| true).unwrap()
}

/// Set the time that everything in a store has.
fn stamp(path: &Path) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let time = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
}

/// The package of [closure] with `fetch` in place of its source.
fn with_fetch(fixture: &Value, fetch: Value) -> FlakeClosure {
    let mut closure = closure();
    let out = &fixture["output"];
    let sources = fixture["sources"].as_array().unwrap();
    closure
        .sources
        .extend(sources.iter().map(|path| path.as_str().unwrap().into()));
    let source = closure.derivations.get_mut(SRC_DRV).unwrap();
    source
        .outputs
        .insert("out".into(), out.as_str().unwrap().into());
    source.json = fetch;
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = out.clone();
    closure
}

/// An unpacked store of the fixture.
struct Earlier {
    dirs: Dirs,
    fixture: Value,
    root: LocalFlake,
    shell: FlakeClosure,
    /// The fetch itself, as a package or a source.
    package: FlakeClosure,
}

impl Earlier {
    fn new(fixture: &str) -> Self {
        Self::with(fixture, |_| {})
    }

    /// With the fetch changed by `edit`.
    fn with(fixture: &str, edit: impl FnOnce(&mut Value)) -> Self {
        let mut fixture: Value = serde_json::from_str(fixture).unwrap();
        edit(&mut fixture["derivation"]);
        let dirs = Dirs::new();
        let top = dirs.store.parent().unwrap();
        let mut sealed = Vec::new();
        // Parents sort before what is in them.
        for (name, node) in fixture["trees"].as_object().unwrap() {
            let path = top.join(name);
            if let Some(target) = node["link"].as_str() {
                symlink(target, &path).unwrap();
                stamp(&path);
                continue;
            }
            if let Some(text) = node["text"].as_str() {
                fs::write(&path, text).unwrap();
            } else if let Some(data) = node["base64"].as_str() {
                fs::write(&path, BASE64_STANDARD.decode(data).unwrap()).unwrap();
            } else {
                fs::create_dir(&path).unwrap();
            }
            let mode = u32::from_str_radix(node["mode"].as_str().unwrap(), 8).unwrap();
            sealed.push((path, mode));
        }
        for (path, mode) in sealed.into_iter().rev() {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            stamp(&path);
        }
        let shell = with_fetch(&fixture, fixture["derivation"].clone());
        let mut package = shell.clone();
        package.drv_path = SRC_DRV.into();
        Self {
            dirs,
            fixture,
            root: flake(),
            shell,
            package,
        }
    }

    fn receipt(&self, kind: &str) -> LocalBuildReceipt {
        self.edited(kind, |_| {})
    }

    fn edited(&self, kind: &str, edit: impl FnOnce(&mut Value)) -> LocalBuildReceipt {
        let written = self.fixture["receipts"][kind].as_str().unwrap();
        let mut receipt = serde_json::from_str(written).unwrap();
        edit(&mut receipt);
        open_receipt(&self.dirs, &receipt)
    }

    /// The fetch as its receipt restores it.
    fn restore(
        &self,
        receipt: &LocalBuildReceipt,
        options: PlanOptions<'_>,
    ) -> Result<(), BuildError> {
        receipt
            .restore_package(
                &self.root,
                &self.package,
                "out",
                &FakeCache::new().client(),
                self.dirs.build_dirs(),
                options,
            )
            .map(|_| ())
    }

    fn output(&self) -> &str {
        self.fixture["output"].as_str().unwrap()
    }

    /// Where the fetched output is.
    fn fetched(&self) -> PathBuf {
        let [build] = self
            .dirs
            .builds
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        build.join(base(self.output()))
    }
}

pub(super) fn open_receipt(dirs: &Dirs, receipt: &Value) -> LocalBuildReceipt {
    let path = dirs.store.parent().unwrap().join("receipt");
    let bytes = serde_json::to_vec(receipt).unwrap();
    fs::write(&path, &bytes).unwrap();
    LocalBuildReceipt::open(&path, Sha256::digest(&bytes).into()).unwrap()
}

/// How the CLI and hosts without the new option restore.
fn both_options() -> [PlanOptions<'static>; 2] {
    [PlanOptions::new(), PlanOptions::new().with_fixed_builders()]
}

#[test]
fn receipts_of_dependency_fetches_still_restore() {
    restore_all(|_| {});
}

/// Restore every receipt of every fixture, with its fetch changed by `edit`.
fn restore_all(edit: fn(&mut Value)) {
    for (name, fixture) in FIXTURES {
        let earlier = Earlier::with(fixture, edit);
        let client = FakeCache::new().client();
        for options in both_options() {
            let receipt = earlier.receipt("package");
            let dirs = Dirs::new();
            let report = receipt
                .replay(
                    &earlier.root,
                    (&earlier.package, "out"),
                    &client,
                    earlier.dirs.build_dirs(),
                    options,
                    (&dirs.prefix, &dirs.prefix),
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(report.fetched[0].store_path, earlier.output());
            assert!(report.built.is_empty());

            let shell: DevShellPlan = earlier
                .receipt("shell")
                .restore_dev_shell(
                    &earlier.root,
                    &earlier.shell,
                    &client,
                    earlier.dirs.build_dirs(),
                    options,
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            drop(shell);

            earlier
                .receipt("source")
                .replay_source(
                    &earlier.root,
                    &earlier.package,
                    &client,
                    earlier.dirs.build_dirs(),
                    options,
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }
}

/// Settings that keep a builder with [uses_go] from starting.
const SETTINGS: [(&str, &str); 3] = [
    ("GOPRIVATE", "private.example"),
    ("https_proxy", "http://localhost:3128"),
    ("all_proxy", "http://localhost:3128"),
];

/// Let the builder of a fetch, which could run here, run Go and use the user's
/// proxies.
fn uses_go(fetch: &mut Value) {
    let system = format!("{}-{}", std::env::consts::ARCH, OS);
    fetch["system"] = json!(system);
    fetch["env"]["system"] = json!(system);
    fetch["env"]["builder"] = fetch["builder"].clone();
    fetch["env"]["impureEnvVars"] = json!("https_proxy all_proxy GOPROXY");
    fetch["env"]["preBuild"] = json!("go mod download");
}

/// No builder starts, so what would keep one from starting does not matter.
#[test]
fn go_settings_and_proxies_do_not_matter_for_a_finished_fetch() {
    const NAME: &str = "earlier::go_settings_and_proxies_do_not_matter_for_a_finished_fetch";
    // The environment is that of a whole process.
    if SETTINGS
        .iter()
        .any(|(key, value)| std::env::var(key).as_deref() != Ok(value))
    {
        let status = child(NAME).envs(SETTINGS).status().unwrap();
        assert!(status.success());
        return;
    }
    restore_all(uses_go);
    // Without the receipt, the builder would have to run.
    for (name, fixture) in FIXTURES {
        let earlier = Earlier::with(fixture, uses_go);
        let mut cache = FakeCache::new();
        for path in earlier.fixture["sources"].as_array().unwrap() {
            cache.add(path.as_str().unwrap(), Node::Dir(vec![]), &[]);
        }
        let dirs = Dirs::new();
        let fresh = earlier.root.plan_recorded(
            &earlier.package,
            "out",
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new().with_fixed_builders(),
            |key| cache.fetch(key),
        );
        let error = fresh.err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(reason) if reason.contains("may get Go modules")),
            "{name}: {error}"
        );
    }
}

#[test]
fn the_fetched_output_is_still_verified() {
    for (name, fixture) in FIXTURES {
        for options in both_options() {
            let earlier = Earlier::new(fixture);
            earlier
                .restore(&earlier.receipt("package"), options)
                .unwrap();
            // The receipt's own hash.
            let receipt = earlier.edited("package", |receipt| {
                receipt["fetched"][0]["nar_hash"] = json!(format!("sha256:{}", nix32(&[0; 32])));
            });
            assert!(earlier.restore(&receipt, options).is_err(), "{name}");

            // The pinned hash, which comes first.
            let fetched = earlier.fetched();
            fs::set_permissions(&fetched, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(fetched.join("more"), b"").unwrap();
            let receipt = earlier.receipt("package");
            let error = earlier.restore(&receipt, options).unwrap_err();
            assert!(
                matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("hash mismatch")),
                "{name}: {error}"
            );

            // A receipt is no output.
            jdix_relocate::remove_tree(&fetched).unwrap();
            assert!(earlier.restore(&receipt, options).is_err(), "{name}");
            assert!(!fetched.exists());
        }
    }
}

#[test]
fn only_a_receipt_makes_such_a_fetch_known() {
    for (name, fixture) in FIXTURES {
        let earlier = Earlier::new(fixture);
        // Everything it reads is in the cache, except the output.
        let receipt = earlier.fixture["receipts"]["package"].as_str().unwrap();
        let receipt: Value = serde_json::from_str(receipt).unwrap();
        let dirs = Dirs::new();
        let fresh = earlier.root.plan_recorded(
            &earlier.package,
            "out",
            &FakeCache::new().client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| match receipt["inputs"]["narinfos"][key].as_str() {
                Some(body) => Ok(Cursor::new(body.as_bytes().to_vec())),
                None => Err(io::ErrorKind::NotFound.into()),
            },
        );
        assert!(
            matches!(fresh, Err(BuildError::Unsupported(reason)) if reason.contains("unsupported fetcher")),
            "{name}"
        );

        // A receipt that lists something else as fetched.
        for (key, value) in [
            ("args", json!(["-e", "/nix/store/other-builder.sh"])),
            ("nativeBuildInputs", json!("")),
        ] {
            let mut other = Earlier::new(fixture);
            let drv = other.package.derivations.get_mut(SRC_DRV).unwrap();
            match key {
                "args" => drv.json[key] = value,
                _ => drv.json["env"][key] = value,
            }
            let receipt = other.receipt("package");
            let error = other.restore(&receipt, PlanOptions::new()).unwrap_err();
            assert!(
                matches!(&error, BuildError::Unsupported(reason) if reason.contains("unsupported fetcher")),
                "{name} {key}: {error}"
            );
        }
    }
}

/// A build on top of such a fetch. Another fetch of the same output stands in
/// for the fetcher that is gone, which leaves the receipt that 1.4.0 wrote.
#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn a_build_that_used_such_a_fetch_still_restores() {
    const NAME: &str = "earlier::a_build_that_used_such_a_fetch_still_restores";
    const CHILD: &str = "JDIX_TEST_EARLIER_CHILD";
    // The environment is that of a whole process.
    if std::env::var_os(CHILD).is_none() {
        for settings in [&[][..], &SETTINGS] {
            let mut command = child(NAME);
            command.arg("--include-ignored").env(CHILD, "1");
            command.envs(settings.iter().copied());
            assert!(command.status().unwrap().success(), "{settings:?}");
        }
        return;
    }
    // This output is a file, as the package expects of its source.
    let text = b"dependencies\n";
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &Node::File(text.to_vec(), false));
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let out = FixedOutput::from_hash("deps", hash).unwrap().path;
    for (name, fixture) in FIXTURES {
        let mut fixture: Value = serde_json::from_str(fixture).unwrap();
        fixture["output"] = json!(out);
        let mut fetch = fixture["derivation"].clone();
        fetch["name"] = json!("deps");
        fetch["env"]["out"] = json!(out);
        fetch["outputs"]["out"]["hash"] = json!(hash.sri());
        let mut stand_in = fetch.clone();
        uses_go(&mut fetch);
        stand_in["structuredAttrs"] = json!({
            "urls": [SRC_URL], "outputHashMode": "recursive",
        });
        let mut cache = FakeCache::new();
        populate(&mut cache, &build_shell(), &[BUSYBOX, BUILDER, STDENV]);
        // The package reads the lockfile's source as well, as a real one does.
        let sources = fixture["sources"].as_array().unwrap();
        let sources: Vec<_> = sources
            .iter()
            .map(|path| path.as_str().unwrap())
            // It has the hash of the package's own builder.
            .filter(|path| !path.ends_with("-default-builder.sh"))
            .collect();
        for path in &sources {
            cache.add(path, Node::File(b"a source\n".to_vec(), false), &[]);
        }
        let closure_of = |fetch: &Value| {
            let mut closure = with_fetch(&fixture, fetch.clone());
            let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
            let srcs = root["inputs"]["srcs"].as_array_mut().unwrap();
            srcs.extend(sources.iter().map(|path| json!(base(path))));
            closure
        };
        let root = flake();
        let client = cache.client();
        let dirs = Dirs::new();
        let (first, receipt) = root
            .plan_recorded(
                &closure_of(&stand_in),
                "out",
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
                |key| cache.fetch(key),
            )
            .unwrap()
            .execute_trusted_with_downloads(|_| Ok(&text[..]), &dirs.prefix, &dirs.prefix)
            .unwrap();
        assert_eq!(first.built.len(), 2);
        assert_eq!(first.fetched[0].drv, SRC_DRV);
        for options in both_options() {
            let copy = Dirs::new();
            let again = receipt
                .replay(
                    &root,
                    (&closure_of(&fetch), "out"),
                    &client,
                    dirs.build_dirs(),
                    options,
                    (&copy.prefix, &copy.prefix),
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(again.built, first.built);
            assert_eq!(again.fetched, first.fetched);
        }
    }
}
