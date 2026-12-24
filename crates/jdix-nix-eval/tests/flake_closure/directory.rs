//! The directory of a pinned flake, as in `github:o/r?dir=/flakes/tool`.
//! Nix 2.36.0 produced every expected derivation path from the same trees and
//! locks, offline, with lock updates disabled and an empty evaluation cache.
use super::relative::{SUBDIR, evaluate, library, node, packed, pinned, subdir_nodes};
use super::{
    Archive, BTreeMap, Error, FlakeClosure, Installable, LargeSource, REV, SYSTEM, Value, archive,
    github, json, lock,
};
use jdix_nix_eval::locked_inputs::flake_directory;
use jdix_nix_eval::verified::{SourceOptions, resolve_installable_at_with_sources};

const PLAIN: &str = r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = derivation {
      name = "spelled"; system = "x86_64-linux"; builder = "/bin/sh";
      src = self;
      at = [ (toString ./.) self.outPath self.sourceInfo.outPath __curPos.file ];
      value = builtins.readFile (self + "/value") + builtins.readFile ./value;
    };
  };
}
"#;

fn root(dir: &str) -> String {
    format!(
        r#"{{ inputs.lib.url = "github:example/lib?dir={dir}"; outputs = {{ self, lib }}: {{ inherit (lib) packages; }}; }}"#
    )
}

fn at(dir: &str, lib: &Archive, inputs: Value) -> Value {
    let mut node = github("lib", &lib.hash);
    for side in ["locked", "original"] {
        node[side]["dir"] = json!(dir);
    }
    node["inputs"] = inputs;
    node
}

fn tree(files: &[(&str, &str)]) -> Archive {
    packed(&files.iter().map(|(p, t)| (*p, (*t).into())).collect())
}

fn plain() -> Archive {
    tree(&[
        ("flake.nix", PLAIN),
        ("flakes/pub/flake.nix", PLAIN),
        ("flakes/pub/value", "pub\n"),
        ("value", "root\n"),
    ])
}

fn check(found: Result<FlakeClosure, Error>, expected: &str, case: &str) {
    let found = found.unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(found.drv_path, format!("/nix/store/{expected}"), "{case}");
}

#[test]
fn each_spelling_of_a_directory_matches_nix_2_36() {
    let lib = plain();
    for (dir, hash) in [
        ("flakes/pub", "1ynglfw583lfppslzvwkcn59c1ga4kny"),
        ("/flakes/pub", "4y5iwhlvhlxd0nflm66bg7yc27nz5gr5"),
        ("//flakes/pub", "wjgpjsyrjblzqls8c15ab76b87kygvb5"),
        ("///flakes/pub", "qmkyqf4g0iha0y72jf1ymc7kl9278jf3"),
        ("flakes/pub/", "qvk49q0jzws5dwdsssqzfylvsv4l9wjf"),
        ("flakes/pub//", "hbf0n58dnak3zw3v1n3pv839s26xsl62"),
        ("/flakes/pub/", "ir3rc62i5j9ahlj70p4gcyx80si72adg"),
        ("flakes//pub", "xc0d135b27f9dcb39aa1fnxrz8zkphpf"),
        ("./flakes/pub", "zvlg11k0rg53jvcrdc4z8qp3rl8g5djq"),
        ("flakes/./pub", "rq2064i6baqrr5asdnxygqn8pdpl3gxy"),
        ("flakes/pub/.", "m4dv91sfvxx51x4mdxsp2yxq2l2aw4im"),
        ("/./flakes/pub", "9vpq7xb7fg925r1gx1f3dch6g8dj1sh7"),
        (".", "grd1zqxnrdbxjilllwbdsigcc5sy3h5n"),
        ("/", "6ad4pks6ava7nnszpd4i2j0i9245axv7"),
        ("//", "sxfpns2h7hi7l4vqp8z1nyvhml1ammr3"),
        ("./", "4fc3z97sd77kgjydm5vhvqr9xn5wjm5f"),
    ] {
        let nodes = json!({"lib": at(dir, &lib, json!({}))});
        let expected = format!("{hash}-spelled.drv");
        check(pinned(&root(dir), nodes, &lib), &expected, dir);
    }
}

#[test]
fn relative_inputs_keep_the_spelling_of_a_directory_without_follows() {
    let lib = library();
    for (dir, hash) in [
        ("f/sub", "ww0br6yc6qy2a7nc5w3g9yv7slng9xrx"),
        ("/f/sub", "ln0l562canfwg90arybpvx5bl2wfxhpi"),
        ("//f/sub", "5x2wi7ac00ai88nrvf7ksb11w63ybxmr"),
        ("f/sub/", "p6brwjijk38d8akq3h0x1pvv7sv0g51d"),
        ("f//sub", "xm4904ygc45bw7ljsxshfc7vkhrnzps4"),
        ("./f/sub", "063a6177n0fs5qr2x43s6svkfnsxhh6s"),
        ("f/./sub", "13f7f8qm09cqndl0ysfa88psjfhx6pxk"),
        ("/f//sub/.", "a471fccpzh7qa1s7lafr0vzbw8wv6mp8"),
    ] {
        let mut nodes = subdir_nodes(&lib);
        for side in ["locked", "original"] {
            nodes["lib"][side]["dir"] = json!(dir);
        }
        let flake = SUBDIR.replace("dir=f/sub", &format!("dir={dir}"));
        check(
            pinned(&flake, nodes, &lib),
            &format!("{hash}-subdir.drv"),
            dir,
        );
    }
}

fn followed(header: &str) -> String {
    format!(
        r#"{{
  {header}
  outputs = {{ self, ... }}@inputs: {{
    packages.x86_64-linux.default = derivation {{
      name = "followed"; system = "x86_64-linux"; builder = "/bin/sh";
      paths = map (name: inputs.${{name}}.outPath) (builtins.attrNames inputs);
      value = builtins.readFile ./value;
    }};
  }};
}}
"#
    )
}

// A flake with its own `follows` gets a normalized `outPath`.
#[test]
fn own_follows_normalize_the_out_path_like_nix_2_36() {
    let lib = tree(&[
        (
            "flakes/rel/flake.nix",
            &followed(r#"inputs.inner.url = "path:./inner"; inputs.again.follows = "inner";"#),
        ),
        ("flakes/rel/inner/flake.nix", "{ outputs = _: { }; }\n"),
        ("flakes/rel/value", "rel\n"),
        (
            "flakes/top/flake.nix",
            &followed(r#"inputs.lib.url = "github:example/lib?dir=/flakes/rel";"#),
        ),
        ("flakes/top/value", "top\n"),
    ]);
    let inner = |parent: Value| node("./inner", parent);
    for dir in ["flakes/rel", "/flakes/rel"] {
        let inputs = json!({"again": ["lib", "inner"], "inner": "inner"});
        let nodes = json!({"lib": at(dir, &lib, inputs), "inner": inner(json!(["lib"]))});
        let expected = "apz910vhf57s87h9q02xi8nz2x9qdg70-followed.drv";
        check(pinned(&root(dir), nodes, &lib), expected, dir);
    }
    // The root replaces the only `follows` with itself, so its text matters.
    let flake = r#"{ inputs.lib = { url = "github:example/lib?dir=/flakes/rel"; inputs.again.follows = ""; }; outputs = { self, lib }: { inherit (lib) packages; }; }
"#;
    let lock_text = r#"{"nodes": {"lib": {"locked": {"owner": "example", "repo": "lib", "type": "github", "dir": "/flakes/rel", "lastModified": 1700000000, "narHash": "HASH", "rev": "REV"}, "original": {"owner": "example", "repo": "lib", "type": "github", "dir": "/flakes/rel"}, "inputs": {"again": [], "inner": "inner"}}, "inner": {"locked": {"path": "./inner", "type": "path"}, "original": {"path": "./inner", "type": "path"}, "parent": ["lib"]}, "root": {"inputs": {"lib": "lib"}}}, "root": "root", "version": 7}
"#
    .replace("HASH", &lib.hash)
    .replace("REV", REV);
    let files = BTreeMap::from([("flake.nix", flake.into()), ("flake.lock", lock_text)]);
    let expected = "1wsmasyyh5hs69qmjadzk4z7vijrsr4q-followed.drv";
    check(evaluate(&files, "", &[("lib", &lib)]), expected, "replaced");
    // The flake in between has none.
    let itself = root("/flakes/top").replace(
        "inherit (lib) packages;",
        "packages = lib.inputs.lib.packages;",
    );
    for (flake, hash) in [
        (root("/flakes/top"), "9wrpxh7h6qp0gxyb8nmp8dmfywvz533w"),
        (itself, "ff26zk7zpdpizq73sjc4pk9gs9r7zgf0"),
    ] {
        let nodes = json!({
            "lib": at("/flakes/top", &lib, json!({"lib": "lib_2"})),
            "lib_2": at("/flakes/rel", &lib, json!({"again": ["lib", "lib", "inner"], "inner": "inner"})),
            "inner": inner(json!(["lib", "lib"])),
        });
        let files = BTreeMap::from([
            ("flake.nix", flake.clone()),
            ("flake.lock", lock(nodes, json!({"lib": "lib"}))),
        ]);
        let found = evaluate(&files, "", &[("lib", &lib), ("lib_2", &lib)]);
        check(found, &format!("{hash}-followed.drv"), &flake);
    }
}

fn joined(line: &str) -> String {
    format!(
        r#"{{
  inputs = {{
    a.url = "path:./x/../in";
    c.url = "path:./x/../raw";
    {line}
  }};
  outputs = {{ self, a, c, ... }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "joined"; system = "x86_64-linux"; builder = "/bin/sh";
      paths = map (flake: flake.outPath) [ self a a.inputs.b c ];
    }};
  }};
}}
"#
    )
}

const OWN: &str = r#"again.follows = "c";"#;
const EMPTY: &str = "{ outputs = _: { }; }\n";
const WITHIN: &str = r#"{ inputs = { b.url = "path:./c/../d"; again.follows = "b"; }; outputs = _: { }; }
"#;

#[test]
fn a_relative_flake_with_its_own_follows_is_normalized_like_nix_2_36() {
    let (own, none) = (joined(OWN), joined(""));
    let lib = tree(&[
        ("flakes/none/flake.nix", &none),
        ("flakes/none/in/d/flake.nix", EMPTY),
        ("flakes/none/in/flake.nix", WITHIN),
        ("flakes/none/raw/flake.nix", EMPTY),
        ("flakes/own/flake.nix", &own),
        ("flakes/own/in/d/flake.nix", EMPTY),
        ("flakes/own/in/flake.nix", WITHIN),
        ("flakes/own/raw/flake.nix", EMPTY),
    ]);
    for (dir, hash) in [
        ("/flakes/own", "z3xbkbfcdjgz46wxxswv68i7w2gkc1wf"),
        ("flakes/own", "z3xbkbfcdjgz46wxxswv68i7w2gkc1wf"),
        ("/flakes/none", "k86p2xmnxsr246iqgmmqmkf1y6n7lzgh"),
        ("flakes/none", "lh0bw26p2ah5n88wq7257lwf3yrmmfia"),
    ] {
        let mut inputs = json!({"a": "a", "c": "c"});
        if dir.ends_with("own") {
            inputs["again"] = json!(["lib", "c"]);
        }
        let mut nodes = json!({
            "a": node("./x/../in", json!(["lib"])),
            "b": node("./c/../d", json!(["lib", "a"])),
            "c": node("./x/../raw", json!(["lib"])),
            "lib": at(dir, &lib, inputs),
        });
        nodes["a"]["inputs"] = json!({"b": "b", "again": ["lib", "a", "b"]});
        let expected = format!("{hash}-joined.drv");
        check(pinned(&root(dir), nodes, &lib), &expected, dir);
    }
    // The same flakes as the root, whose own `follows` does not matter.
    for (flake, again, hash) in [
        (
            &own,
            r#""again": ["c"], "#,
            "ncjims3g2r53dwhikhm1szkrkmjnix25",
        ),
        (&none, "", "w5ph7smwak5kbyi62liv1ll6d94i8yzm"),
    ] {
        let lock = format!(
            r#"{{"nodes": {{"a": {{"locked": {{"path": "./x/../in", "type": "path"}}, "original": {{"path": "./x/../in", "type": "path"}}, "parent": [], "inputs": {{"b": "b", "again": ["a", "b"]}}}}, "b": {{"locked": {{"path": "./c/../d", "type": "path"}}, "original": {{"path": "./c/../d", "type": "path"}}, "parent": ["a"]}}, "c": {{"locked": {{"path": "./x/../raw", "type": "path"}}, "original": {{"path": "./x/../raw", "type": "path"}}, "parent": []}}, "root": {{"inputs": {{{again}"a": "a", "c": "c"}}}}}}, "root": "root", "version": 7}}
"#
        );
        let files = BTreeMap::from([
            ("flake.nix", flake.clone()),
            ("flake.lock", lock),
            ("in/d/flake.nix", EMPTY.into()),
            ("in/flake.nix", WITHIN.into()),
            ("raw/flake.nix", EMPTY.into()),
        ]);
        let expected = format!("{hash}-joined.drv");
        check(evaluate(&files, "", &[]), &expected, "root");
    }
}

#[test]
fn a_directory_must_be_declared_as_in_the_lock_and_stay_inside() {
    let lib = plain();
    let run = |declared: &str, locked: &str, original: &str| {
        let mut node = at(locked, &lib, json!({}));
        node["original"]["dir"] = json!(original);
        pinned(&root(declared), json!({"lib": node}), &lib)
    };
    let (rooted, bare) = ("/flakes/pub", "flakes/pub");
    run(rooted, rooted, rooted).unwrap();
    // Nix does not compare the locked one either. The caller names it to the user.
    run(rooted, bare, rooted).unwrap();
    for (declared, locked, original) in [
        (bare, rooted, rooted),
        (rooted, bare, bare),
        (rooted, rooted, bare),
        ("/flakes/pub/", rooted, rooted),
    ] {
        let err = run(declared, locked, original).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{declared}: {err}");
    }
    // Nix also takes the last two, which stay inside the source.
    for dir in [
        "..",
        "/..",
        "../source/flakes/pub",
        "/flakes/../../flakes/pub",
        "flakes/../flakes/pub",
        "flakes/pub/..",
    ] {
        assert_eq!(flake_directory(dir), None);
        let err = run(dir, dir, dir).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{dir}: {err}");
    }
    assert!(run("/flakes/none", "/flakes/none", "/flakes/none").is_err());
}

#[cfg(unix)]
#[test]
fn a_directory_behind_a_link_out_of_the_source_is_refused() {
    use jdix_store::source::{nar_from_directory, nar_hash};
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    let source = dir.path().join("source");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(outside.join("flake.nix"), PLAIN).unwrap();
    std::fs::write(outside.join("value"), "outside\n").unwrap();
    symlink("../outside", source.join("up")).unwrap();
    symlink(&outside, source.join("absolute")).unwrap();
    let nar = nar_from_directory(&source, |_| true).unwrap();
    let hash = nar_hash(&nar);
    let lib = Archive { nar, hash };
    for dir in ["up", "/up", "up/", "absolute", "//absolute"] {
        let nodes = json!({"lib": at(dir, &lib, json!({}))});
        assert!(pinned(&root(dir), nodes, &lib).is_err(), "{dir}");
    }
}

// `outPath`s of a flake, then of its inputs, for `--override-input`. Nix 2.36.0
// printed the accepted ones for the same shapes, whether or not the overridden
// flake has a lock file. It printed two spellings for the refused ones.
#[test]
fn inputs_below_an_override_have_a_known_spelling_or_are_refused() {
    let lib = tree(&[
        ("leaf/flake.nix", EMPTY),
        (
            "rel/flake.nix",
            r#"{ inputs.i.url = "path:./x"; outputs = _: { }; }"#,
        ),
        ("rel/x/flake.nix", EMPTY),
        (
            "src/flake.nix",
            r#"{ inputs.i = { url = "path:./x"; flake = false; }; outputs = _: { }; }"#,
        ),
        ("src/x/flake.nix", EMPTY),
    ]);
    let pin = |dir: &str| {
        let flake =
            format!(r#"{{ inputs.i.url = "github:example/lib?dir={dir}"; outputs = _: {{ }}; }}"#);
        tree(&[("leaf/flake.nix", EMPTY), ("pin/flake.nix", &flake)])
    };
    let run = |lib: &Archive, dir: &str, child: Option<Value>, paths: &[&str]| {
        let wanted: Vec<_> = paths
            .iter()
            .map(|path| format!("\"${{lib.sourceInfo}}{path}\""))
            .collect();
        let flake = format!(
            r#"{{
              inputs.lib.url = "github:example/other";
              outputs = {{ self, lib }}: {{
                packages.x86_64-linux.default = derivation {{
                  name = "over"; system = "x86_64-linux"; builder = "/bin/sh";
                  value = assert map (f: f.outPath) ([ lib ] ++ builtins.attrValues lib.inputs) == [ {} ]; "ok";
                }};
              }};
            }}"#,
            wanted.join(" ")
        );
        let mut nodes = json!({"lib": at(dir, lib, json!({}))});
        let mut inputs = vec![("lib", lib)];
        if let Some(child) = child {
            if child.get("parent").is_none() {
                inputs.push(("i", lib));
            }
            nodes["lib"]["inputs"] = json!({"i": "i"});
            nodes["i"] = child;
        }
        let lock = lock(nodes, json!({"lib": "lib"}));
        let root = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
        let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let sources: BTreeMap<_, _> = inputs
            .iter()
            .map(|(label, a)| (*label, LargeSource::verify(&a.nar, &a.hash).unwrap()))
            .collect();
        let sources = sources.iter().map(|(l, s)| ((*l).into(), s)).collect();
        let options = SourceOptions {
            overridden_inputs: &["lib".into()],
            ..Default::default()
        };
        let package = Installable::Package("default");
        resolve_installable_at_with_sources(&lock, &root, "", &sources, SYSTEM, package, options)
    };
    let ok = |lib: &Archive, dir: &str, child: Option<Value>, paths: &[&str]| {
        if let Err(err) = run(lib, dir, child, paths) {
            panic!("{dir}: {err}");
        }
    };
    ok(&lib, "/leaf/", None, &["/leaf"]);
    ok(
        &lib,
        "/rel",
        Some(node("./x", json!(["lib"]))),
        &["/rel", "/rel/x"],
    );
    let mut source = node("./x", json!(["lib"]));
    source["flake"] = json!(false);
    ok(&lib, "src", Some(source), &["/src", "/src/x"]);
    let plain = pin("leaf");
    ok(
        &plain,
        "/pin",
        Some(at("leaf", &plain, json!({}))),
        &["/pin", "/leaf"],
    );
    let rooted = pin("/leaf");
    let err = run(
        &rooted,
        "pin",
        Some(at("/leaf", &rooted, json!({}))),
        &["/pin", "/leaf"],
    )
    .err()
    .unwrap();
    assert!(
        err.to_string().contains("unsupported directory on node"),
        "{err}"
    );
}
