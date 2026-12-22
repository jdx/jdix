use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

const APP: &str = "/nix/store/cccccccccccccccccccccccccccccccc-app";
const LIB: &str = "/nix/store/dddddddddddddddddddddddddddddddd-lib";
const LINK: &str = "/nix/store/ffffffffffffffffffffffffffffffff-link";
const DRV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-app.drv";
const OTHER: &str = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-other";

/// The NAR hash of the synthetic file `hi\n`, as Nix 2.36.0 reports it.
const HI: &str = "sha256:1xmr8jicvzszfzpz46g37mlpvbzjl2wpwvl2b05psipssyp1sm8h";

fn object(path: &str, at: &Path, references: &[&str]) -> LocalObject {
    LocalObject {
        store_path: path.into(),
        nar_hash: nar_hash(at),
        path: at.into(),
        references: references.iter().map(|r| (*r).to_owned()).collect(),
    }
}

fn nar_hash(at: &Path) -> String {
    let digest = crate::output::nar_digest::<Sha256>(at).unwrap();
    crate::derivation::store::nix32(&digest.into())
}

fn closure(objects: impl IntoIterator<Item = LocalObject>) -> BTreeMap<String, LocalObject> {
    objects
        .into_iter()
        .map(|o| (o.store_path[STORE.len()..].to_owned(), o))
        .collect()
}

/// `app` refers to itself, `lib` and `link`, which refers to `lib`.
fn sample(root: &Path) -> BTreeMap<String, LocalObject> {
    for (name, text) in [("app", "app"), ("lib", "library"), ("link", "a link")] {
        fs::write(root.join(name), text).unwrap();
    }
    closure([
        object(APP, &root.join("app"), &[LIB, APP, LINK]),
        object(LIB, &root.join("lib"), &[]),
        object(LINK, &root.join("link"), &[LIB]),
    ])
}

fn names(objects: &BTreeMap<String, LocalObject>) -> BTreeSet<String> {
    objects.keys().cloned().collect()
}

fn graphs(entries: &[(&str, &[&str])]) -> Graphs {
    entries
        .iter()
        .map(|(name, paths)| {
            let objects = paths.iter().map(|p| p[STORE.len()..].to_owned());
            ((*name).to_owned(), objects.collect())
        })
        .collect()
}

fn message<T: std::fmt::Debug>(result: Result<T, BuildError>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn pairs_name_files_and_objects_as_in_nix() {
    for empty in ["", " \t\r\n"] {
        assert!(parse(empty).unwrap().is_empty());
    }
    // Every separator Nix accepts, paths below an object, and a repeated
    // name, whose last path wins.
    assert_eq!(
        parse(&format!(
            "a {LIB}\nb\t{APP}/bin/../x \r c {LIB}/ a {LINK} env-vars {LIB}"
        ))
        .unwrap(),
        graphs(&[
            ("a", &[LINK]),
            ("b", &[APP]),
            ("c", &[LIB]),
            ("env-vars", &[LIB]),
        ])
    );
    let longest = "a".repeat(255);
    for name in ["a.b", "a-b", "a_b", "_a", "A", "a.", "a..", "out", &longest] {
        assert!(parse(&format!("{name} {LIB}")).is_ok(), "{name}");
    }
}

#[test]
fn bad_pairs_are_refused_by_name() {
    let too_long = "a".repeat(256);
    for name in [
        "0a",
        "a+b",
        "a?b",
        "a,b",
        "a/b",
        "../a",
        ".",
        "..",
        ".g",
        ".attrs.json",
        ".attrs.sh",
        ".attr-0",
        "-x",
        "a:b",
        "a=b",
        "é",
        "a\u{b}b",
        &too_long,
    ] {
        let error = message(parse(&format!("{name} {LIB}")));
        assert!(error.contains("file name"), "{name}: {error}");
    }
    assert!(message(parse(&format!("a {LIB} b"))).contains("odd number"));
    for path in [
        "/nix/store",
        "/nix/store/",
        "/nix//store/dddddddddddddddddddddddddddddddd-lib",
        "/nix/store/../store/dddddddddddddddddddddddddddddddd-lib",
        "dddddddddddddddddddddddddddddddd-lib",
        "/etc/passwd",
        "/nix/store/short-lib",
    ] {
        let error = message(parse(&format!("a {path}")));
        assert!(error.contains("not in the store"), "{path}: {error}");
    }
    // A pair that a later one replaces is still checked.
    assert!(message(parse(&format!("a /etc a {LIB}"))).contains("not in the store"));
    assert!(matches!(parse(&format!("a {DRV}")), Err(Unsupported(e)) if e.contains(DRV)));
    let many: String = (0..=MAX_GRAPHS).map(|i| format!("g{i} {LIB} ")).collect();
    assert!(matches!(parse(&many), Err(Unsupported(e)) if e.contains("graphs")));
}

fn structured(value: Value) -> Result<Graphs, BuildError> {
    parse_structured(&Map::from_iter([(ATTRIBUTE.to_owned(), value)]))
}

#[test]
fn structured_graphs_take_paths_and_nested_lists() {
    assert_eq!(
        structured(json!({
            "one": format!("{LIB}/lib"),
            "many": [LIB, [[APP], [], LIB]],
            "none": [[]],
            "any name/at all": LIB,
            ".attrs.json": LIB,
            "outputs": LIB,
            "outputChecks": LIB,
        }))
        .unwrap(),
        graphs(&[
            ("one", &[LIB]),
            ("many", &[APP, LIB]),
            ("none", &[]),
            ("any name/at all", &[LIB]),
            (".attrs.json", &[LIB]),
            ("outputs", &[LIB]),
            ("outputChecks", &[LIB]),
        ])
    );
    // Nix ignores the attribute when it is not a set.
    for ignored in [
        json!({}),
        json!(null),
        json!(false),
        json!(true),
        json!(1),
        json!("graph"),
        json!(["graph", LIB]),
    ] {
        assert!(structured(ignored).unwrap().is_empty());
    }
    assert!(parse_structured(&Map::new()).unwrap().is_empty());
}

#[test]
fn bad_structured_graphs_are_refused_by_name() {
    for value in [
        json!(null),
        json!(1),
        json!(true),
        json!({ "path": LIB }),
        json!([LIB, null]),
        json!([[LIB, [{}]]]),
    ] {
        let error = message(structured(json!({ "graph": value })));
        assert!(error.contains(".graph is not a path"), "{error}");
    }
    assert!(message(structured(json!({"graph": "/etc"}))).contains("not in the store"));
    assert!(matches!(structured(json!({"graph": [DRV]})), Err(Unsupported(e)) if e.contains(DRV)));
    // It is unknown whether Nix checks outputs by the graph or the attribute.
    let checks = json!({ ATTRIBUTE: {"outputChecks": LIB}, "outputChecks": {} });
    assert!(matches!(
        parse_structured(checks.as_object().unwrap()),
        Err(Unsupported(e)) if e.contains("named outputChecks")
    ));
}

#[test]
fn graphs_stay_inside_the_input_closure() {
    let tmp = tempfile::tempdir().unwrap();
    let mut objects = sample(tmp.path());
    let app = [&APP[STORE.len()..]];
    // Transitive inputs count. An object mounted only for the sandbox, or
    // not mounted at all, does not.
    check(&graphs(&[("g", &[LIB, LINK])]), &objects, app).unwrap();
    for (path, roots) in [(OTHER, app), (APP, [&LINK[STORE.len()..]])] {
        let error = message(check(&graphs(&[("g", &[path])]), &objects, roots));
        assert!(
            error.contains(path) && error.contains("not in the input closure"),
            "{error}"
        );
    }
    // Nix would add the outputs of a recipe anywhere in the closure.
    fs::write(tmp.path().join("drv"), "recipe").unwrap();
    objects.extend(closure([object(DRV, &tmp.path().join("drv"), &[])]));
    let lib = objects.get_mut(&LIB[STORE.len()..]).unwrap();
    lib.references.insert(DRV.into());
    assert!(matches!(
        check(&graphs(&[("g", &[APP])]), &objects, app),
        Err(Unsupported(e)) if e.contains(DRV)
    ));
}

#[test]
fn graphs_are_bounded() {
    let path = |index: usize| format!("/nix/store/{index:032}-object");
    let chain = |count: usize| {
        closure((0..count).map(|index| {
            LocalObject {
                store_path: path(index),
                nar_hash: HI.into(),
                path: "/unread".into(),
                references: (index + 1 < count)
                    .then(|| path(index + 1))
                    .into_iter()
                    .collect(),
            }
        }))
    };
    let first = path(0);
    let roots = [&first[STORE.len()..]];
    let one = graphs(&[("g", &[&first])]);
    check(&one, &chain(MAX_OBJECTS), roots).unwrap();
    assert!(matches!(
        check(&one, &chain(MAX_OBJECTS + 1), roots),
        Err(Unsupported(e)) if e.contains("objects")
    ));
    // The size counts every graph, since each has its own copy.
    let copies: Graphs = (0..32)
        .map(|index| (format!("g{index}"), one["g"].clone()))
        .collect();
    assert!(matches!(
        check(&copies, &chain(MAX_OBJECTS), roots),
        Err(Unsupported(e)) if e.contains("bytes")
    ));
}

#[test]
fn files_have_the_format_of_nix() {
    let tmp = tempfile::tempdir().unwrap();
    let mut objects = sample(tmp.path());
    // The file form holds nothing that needs the objects themselves.
    fs::remove_file(tmp.path().join("app")).unwrap();
    objects.values_mut().for_each(|o| o.path = "/unread".into());
    assert_eq!(
        files(&graphs(&[("app", &[APP]), ("lib", &[LIB])]), &objects).unwrap(),
        [
            (
                "app".to_owned(),
                format!("{APP}\n\n3\n{APP}\n{LIB}\n{LINK}\n{LIB}\n\n0\n{LINK}\n\n1\n{LIB}\n")
            ),
            ("lib".to_owned(), format!("{LIB}\n\n0\n")),
        ]
    );
}

#[test]
fn values_have_the_fields_of_nix() {
    let tmp = tempfile::tempdir().unwrap();
    let objects = sample(tmp.path());
    let size = |name: &str| crate::output::nar_size(&tmp.path().join(name)).unwrap();
    let (app, lib, link) = (size("app"), size("lib"), size("link"));
    let entry = |path: &str, nar: u64, closure: u64, references: &[&str]| {
        json!({
            "closureSize": closure,
            "narHash": objects[&path[STORE.len()..]].nar_hash,
            "narSize": nar,
            "path": path,
            "references": references,
            "valid": true,
        })
    };
    let values = values(
        &graphs(&[("all", &[APP, LIB]), ("link", &[LINK]), ("none", &[])]),
        &objects,
        &names(&objects),
    )
    .unwrap();
    let lib_entry = entry(LIB, lib, lib, &[]);
    let link_entry = entry(LINK, link, link + lib, &[LIB]);
    assert_eq!(
        Value::Object(values),
        json!({
            "all": [
                entry(APP, app, app + lib + link, &[APP, LIB, LINK]),
                lib_entry,
                link_entry,
            ],
            "link": [lib_entry, link_entry],
            "none": [],
        })
    );
}

/// Nix 2.36.0 recorded these for synthetic objects with the contents `hi\n`.
#[test]
fn content_addresses_match_nix() {
    let tmp = tempfile::tempdir().unwrap();
    let hi = tmp.path().join("hi");
    fs::write(&hi, "hi\n").unwrap();
    let flat = "sha256:1r3v22qkypccqifzbww5lrn6hf1chi23m6zzkyvb8bvg457nxslq";
    let nar_sha512 = "fixed:r:sha512:28z0zkd9vf0lpfdxx0wq0qj3852bj1x6d2jx73wknv7yighyzic0p3xsr1vwmc5zj0ismm9g3lqgczckyydyxrrifx1ljh4j5x44r1q";
    let flat_sha512 = "fixed:sha512:2n0zm9j591idxv29lvrybrcrgncih9hfdrk2sj3i36cby9pkqwhc3j1j4xr7mhjq8x0979n5wxc1nihq84iclh48zwnas3k882vp2np";
    for (path, address) in [
        ("aalzvdsbflxkj5v8vckpw1z51ss34if5-t", format!("text:{flat}")),
        (
            "l6g9l8c76q4a9gqr3g4g8jrdh2pb7bzc-p",
            format!("fixed:{flat}"),
        ),
        (
            "yp4yy9qhzdyjcpxrqbjyjm6rcrcmnn8c-p",
            format!("fixed:r:{HI}"),
        ),
        (
            "51vh0r7n2j6b36r8wn5zid4yv5sddj7d-flat-sha512",
            flat_sha512.into(),
        ),
        (
            "64fqc3jy6gzpl4a6g13gmbklg0jazalc-flat-sha1",
            "fixed:sha1:fd540npwk7x370s4s2jzpx74wf365jjm".into(),
        ),
        (
            "nf693v405zm62vd6qrm0ji4w4a8q2fj5-flat-md5",
            "fixed:md5:4yplxll7378zdi27ns7n4glkkn".into(),
        ),
        (
            "q8s1dkgicp9yfv0w5clfrqnd6x464d85-rec-512",
            nar_sha512.into(),
        ),
        (
            "w86rmygy5z4x0npqili0vmi6ihsj6caa-rec-1",
            "fixed:r:sha1:kj2lgi6kqfap560mmnz4hw91732dbxgv".into(),
        ),
        (
            "0108mdbz5a11fglwl3law1vy6b6n98g9-rec-md5",
            "fixed:r:md5:0y7a1qbv5kxcyhm2p3dmx6nkhk".into(),
        ),
    ] {
        let object = object(&format!("{STORE}{path}"), &hi, &[]);
        assert_eq!(object.nar_hash, HI);
        assert_eq!(
            Facts::read(&object, false).unwrap(),
            Facts {
                size: 120,
                address: Some(address),
            },
            "{path}"
        );
    }

    // A text file that refers to another object.
    let text = "/nix/store/aalzvdsbflxkj5v8vckpw1z51ss34if5-t";
    let path = "/nix/store/gjjyrrm6qvc5jhxfwl3xac1dmcf4bl17-t2";
    let to = tmp.path().join("to");
    fs::write(&to, format!("to {text}")).unwrap();
    let address = "text:sha256:11b6j3fjjyfjb0pa8gbdmicqvqfhwsjc7vrnbq7rjvsp9wwxwq72";
    let facts = Facts::read(&object(path, &to, &[text]), false).unwrap();
    assert_eq!((facts.size, facts.address.as_deref()), (160, Some(address)));

    // An executable is only addressed by its NAR.
    fs::set_permissions(&hi, fs::Permissions::from_mode(0o755)).unwrap();
    let path = "/nix/store/zpcin1mj0dvsadwym82zy7m8zrw15h29-e";
    let facts = Facts::read(&object(path, &hi, &[]), false).unwrap();
    let address = "fixed:r:sha256:19qdn6jdp9i45l6wvas7q9cljnjp1kgm84a9ci9pd247ncdcwnxm";
    assert_eq!((facts.size, facts.address.as_deref()), (152, Some(address)));
}

#[test]
fn an_undecided_content_address_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let objects = sample(tmp.path());
    let graph = graphs(&[("g", &[LIB])]);
    let lib = &LIB[STORE.len()..];
    assert!(matches!(
        values(&graph, &objects, &BTreeSet::new()),
        Err(Unsupported(e)) if e.contains(LIB) && e.contains("content-addressed")
    ));
    let known = BTreeSet::from([lib.to_owned()]);
    let entry = &values(&graph, &objects, &known).unwrap()["g"][0];
    assert_eq!(entry.get("ca"), None);
    // Only the objects of a graph have to be decided.
    let whole = graphs(&[("g", &[APP])]);
    assert!(values(&whole, &objects, &known).is_err());
}

#[test]
fn a_changed_object_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let objects = sample(tmp.path());
    fs::write(tmp.path().join("lib"), "LIBRARY").unwrap();
    let error = message(values(
        &graphs(&[("g", &[LINK])]),
        &objects,
        &names(&objects),
    ));
    assert!(
        error.contains(LIB) && error.contains("does not have its NAR hash"),
        "{error}"
    );
}

#[test]
fn a_private_store_layout_keeps_the_upstream_nar() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = &LIB[STORE.len()..];
    let create = |name: &str, links: &[(&str, &str)]| {
        let root = tmp.path().join(name);
        fs::create_dir_all(root.join("share/deep")).unwrap();
        fs::write(root.join("a-file"), "contents").unwrap();
        for (at, target) in links {
            symlink(target, root.join(at)).unwrap();
        }
        root
    };
    let upstream = create(
        "upstream",
        &[
            ("absolute", &format!("{LIB}/bin")),
            ("share/deep/absolute", LIB),
            ("share/sibling", &format!("../../{lib}/bin")),
            ("share/inside", "../a-file"),
            ("share/marked", "./deep"),
        ],
    );
    let private = create(
        "private",
        &[
            ("absolute", &format!("../{lib}/bin")),
            ("share/deep/absolute", &format!("../../../{lib}")),
            ("share/sibling", &format!("./../../{lib}/bin")),
            ("share/inside", "../a-file"),
            ("share/marked", "./deep"),
        ],
    );
    let expected = object(APP, &upstream, &[LIB]);
    let stored = LocalObject {
        path: private.clone(),
        ..expected.clone()
    };
    assert_ne!(nar_hash(&private), expected.nar_hash);
    let facts = Facts::read(&expected, true).unwrap();
    assert_eq!(facts.size, crate::output::nar_size(&upstream).unwrap());
    assert_eq!(Facts::read(&stored, true).unwrap(), facts);

    // An object that is itself a link.
    let (upstream, private) = (tmp.path().join("root"), tmp.path().join("private-root"));
    symlink(format!("{LIB}/bin/tool"), &upstream).unwrap();
    symlink(format!("{lib}/bin/tool"), &private).unwrap();
    let expected = object(LINK, &upstream, &[LIB]);
    let stored = LocalObject {
        path: private,
        ..expected.clone()
    };
    assert_eq!(
        Facts::read(&stored, true).unwrap(),
        Facts::read(&expected, true).unwrap()
    );

    // Any other link is a different object.
    fs::remove_file(&stored.path).unwrap();
    symlink(format!("{lib}/bin/other"), &stored.path).unwrap();
    assert!(message(Facts::read(&stored, true)).contains("does not have its NAR hash"));
}

#[test]
fn nar_hashes_decode() {
    assert_eq!(
        decode_nix32("sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73")
            .map(hex::encode)
            .as_deref(),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    let mut digest = [0u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = (index * 37 + 200) as u8;
    }
    for digest in [digest, [0xff; 32], [0; 32]] {
        let text = format!("sha256:{}", nix32_digits(&digest));
        assert_eq!(decode_nix32(&text), Some(digest));
    }
    for bad in ["", HI.trim_start_matches("sha256:"), "sha256:short"] {
        assert_eq!(decode_nix32(bad), None);
    }
}
