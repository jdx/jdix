#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Apple silicon bottles. Metadata checks run on every host. Installation
//! needs macOS, and the end-to-end test compiles its own synthetic library.
use flate2::{Compression, write::GzEncoder};
use mise_pkg_brew::{Bottle, GroupLock, Index, PinnedManifest, Target};
use mise_pkg_core::{Availability, PackageRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{fs, io};
use tar::{Builder, EntryType, Header};

const TAG: &str = "arm64_sequoia";
const SEQUOIA: Target = Target::MacOsArm64 { major: 15 };

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn append(builder: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, content: &[u8]) {
    let mut header = Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o444);
    header.set_cksum();
    builder
        .append_data(&mut header, format!("zlib/1.4/{path}"), content)
        .unwrap();
}

fn archive(dylib: &[u8]) -> Vec<u8> {
    let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    append(&mut builder, "include/zlib.h", b"int zlib_answer(void);\n");
    append(
        &mut builder,
        "lib/pkgconfig/zlib.pc",
        b"prefix=@@HOMEBREW_CELLAR@@/zlib/1.4\nName: zlib\nDescription: Synthetic\nVersion: 1.4\nLibs: -L${prefix}/lib -lz\nCflags: -I${prefix}/include\n",
    );
    append(&mut builder, "lib/libz.1.dylib", dylib);
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_link_name("libz.1.dylib").unwrap();
    header.set_cksum();
    builder
        .append_data(&mut header, "zlib/1.4/lib/libz.dylib", io::empty())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

fn manifest(archive: &[u8], linkage: &[&str], platform: Value) -> Vec<u8> {
    let tab = json!({
        "arch": "arm64",
        "runtime_dependencies": [],
        "binary_relocation_files": [],
        "linkage_files": linkage,
        "changed_files": ["lib/pkgconfig/zlib.pc"]
    });
    serde_json::to_vec(&json!({
        "annotations": {
            "org.opencontainers.image.title": "zlib",
            "org.opencontainers.image.version": "1.4",
            "org.opencontainers.image.ref.name": "1.4"
        },
        "manifests": [{
            "platform": platform,
            "annotations": {
                "org.opencontainers.image.ref.name": format!("1.4.{TAG}"),
                "sh.brew.bottle.digest": sha256(archive),
                "sh.brew.bottle.size": archive.len().to_string(),
                "sh.brew.tab": tab.to_string()
            }
        }]
    }))
    .unwrap()
}

fn sequoia() -> Value {
    json!({"os": "darwin", "architecture": "arm64", "os.version": "macOS 15.8"})
}

fn index(archive: &[u8]) -> Index {
    let digest = sha256(archive);
    let formula = json!([{
        "name": "zlib",
        "versions": {"stable": "1.4"},
        "revision": 0,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": [],
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {"rebuild": 0, "files": {(TAG): {
            "cellar": ":any",
            "url": format!("https://ghcr.io/v2/homebrew/core/zlib/blobs/sha256:{digest}"),
            "sha256": digest
        }}}}
    }]);
    Index::from_reader(formula.to_string().as_bytes()).unwrap()
}

fn request() -> [PackageRequest; 1] {
    [PackageRequest {
        name: "zlib".into(),
        version: "*".into(),
        outputs: vec![],
    }]
}

fn lock(index: &Index, target: Target, manifest: &[u8]) -> io::Result<Availability<GroupLock>> {
    let digest = sha256(manifest);
    index.lock(&request(), target, |_| {
        Ok(PinnedManifest {
            sha256: &digest,
            bytes: manifest,
        })
    })
}

#[test]
fn locks_older_release_bottles_for_newer_macos_targets() {
    let archive = archive(b"not inspected while locking");
    let index = index(&archive);
    let manifest = manifest(&archive, &["lib/libz.1.dylib"], sequoia());
    for major in [15, 26, 27] {
        let target = Target::MacOsArm64 { major };
        let Availability::Available(lock) = lock(&index, target, &manifest).unwrap() else {
            panic!("expected a lock for macOS {major}")
        };
        // The lock names the target's own release, not the bottle's.
        assert_eq!(Some(lock.tag.clone()), target.tag());
        let pin = |_: &Bottle| {
            Ok(PinnedManifest {
                sha256: &lock.bottles[0].manifest_sha256,
                bytes: &manifest,
            })
        };
        let plan = lock.verify(&index, &request(), target, pin).unwrap();
        assert_eq!(plan[0].tag, TAG);
        // A lock never moves to another release, older or newer.
        let other = Target::MacOsArm64 { major: 14 };
        assert!(lock.verify(&index, &request(), other, pin).is_err());
    }
    for target in [
        Target::MacOsArm64 { major: 14 },
        Target::MacOsArm64 { major: 16 },
        Target::LinuxX86_64 { glibc: (2, 39) },
    ] {
        assert!(matches!(
            lock(&index, target, &manifest).unwrap(),
            Availability::Unsupported(_)
        ));
    }
}

#[test]
fn rejects_manifests_for_another_platform_or_release() {
    let archive = archive(b"not inspected while locking");
    let index = index(&archive);
    for platform in [
        json!({"os": "linux", "architecture": "arm64", "os.version": "macOS 15.8"}),
        json!({"os": "darwin", "architecture": "amd64", "os.version": "macOS 15.8"}),
        json!({"os": "darwin", "architecture": "arm64", "os.version": "macOS 26"}),
        json!({"os": "darwin", "architecture": "arm64"}),
    ] {
        let manifest = manifest(&archive, &["lib/libz.1.dylib"], platform);
        assert!(lock(&index, SEQUOIA, &manifest).is_err());
    }
}

fn private_prefix(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let parent = dir.canonicalize().unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    parent.join("private")
}

#[cfg(not(target_os = "macos"))]
#[test]
fn installation_requires_a_macos_host() {
    let archive = archive(b"\xcf\xfa\xed\xfe");
    let manifest = manifest(&archive, &["lib/libz.1.dylib"], sequoia());
    let Availability::Available(plan) = index(&archive).plan_for(SEQUOIA, &request()).unwrap()
    else {
        panic!("expected a plan")
    };
    let dir = tempfile::tempdir().unwrap();
    let prefix = private_prefix(dir.path());
    let err = plan[0]
        .install(&sha256(&manifest), &manifest, &archive, SEQUOIA, &prefix)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    // Refused before publication: no lock or stage in the parent either.
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod host {
    use super::*;
    use std::process::Command;

    const INSTALL_NAME: &str = "@@HOMEBREW_PREFIX@@/opt/zlib/lib/libz.1.dylib";

    fn cc(dir: &Path, args: &[&str], source: &str, output: &str) -> PathBuf {
        let file = dir.join(format!("{output}.c"));
        fs::write(&file, source).unwrap();
        let path = dir.join(output);
        let status = Command::new("/usr/bin/cc")
            .args(["-arch", "arm64", "-mmacosx-version-min=15.0"])
            .args(args)
            .arg("-o")
            .arg(&path)
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    // The linker signs the library ad hoc, as Homebrew's bottles are.
    fn dylib(dir: &Path) -> Vec<u8> {
        let path = cc(
            dir,
            &["-dynamiclib", "-install_name", INSTALL_NAME],
            "int zlib_answer(void) { return 42; }\n",
            "libz.1.dylib",
        );
        fs::read(path).unwrap()
    }

    #[test]
    fn installs_a_signed_relocatable_library_that_a_program_can_load() {
        let build = tempfile::tempdir().unwrap();
        let archive = archive(&dylib(build.path()));
        let index = index(&archive);
        let manifest = manifest(&archive, &["lib/libz.1.dylib"], sequoia());
        let Availability::Available(lock) = lock(&index, SEQUOIA, &manifest).unwrap() else {
            panic!("expected a lock")
        };
        let pin = |_: &Bottle| {
            Ok(PinnedManifest {
                sha256: &lock.bottles[0].manifest_sha256,
                bytes: &manifest,
            })
        };
        let dir = tempfile::tempdir().unwrap();
        let prefix = private_prefix(dir.path());
        let digest = lock
            .install(&index, &request(), SEQUOIA, pin, |_| Ok(&archive), &prefix)
            .unwrap();
        lock.validate(SEQUOIA, &prefix, &digest).unwrap();
        let other = Target::MacOsArm64 { major: 26 };
        assert!(lock.validate(other, &prefix, &digest).is_err());

        let lib = prefix.join("opt/zlib/lib");
        let installed = fs::read(lib.join("libz.1.dylib")).unwrap();
        let contains = |needle: &[u8]| installed.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"@rpath/libz.1.dylib\0"));
        assert!(!contains(b"@@HOMEBREW"));
        let pc = fs::read_to_string(lib.join("pkgconfig/zlib.pc")).unwrap();
        assert!(pc.starts_with("prefix=${pcfiledir}/../..\n"));
        let verify = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(lib.join("libz.1.dylib"))
            .status()
            .unwrap();
        assert!(verify.success());

        // Link through the alias and load through the search path, as a
        // consumer of `runtime_dirs` would. A bad signature kills the program.
        let include = prefix.join("opt/zlib/include");
        let program = cc(
            build.path(),
            &[
                "-I",
                include.to_str().unwrap(),
                "-L",
                lib.to_str().unwrap(),
                "-lz",
                &format!("-Wl,-rpath,{}", lib.display()),
            ],
            "#include <zlib.h>\nint main(void) { return zlib_answer() == 42 ? 0 : 1; }\n",
            "program",
        );
        let status = Command::new(program).env_clear().status().unwrap();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn rejects_unlisted_or_newer_libraries_without_publishing() {
        let build = tempfile::tempdir().unwrap();
        let archive = archive(&dylib(build.path()));
        let plan = |target| match index(&archive).plan_for(target, &request()).unwrap() {
            Availability::Available(plan) => plan,
            Availability::Unsupported(reason) => panic!("{reason}"),
        };
        let dir = tempfile::tempdir().unwrap();
        let prefix = private_prefix(dir.path());
        // A valid bottle never installs for a release without a tag of its
        // own, just as such a release cannot be locked.
        let listed = manifest(&archive, &["lib/libz.1.dylib"], sequoia());
        let untagged = Target::MacOsArm64 { major: 16 };
        assert!(
            plan(SEQUOIA)[0]
                .install(&sha256(&listed), &listed, &archive, untagged, &prefix)
                .is_err()
        );
        let unlisted = manifest(&archive, &[], sequoia());
        assert!(
            plan(SEQUOIA)[0]
                .install(&sha256(&unlisted), &unlisted, &archive, SEQUOIA, &prefix)
                .is_err()
        );
        // A bottle that needs a newer macOS than its tag claims cannot load.
        let newer = cc(
            build.path(),
            &[
                "-dynamiclib",
                "-install_name",
                INSTALL_NAME,
                "-mmacosx-version-min=26.0",
            ],
            "int zlib_answer(void) { return 42; }\n",
            "libz.1.dylib",
        );
        let archive = super::archive(&fs::read(newer).unwrap());
        let manifest = manifest(&archive, &["lib/libz.1.dylib"], sequoia());
        let Availability::Available(plan) = index(&archive).plan_for(SEQUOIA, &request()).unwrap()
        else {
            panic!("expected a plan")
        };
        assert!(
            plan[0]
                .install(&sha256(&manifest), &manifest, &archive, SEQUOIA, &prefix)
                .is_err()
        );
        assert!(!prefix.exists());
    }

    /// One formula of a pair: its bottle, pinned OCI index and archive.
    struct Part {
        bottle: Bottle,
        manifest: Vec<u8>,
        manifest_sha256: String,
        archive: Vec<u8>,
    }

    impl Part {
        fn new(name: &str, dylib: &[u8], runtime_dependencies: Value) -> Self {
            let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
            let mut add = |path: String, content: &[u8]| {
                let mut header = Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o444);
                header.set_cksum();
                builder.append_data(&mut header, path, content).unwrap();
            };
            add(
                format!("{name}/1.4/include/{name}.h"),
                b"int answer(void);\n",
            );
            add(format!("{name}/1.4/lib/lib{name}.1.dylib"), dylib);
            let archive = builder.into_inner().unwrap().finish().unwrap();
            let tab = json!({
                "arch": "arm64",
                "runtime_dependencies": runtime_dependencies,
                "binary_relocation_files": [],
                "linkage_files": [format!("lib/lib{name}.1.dylib")],
                "changed_files": []
            });
            let manifest = serde_json::to_vec(&json!({
                "annotations": {
                    "org.opencontainers.image.title": name,
                    "org.opencontainers.image.version": "1.4",
                    "org.opencontainers.image.ref.name": "1.4"
                },
                "manifests": [{
                    "platform": sequoia(),
                    "annotations": {
                        "org.opencontainers.image.ref.name": format!("1.4.{TAG}"),
                        "sh.brew.bottle.digest": sha256(&archive),
                        "sh.brew.bottle.size": archive.len().to_string(),
                        "sh.brew.tab": tab.to_string()
                    }
                }]
            }))
            .unwrap();
            let digest = sha256(&archive);
            let bottle = Bottle {
                name: name.into(),
                version: "1.4".into(),
                revision: 0,
                rebuild: 0,
                tag: TAG.into(),
                url: format!("https://ghcr.io/v2/homebrew/core/{name}/blobs/sha256:{digest}"),
                sha256: digest,
                cellar: mise_pkg_brew::Cellar::Any,
                dependencies: vec![],
            };
            Self {
                bottle,
                manifest_sha256: sha256(&manifest),
                manifest,
                archive,
            }
        }

        fn input(&self) -> mise_pkg_brew::BottleInput<'_> {
            mise_pkg_brew::BottleInput {
                bottle: &self.bottle,
                manifest_sha256: &self.manifest_sha256,
                manifest: &self.manifest,
                archive: &self.archive,
            }
        }

        fn formula(&self) -> Value {
            json!({
                "name": self.bottle.name,
                "versions": {"stable": "1.4"},
                "revision": 0,
                "disabled": false,
                "post_install_defined": false,
                "dependencies": self.bottle.dependencies,
                "uses_from_macos": [],
                "aliases": [],
                "bottle": {"stable": {"rebuild": 0, "files": {(TAG): {
                    "cellar": ":any",
                    "url": self.bottle.url,
                    "sha256": self.bottle.sha256
                }}}}
            })
        }
    }

    /// A dependency and a consumer that loads it through its Homebrew path,
    /// as `brew` builds them. `links` controls whether the consumer links it.
    fn pair(dir: &Path, links: bool) -> (Part, Part) {
        let dep = cc(
            dir,
            &[
                "-dynamiclib",
                "-install_name",
                "@@HOMEBREW_PREFIX@@/opt/dep/lib/libdep.1.dylib",
            ],
            "int dep_value(void) { return 41; }\n",
            "libdep.1.dylib",
        );
        let dep_path = dep.to_str().unwrap();
        let (source, args) = if links {
            (
                "int dep_value(void);\nint answer(void) { return dep_value() + 1; }\n",
                vec![dep_path],
            )
        } else {
            ("int answer(void) { return 42; }\n", vec![])
        };
        let mut flags = vec![
            "-dynamiclib",
            "-install_name",
            "@@HOMEBREW_PREFIX@@/opt/app/lib/libapp.1.dylib",
        ];
        flags.extend(args);
        let app = cc(dir, &flags, source, "libapp.1.dylib");
        let dep = Part::new("dep", &fs::read(dep).unwrap(), json!([]));
        let record = json!([{
            "full_name": "dep",
            "version": "1.4",
            "pkg_version": "1.4",
            "revision": 0,
            "bottle_rebuild": 0,
            "declared_directly": true
        }]);
        let mut app = Part::new("app", &fs::read(app).unwrap(), record);
        app.bottle.dependencies = vec!["dep".into()];
        (dep, app)
    }

    #[test]
    fn installs_a_linked_pair_that_a_program_can_load() {
        let build = tempfile::tempdir().unwrap();
        let (dep, app) = pair(build.path(), true);
        let dir = tempfile::tempdir().unwrap();
        let prefix = private_prefix(dir.path());
        let installed =
            mise_pkg_brew::install_pair(dep.input(), app.input(), SEQUOIA, &prefix).unwrap();
        let lib = prefix.join("lib");
        for leaf in ["libapp.1.dylib", "libdep.1.dylib"] {
            let bytes = fs::read(lib.join(leaf)).unwrap();
            assert!(!bytes.windows(10).any(|w| w == b"@@HOMEBREW"));
            let verify = Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(lib.join(leaf))
                .status()
                .unwrap();
            assert!(verify.success());
        }
        let app_bytes = fs::read(lib.join("libapp.1.dylib")).unwrap();
        assert!(
            app_bytes
                .windows(22)
                .any(|w| w == b"@rpath/libdep.1.dylib\0")
        );

        // The consumer finds its dependency through the program's search path.
        let source = build.path().join("pair.c");
        fs::write(
            &source,
            "#include <app.h>\nint main(void) { return answer() == 42 ? 0 : 1; }\n",
        )
        .unwrap();
        let program = build.path().join("pair");
        let status = Command::new("/usr/bin/cc")
            .args(["-arch", "arm64", "-mmacosx-version-min=15.0", "-o"])
            .arg(&program)
            .arg(&source)
            .args(&installed.cc_args)
            .status()
            .unwrap();
        assert!(status.success());
        let status = Command::new(&program).env_clear().status().unwrap();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn locks_installs_and_validates_a_pair_as_a_group() {
        let build = tempfile::tempdir().unwrap();
        let (dep, app) = pair(build.path(), true);
        let index =
            Index::from_reader(json!([dep.formula(), app.formula()]).to_string().as_bytes())
                .unwrap();
        let requests = [PackageRequest {
            name: "app".into(),
            version: "*".into(),
            outputs: vec![],
        }];
        let part = |bottle: &Bottle| if bottle.name == "dep" { &dep } else { &app };
        let pin = |bottle: &Bottle| {
            let part = part(bottle);
            Ok(PinnedManifest {
                sha256: &part.manifest_sha256,
                bytes: &part.manifest,
            })
        };
        let Availability::Available(lock) = index.lock(&requests, SEQUOIA, pin).unwrap() else {
            panic!("expected a pair lock")
        };
        assert_eq!(lock.bottles.len(), 2);
        let dir = tempfile::tempdir().unwrap();
        let prefix = private_prefix(dir.path());
        let digest = lock
            .install(
                &index,
                &requests,
                SEQUOIA,
                pin,
                |bottle| Ok(&part(bottle).archive),
                &prefix,
            )
            .unwrap();
        lock.validate(SEQUOIA, &prefix, &digest).unwrap();
        assert!(prefix.join("lib/libapp.1.dylib").is_file());
        assert!(prefix.join("lib/libdep.1.dylib").is_file());
    }

    #[test]
    fn rejects_a_consumer_that_does_not_load_its_dependency() {
        let build = tempfile::tempdir().unwrap();
        let (dep, app) = pair(build.path(), false);
        let dir = tempfile::tempdir().unwrap();
        let prefix = private_prefix(dir.path());
        assert!(mise_pkg_brew::install_pair(dep.input(), app.input(), SEQUOIA, &prefix).is_err());
        assert!(!prefix.exists());
    }
}
