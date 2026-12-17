use super::*;
use mise_pkg_brew::{Index, PinnedManifest};
use mise_pkg_core::{Availability, PackageRequest};
use serde_json::{Value, json};

struct Leaf {
    formula: Value,
    archive: Vec<u8>,
    manifest: Vec<u8>,
    pin: String,
}

impl Leaf {
    fn new(name: &str, tag: &str, extra: Option<(&str, &[u8])>) -> Self {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut add = |path: &str, bytes: &[u8]| {
            append_file(&mut builder, &format!("{name}/1.4/{path}"), bytes);
        };
        add(&format!("include/common/{name}.h"), b"header");
        add(&format!("lib/lib{name}.a"), b"archive");
        let pc = format!("lib/pkgconfig/{name}.pc");
        add(&pc,format!("prefix=@@HOMEBREW_PREFIX@@/opt/{name}\nName: {name}\nLibs: -L${{prefix}}/lib -l{name}\n").as_bytes());
        if let Some((path, data)) = extra {
            add(path, data);
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let mut bottle = bottle(&archive);
        bottle.name = name.into();
        bottle.url = bottle.url.replace("/zlib/", &format!("/{name}/"));
        let mut formula = formula(&bottle);
        let mut oci: Value = serde_json::from_slice(&manifest(&archive, &[], "2.39")).unwrap();
        oci["annotations"]["org.opencontainers.image.title"] = name.into();
        let entry = &mut oci["manifests"][0];
        let arch = if tag == TAG {
            "x86_64"
        } else {
            let files = formula["bottle"]["stable"]["files"]
                .as_object_mut()
                .unwrap();
            let file = files.remove(TAG).unwrap();
            files.insert(tag.into(), file);
            entry["platform"] =
                json!({"os":"darwin","architecture":"arm64","os.version":"macOS 15.8"});
            "arm64"
        };
        let a = &mut entry["annotations"];
        a["org.opencontainers.image.ref.name"] = format!("1.4.{tag}").into();
        a["sh.brew.tab"] =
            json!({"arch":arch, "runtime_dependencies":[], "binary_relocation_files":[],
            "changed_files":[pc], "linkage_files":[]})
            .to_string()
            .into();
        let manifest = serde_json::to_vec(&oci).unwrap();
        Self {
            formula,
            archive,
            pin: sha256(&manifest),
            manifest,
        }
    }

    fn pinned(&self) -> PinnedManifest<'_> {
        PinnedManifest {
            sha256: &self.pin,
            bytes: &self.manifest,
        }
    }
}

fn plan(leaves: &[Leaf]) -> (Index, Vec<PackageRequest>) {
    let entries: Vec<_> = leaves.iter().map(|l| &l.formula).collect();
    let requests = entries
        .iter()
        .map(|f| request(f["name"].as_str().unwrap()))
        .collect();
    (
        Index::from_reader(serde_json::to_vec(&entries).unwrap().as_slice()).unwrap(),
        requests,
    )
}

fn leaf<'a>(leaves: &'a [Leaf], b: &Bottle) -> &'a Leaf {
    leaves.iter().find(|l| l.formula["name"] == b.name).unwrap()
}

fn install(leaves: &[Leaf], target: Target, prefix: &Path) -> io::Result<()> {
    let (index, requests) = plan(leaves);
    let pins = |b: &Bottle| Ok(leaf(leaves, b).pinned());
    let Availability::Available(lock) = index.lock(&requests, target, pins)? else {
        panic!("expected independent group")
    };
    assert!(lock.agrees_with_index(&index, &requests)?);
    let digest = lock.install(
        &index,
        &requests,
        target,
        pins,
        |b| Ok(&leaf(leaves, b).archive),
        prefix,
    )?;
    lock.validate(target, prefix, &digest)?;
    for req in requests {
        let path = prefix
            .join("opt")
            .join(&req.name)
            .join(format!("lib/pkgconfig/{}.pc", req.name));
        assert!(fs::read_to_string(path)?.starts_with("prefix=${pcfiledir}/../..\n"));
    }
    fs::write(prefix.join("opt/alpha/include/common/alpha.h"), "changed")?;
    assert!(lock.validate(target, prefix, &digest).is_err());
    Ok(())
}

#[test]
fn publishes_four_leaves_with_relocated_modules_and_a_single_receipt() {
    let dir = tempdir().unwrap();
    let elf = pair::shared_library("libalpha.so.1", "libc.so.6");
    let leaves = [
        Leaf::new("alpha", TAG, Some(("lib/libalpha.so.1", &elf))),
        Leaf::new("beta", TAG, None),
        Leaf::new("gamma", TAG, None),
        Leaf::new("delta", TAG, None),
    ];
    install(
        &leaves,
        linux(39),
        &secure_prefix(&dir.path().canonicalize().unwrap()),
    )
    .unwrap();
}

#[test]
fn apple_silicon_leaves_replay_an_older_bottle_tag() {
    let leaves = ["alpha", "beta"].map(|name| Leaf::new(name, "arm64_sequoia", None));
    let target = Target::MacOsArm64 { major: 26 };
    let (index, requests) = plan(&leaves);
    let pins = |b: &Bottle| Ok(leaf(&leaves, b).pinned());
    let Availability::Available(lock) = index.lock(&requests, target, pins).unwrap() else {
        panic!("expected a group")
    };
    assert_eq!(lock.tag, "arm64_tahoe");
    let replay = lock.verify(&index, &requests, target, pins).unwrap();
    assert_eq!(replay.len(), 2);
    assert!(replay.iter().all(|b| b.tag == "arm64_sequoia"));
    #[cfg(target_os = "macos")]
    {
        let dir = tempdir().unwrap();
        install(
            &leaves,
            target,
            &secure_prefix(&dir.path().canonicalize().unwrap()),
        )
        .unwrap();
    }
}

#[test]
fn no_partial_prefix_on_collision_or_invalid_last_archive() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(&dir.path().canonicalize().unwrap());
    mise_pkg_brew::check_prefix(&prefix).unwrap();
    let wrong = pair::shared_library("libmissing.so.1", "libc.so.6");
    for (path, data) in [
        ("include/common/alpha.h", b"collision".as_slice()),
        ("lib/pkgconfig/alpha.pc", b"collision"),
        ("lib/libalpha.a", b"collision"),
        ("lib/libalpha.so", b"collision"),
        ("lib/libc.so.6", b"host alias"),
        ("share/pkgconfig/alpha.pc", b"collision"),
        ("lib/libbeta.so", wrong.as_slice()),
    ] {
        let leaves = [
            Leaf::new("alpha", TAG, None),
            Leaf::new("beta", TAG, Some((path, data))),
        ];
        assert!(install(&leaves, linux(39), &prefix).is_err(), "{path}");
        assert!(!prefix.exists());
    }
    let mut leaves = ["alpha", "beta"].map(|name| Leaf::new(name, TAG, None));
    leaves[1].archive[0] ^= 1;
    assert_eq!(
        install(&leaves, linux(39), &prefix)
            .unwrap_err()
            .to_string(),
        "bottle size or digest mismatch"
    );
    assert!(!prefix.exists());
}

#[test]
fn declines_oversized_and_mixed_groups_before_looking_up_pins() {
    let mut leaves =
        ["alpha", "beta", "gamma", "delta", "epsilon"].map(|name| Leaf::new(name, TAG, None));
    for mixed in [false, true] {
        if mixed {
            leaves[4].formula["dependencies"] = json!(["alpha"]);
        }
        let (index, requests) = plan(&leaves);
        let roots = if mixed { &requests[3..] } else { &requests[..] };
        assert!(matches!(
            index
                .lock(roots, linux(39), |_| panic!("unexpected pin"))
                .unwrap(),
            Availability::Unsupported(_)
        ));
    }
}
