use super::*;
use mise_pkg_brew::{BottleInput, install_pair};
use object::elf;
use serde_json::{Value, json};

// ELF64 with one load segment, a dynamic segment and two strings. Never run.
pub(super) fn shared_library(soname: &str, needed: &str) -> Vec<u8> {
    let mut data = vec![0; 256];
    let strings = format!("\0{needed}\0{soname}\0");
    data.extend_from_slice(strings.as_bytes());
    data[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    data[16..18].copy_from_slice(&elf::ET_DYN.0.to_le_bytes());
    data[18..20].copy_from_slice(&elf::EM_X86_64.0.to_le_bytes());
    data[32] = 64;
    data[54] = 56;
    data[56] = 2;
    let len = data.len() as u64;
    for (offset, value) in [
        (64, elf::PT_LOAD.0 as u64),
        (96, len),
        (104, len),
        (120, elf::PT_DYNAMIC.0 as u64),
        (128, 176),
        (152, 80),
        (176, elf::DT_STRTAB.0 as u64),
        (184, 256),
        (192, elf::DT_STRSZ.0 as u64),
        (200, strings.len() as u64),
        (208, elf::DT_NEEDED.0 as u64),
        (216, 1),
        (224, elf::DT_SONAME.0 as u64),
        (232, needed.len() as u64 + 2),
    ] {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    data
}

struct Fixture {
    bottle: Bottle,
    index: Vec<u8>,
    pin: String,
    archive: Vec<u8>,
}

impl Fixture {
    fn new(name: &str, header: &str, elf: &[u8], deps: Value) -> Self {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        append_file(
            &mut builder,
            &format!("{name}/1.4/include/{header}"),
            b"header",
        );
        append_file(&mut builder, &format!("{name}/1.4/lib/lib{name}.so"), elf);
        // Omit the entire discovery tree, including aliases to skipped files.
        append_file(
            &mut builder,
            &format!("{name}/1.4/LiB/CMake/config.cmake"),
            b"metadata",
        );
        append_file(
            &mut builder,
            &format!("{name}/1.4/lib/PkgConfig/other.pc"),
            b"metadata",
        );
        let metadata = format!("{name}/1.4/lib/pkgconfig");
        append_file(
            &mut builder,
            &format!("{metadata}/actual.pc"),
            b"@@HOMEBREW_PREFIX@@",
        );
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_mode(0o777);
        link.set_link_name("actual.pc").unwrap();
        link.set_cksum();
        builder
            .append_data(&mut link, format!("{metadata}/alias.pc"), std::io::empty())
            .unwrap();
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let mut bottle = bottle(&archive);
        bottle.name = name.into();
        bottle.url = bottle.url.replace("/zlib/", &format!("/{name}/"));
        if name == "app" {
            bottle.dependencies.push("dep".into());
        }
        let mut index: Value = serde_json::from_slice(&manifest(&archive, &[], "2.39")).unwrap();
        index["annotations"]["org.opencontainers.image.title"] = name.into();
        let tab = &mut index["manifests"][0]["annotations"]["sh.brew.tab"];
        *tab = json!({
            "arch":"x86_64","runtime_dependencies":deps,"binary_relocation_files":[],
            "changed_files":["lib/pkgconfig/actual.pc"], "linkage_files":[format!("lib/lib{name}.so")]
        })
        .to_string()
        .into();
        let index = serde_json::to_vec(&index).unwrap();
        Self {
            bottle,
            pin: sha256(&index),
            index,
            archive,
        }
    }

    fn edit_tab(&mut self, update: impl FnOnce(&mut Value)) {
        let mut index: Value = serde_json::from_slice(&self.index).unwrap();
        let encoded = &mut index["manifests"][0]["annotations"]["sh.brew.tab"];
        let mut tab: Value = serde_json::from_str(encoded.as_str().unwrap()).unwrap();
        update(&mut tab);
        *encoded = tab.to_string().into();
        self.index = serde_json::to_vec(&index).unwrap();
        self.pin = sha256(&self.index);
    }

    fn input(&self) -> BottleInput<'_> {
        BottleInput {
            bottle: &self.bottle,
            manifest: &self.index,
            manifest_sha256: &self.pin,
            archive: &self.archive,
        }
    }
}

fn dependency() -> Fixture {
    Fixture::new(
        "dep",
        "dep.h",
        &shared_library("libdep.so.1", "libc.so.6"),
        json!([]),
    )
}

fn record() -> Value {
    json!([{"full_name":"dep","version":"1.4","pkg_version":"1.4","revision":0,
        "bottle_rebuild":0,"declared_directly":true}])
}

#[test]
fn locks_and_replays_only_a_linked_pair_with_the_exact_runtime_dependency() {
    use mise_pkg_brew::{Index, PinnedManifest};
    use mise_pkg_core::Availability;
    let dep = dependency();
    let mut app = Fixture::new(
        "app",
        "app.h",
        &shared_library("libapp.so.1", "libdep.so.1"),
        record(),
    );
    let index = |app: &Bottle| {
        let entries = [formula(&dep.bottle), formula(app)];
        Index::from_reader(serde_json::to_vec(&entries).unwrap().as_slice()).unwrap()
    };
    let requests = [request("app")];
    let linked = index(&app.bottle);
    let manifest = |b: &Bottle| {
        let fixture = if b.name == "dep" { &dep } else { &app };
        Ok(PinnedManifest {
            sha256: &fixture.pin,
            bytes: &fixture.index,
        })
    };
    let Availability::Available(lock) = linked.lock(&requests, linux(39), manifest).unwrap() else {
        panic!("expected a linked plan");
    };
    let replay = lock
        .verify(&linked, &requests, linux(39), manifest)
        .unwrap();
    assert_eq!((&replay[0], &replay[1]), (&dep.bottle, &app.bottle));
    // An older target is the only problem: the pair is unsupported.
    let older = |app: &Fixture| {
        linked.lock(&requests, linux(38), |b| {
            let fixture = if b.name == "dep" { &dep } else { app };
            Ok(PinnedManifest {
                sha256: &fixture.pin,
                bytes: &fixture.index,
            })
        })
    };
    assert!(matches!(older(&app).unwrap(), Availability::Unsupported(_)));
    app.edit_tab(|tab| tab["runtime_dependencies"][0]["version"] = "1.5".into());
    // Invalid metadata in the second bottle is an error even when the first
    // bottle already needs a newer glibc.
    assert!(older(&app).is_err());
    assert!(
        linked
            .lock(&requests, linux(39), |b| {
                let fixture = if b.name == "dep" { &dep } else { &app };
                Ok(PinnedManifest {
                    sha256: &fixture.pin,
                    bytes: &fixture.index,
                })
            })
            .is_err()
    );
    // A formula edit must not turn a linked lock into two leaves.
    app.bottle.dependencies.clear();
    let unrelated = index(&app.bottle);
    assert!(
        lock.verify(
            &unrelated,
            &[request("dep"), request("app")],
            linux(39),
            |b| {
                let f = if b.name == "dep" { &dep } else { &app };
                Ok(PinnedManifest {
                    sha256: &f.pin,
                    bytes: &f.index,
                })
            }
        )
        .is_err()
    );
}

#[test]
fn publishes_both_libraries_once_with_scoped_compiler_arguments() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let dep = dependency();
    let app = Fixture::new(
        "app",
        "app.h",
        &shared_library("libapp.so.1", "libdep.so.1"),
        record(),
    );
    let install = || install_pair(dep.input(), app.input(), linux(39), &prefix);
    let pair = install().unwrap();
    assert!(install().is_err());
    assert_eq!(pair.prefix, prefix);
    for (name, soname) in [("dep", "libdep.so.1"), ("app", "libapp.so.1")] {
        assert!(
            prefix
                .join(format!("opt/{name}/include/{name}.h"))
                .is_file()
        );
        assert!(!prefix.join(format!("opt/{name}/lib/pkgconfig")).exists());
        assert!(!prefix.join(format!("opt/{name}/LiB/CMake")).exists());
        assert!(!prefix.join(format!("opt/{name}/lib/PkgConfig")).exists());
        let lib = prefix.join("lib").join(soname);
        assert!(lib.is_file());
    }
    let lib = prefix.join("lib");
    let expected: Vec<std::ffi::OsString> = vec![
        "-I".into(),
        prefix.join("opt/app/include").into(),
        "-I".into(),
        prefix.join("opt/dep/include").into(),
        "-Xlinker".into(),
        "-rpath".into(),
        "-Xlinker".into(),
        lib.clone().into(),
        "-Wl,--push-state,--no-as-needed".into(),
        lib.join("libapp.so.1").into(),
        lib.join("libdep.so.1").into(),
        "-Wl,--pop-state".into(),
    ];
    assert_eq!(pair.cc_args, expected);
}

#[test]
fn validates_unlisted_pair_objects_without_rewriting_them() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let dep = dependency();
    let good = shared_library("libapp.so.1", "libdep.so.1");
    let unlisted = |elf: &[u8]| {
        let mut app = Fixture::new("app", "app.h", elf, record());
        app.edit_tab(|tab| tab["linkage_files"] = json!([]));
        app
    };
    let mut placeholder = good.clone();
    placeholder.extend_from_slice(b"@@HOMEBREW_PREFIX@@");
    for bad in [placeholder, shared_library("libapp.so.1", "libdep.so.2")] {
        assert!(install_pair(dep.input(), unlisted(&bad).input(), linux(39), &prefix).is_err());
        assert!(!prefix.exists());
    }
    install_pair(dep.input(), unlisted(&good).input(), linux(39), &prefix).unwrap();
    assert_eq!(fs::read(prefix.join("lib/libapp.so.1")).unwrap(), good);
}

#[test]
fn checks_dependency_metadata_and_both_pins_before_staging() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let dep = dependency();
    let elf = shared_library("libapp.so.1", "libdep.so.1");
    for (field, value) in [
        ("version", json!("1.5")),
        ("pkg_version", json!("1.4_1")),
        ("revision", json!(1)),
        ("bottle_rebuild", json!(1)),
        ("declared_directly", json!(false)),
        ("full_name", json!("other")),
    ] {
        let mut bad = record();
        bad[0][field] = value;
        let app = Fixture::new("app", "app.h", &elf, bad);
        assert!(
            install_pair(dep.input(), app.input(), linux(39), &prefix).is_err(),
            "{field}"
        );
    }
    let app = Fixture::new("app", "app.h", &elf, record());
    for (a, b) in [
        (app.input(), dep.input()),
        (
            BottleInput {
                manifest_sha256: &app.pin,
                ..dep.input()
            },
            app.input(),
        ),
        (
            dep.input(),
            BottleInput {
                archive: &dep.archive,
                ..app.input()
            },
        ),
    ] {
        assert!(install_pair(a, b, linux(39), &prefix).is_err());
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn header_aliases_follow_target_filesystem_lookup() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    fs::write(dir.path().join("dep.h"), b"").unwrap();
    let aliases = dir.path().join("DEP.h").try_exists().unwrap();
    let app = Fixture::new(
        "app",
        "DEP.h",
        &shared_library("libapp.so.1", "libdep.so.1"),
        record(),
    );
    let result = install_pair(dependency().input(), app.input(), linux(39), &prefix);
    assert_eq!(result.is_err(), aliases);
    assert_eq!(prefix.exists(), !aliases);
}

#[test]
fn second_bottle_failure_leaves_no_partial_prefix() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let dep = dependency();
    let good = shared_library("libapp.so.1", "libdep.so.1");
    let mut wrong_arch = good.clone();
    wrong_arch[18..20].copy_from_slice(&elf::EM_AARCH64.0.to_le_bytes());
    for (header, elf) in [
        ("dep.h/nested.h", good.clone()),
        ("dep.h", good),
        ("app.h", wrong_arch),
        ("app.h", shared_library("libapp.so.1", "libdep.so.2")),
        ("app.h", shared_library("libapp.so.1", "libc.so.6")),
        ("app.h", shared_library("libdep.so.1", "libdep.so.1")),
        ("app.h", shared_library("libC.so.6", "libdep.so.1")),
        ("app.h", shared_library("lib../bad.so", "libdep.so.1")),
    ] {
        let app = Fixture::new("app", header, &elf, record());
        assert!(install_pair(dep.input(), app.input(), linux(39), &prefix).is_err());
        assert!(!prefix.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn missing_legacy_inventories_require_a_skip_relocation_leaf_and_valid_elf() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let app = Fixture::new(
        "app",
        "app.h",
        &shared_library("libapp.so.1", "libdep.so.1"),
        record(),
    );
    let mut leaf = dependency();
    leaf.edit_tab(|tab| {
        for field in ["linkage_files", "binary_relocation_files"] {
            tab.as_object_mut().unwrap().remove(field);
        }
    });
    assert!(install_pair(leaf.input(), app.input(), linux(39), &prefix).is_err());
    leaf.bottle.cellar = Cellar::AnySkipRelocation;
    install_pair(leaf.input(), app.input(), linux(39), &prefix).unwrap();
}

#[test]
fn locked_pair_requires_both_archives_and_intact_runtime_links() {
    use mise_pkg_brew::{Index, PinnedManifest};
    use mise_pkg_core::Availability;
    let dep = dependency();
    let app = Fixture::new(
        "app",
        "app.h",
        &shared_library("libapp.so.1", "libdep.so.1"),
        record(),
    );
    let entries = [formula(&dep.bottle), formula(&app.bottle)];
    let index = Index::from_reader(serde_json::to_vec(&entries).unwrap().as_slice()).unwrap();
    let requests = [request("app")];
    let fixture = |b: &Bottle| if b.name == "dep" { &dep } else { &app };
    let pin = |b: &Bottle| {
        Ok(PinnedManifest {
            sha256: &fixture(b).pin,
            bytes: &fixture(b).index,
        })
    };
    let target = Target::LinuxX86_64 { glibc: (2, 39) };
    let Availability::Available(lock) = index.lock(&requests, target, pin).unwrap() else {
        panic!()
    };
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(&dir.path().canonicalize().unwrap());
    let mut wrong = lock.clone();
    wrong.bottles.remove(0);
    assert!(
        wrong
            .install(
                &index,
                &requests,
                target,
                pin,
                |_| panic!("unexpected archive request"),
                &prefix
            )
            .is_err()
    );
    assert!(
        lock.install(
            &index,
            &requests,
            target,
            pin,
            |b| {
                assert_eq!(b.name, "dep");
                Err(io::ErrorKind::NotFound.into())
            },
            &prefix
        )
        .is_err()
    );
    assert!(
        lock.install(
            &index,
            &requests,
            target,
            pin,
            |_| Ok(&dep.archive),
            &prefix
        )
        .is_err()
    );
    assert!(!prefix.exists());
    let digest = lock
        .install(
            &index,
            &requests,
            target,
            pin,
            |b| Ok(&fixture(b).archive),
            &prefix,
        )
        .unwrap();
    let validate = || lock.validate(target, &prefix, &digest);
    validate().unwrap();
    let path = prefix.join("lib/libdep.so.1");
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(validate().is_err());
    fs::write(&path, bytes).unwrap();
    assert!(validate().is_err());
}
