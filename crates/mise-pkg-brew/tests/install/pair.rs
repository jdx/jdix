use super::*;
use mise_pkg_brew::{BottleInput, install_pair_linux_x86_64};
use object::elf;
use serde_json::{Value, json};

// ELF64 with one load segment, a dynamic segment and two strings. Never run.
fn shared_library(soname: &str, needed: &str) -> Vec<u8> {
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
            "changed_files":[], "linkage_files":[format!("lib/lib{name}.so")]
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
    let install = || install_pair_linux_x86_64(dep.input(), app.input(), (2, 39), &prefix);
    let pair = install().unwrap();
    assert!(install().is_err());
    assert_eq!(pair.prefix, prefix);
    for (name, soname) in [("dep", "libdep.so.1"), ("app", "libapp.so.1")] {
        assert!(
            prefix
                .join(format!("opt/{name}/include/{name}.h"))
                .is_file()
        );
        let lib = prefix.join("lib").join(soname);
        assert!(lib.is_file());
        assert!(pair.cc_args.contains(&lib.into_os_string()));
    }
    assert!(pair.cc_args.contains(&prefix.join("lib").into_os_string()));
    assert!(
        pair.cc_args
            .iter()
            .any(|s| s == "-Wl,--push-state,--no-as-needed")
    );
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
            install_pair_linux_x86_64(dep.input(), app.input(), (2, 39), &prefix).is_err(),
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
        assert!(install_pair_linux_x86_64(a, b, (2, 39), &prefix).is_err());
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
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
        ("dep.h", good),
        ("app.h", wrong_arch),
        ("app.h", shared_library("libapp.so.1", "libdep.so.2")),
        ("app.h", shared_library("libapp.so.1", "libc.so.6")),
        ("app.h", shared_library("libdep.so.1", "libdep.so.1")),
        ("app.h", shared_library("lib../bad.so", "libdep.so.1")),
    ] {
        let app = Fixture::new("app", header, &elf, record());
        assert!(install_pair_linux_x86_64(dep.input(), app.input(), (2, 39), &prefix).is_err());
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
    let mut index: Value = serde_json::from_slice(&leaf.index).unwrap();
    let encoded = &mut index["manifests"][0]["annotations"]["sh.brew.tab"];
    let mut tab: Value = serde_json::from_str(encoded.as_str().unwrap()).unwrap();
    for field in ["linkage_files", "binary_relocation_files"] {
        tab.as_object_mut().unwrap().remove(field);
    }
    *encoded = tab.to_string().into();
    leaf.index = serde_json::to_vec(&index).unwrap();
    leaf.pin = sha256(&leaf.index);
    assert!(install_pair_linux_x86_64(leaf.input(), app.input(), (2, 39), &prefix).is_err());
    leaf.bottle.cellar = Cellar::AnySkipRelocation;
    install_pair_linux_x86_64(leaf.input(), app.input(), (2, 39), &prefix).unwrap();
}
