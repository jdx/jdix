#![cfg(feature = "verified-sources")]
//! Locked flakes with a small nixpkgs-like input, evaluated to their
//! complete derivation closures.

#[path = "flake_closure/builtins.rs"]
mod builtins;

use jdix_nix_eval::Error;
use jdix_nix_eval::verified::{
    ClosureProfile, FlakeClosure, Installable, flake_closure, installable_closure,
};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[path = "flake_closure/copies.rs"]
mod copies;
#[path = "flake_closure/directory.rs"]
mod directory;
#[path = "flake_closure/fetch_tree.rs"]
mod fetch_tree;
#[path = "flake_closure/metadata.rs"]
mod metadata;
#[path = "support/nar.rs"]
mod nar;
#[path = "flake_closure/positions.rs"]
mod positions;
#[path = "flake_closure/recipes.rs"]
mod recipes;
#[path = "flake_closure/references.rs"]
mod references;
#[path = "flake_closure/relative.rs"]
mod relative;
#[path = "flake_closure/tails.rs"]
mod tails;
#[path = "flake_closure/unavailable.rs"]
mod unavailable;
#[path = "flake_closure/unrealized.rs"]
mod unrealized;

const SYSTEM: &str = "x86_64-linux";
const REV: &str = "0123456789abcdef0123456789abcdef01234567";

// A tiny package set shaped like nixpkgs: a flake whose legacyPackages
// import the default.nix that `import nixpkgs { ... }` also reaches.
const PKGS_FLAKE: &str = include_str!("fixtures/flake-closure/pkgs/flake.nix");

const PKGS_DEFAULT: &str = include_str!("fixtures/flake-closure/pkgs/default.nix");

struct Archive {
    nar: Vec<u8>,
    hash: String,
}

fn archive(files: &[(&str, &str)]) -> Archive {
    let nar = nar_from_files(files.iter().map(|(p, t)| (*p, t.as_bytes(), false))).unwrap();
    let hash = nar_hash(&nar);
    Archive { nar, hash }
}

fn nixpkgs() -> Archive {
    archive(&[
        ("flake.nix", PKGS_FLAKE),
        ("default.nix", PKGS_DEFAULT),
        (
            "setup.sh",
            include_str!("fixtures/flake-closure/pkgs/setup.sh"),
        ),
        (
            "data/value.txt",
            include_str!("fixtures/flake-closure/pkgs/data/value.txt"),
        ),
    ])
}

fn github(repo: &str, hash: &str) -> Value {
    json!({
        "locked": {
            "type": "github", "owner": "example", "repo": repo, "rev": REV,
            "narHash": hash, "lastModified": 1_700_000_000
        },
        "original": { "type": "github", "owner": "example", "repo": repo }
    })
}

fn lock(nodes: Value, root_inputs: Value) -> String {
    let mut nodes = nodes;
    nodes["root"] = json!({ "inputs": root_inputs });
    // Nix writes sorted keys, and the order is in the hash of the source.
    let mut lock = json!({ "version": 7, "root": "root", "nodes": nodes });
    lock.sort_all_objects();
    lock.to_string()
}

fn closure(
    flake: &str,
    lock: &str,
    inputs: &[(&str, &Archive)],
    package: &str,
) -> Result<FlakeClosure, Error> {
    let root = archive(&[("flake.nix", flake), ("flake.lock", lock)]);
    let root_source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let verified: Vec<(String, LargeSource<'_>)> = inputs
        .iter()
        .map(|(label, a)| {
            (
                label.to_string(),
                LargeSource::verify(&a.nar, &a.hash).unwrap(),
            )
        })
        .collect();
    let map = verified
        .iter()
        .map(|(l, s)| (l.clone(), s))
        .collect::<BTreeMap<_, _>>();
    flake_closure(lock, &root_source, &map, SYSTEM, package)
}

fn names(closure: &FlakeClosure) -> Vec<&str> {
    let mut names: Vec<&str> = closure
        .derivations
        .values()
        .map(|drv| drv.json["name"].as_str().unwrap())
        .collect();
    names.sort();
    names
}

fn profiled(data: &Archive, profile: ClosureProfile) -> Result<FlakeClosure, Error> {
    use jdix_nix_eval::verified::{SourceOptions, resolve_installable_at_with_sources};

    let root = LargeSource::verify(&data.nar, &data.hash).unwrap();
    Ok(resolve_installable_at_with_sources(
        &lock(json!({}), json!({})),
        &root,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package("default"),
        SourceOptions {
            profile,
            ..Default::default()
        },
    )?
    .closure)
}

#[test]
fn extra_file_slots_require_an_explicit_closure_profile_on_each_call() {
    // The synthetic entry point and flake.nix also occupy file slots.
    let modules: Vec<_> = (0..2047).map(|i| format!("m{i}.nix")).collect();
    let reads = modules
        .iter()
        .map(|name| format!("(import ./{name}) "))
        .collect::<String>();
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = "large";
            system = "x86_64-linux";
            builder = "/never";
            result = builtins.concatStringsSep "" [ READS ];
        };
    }; }"#
        .replace("READS", &reads);
    let mut files = vec![("flake.nix", flake.as_str())];
    files.extend(modules.iter().map(|m| (m.as_str(), r#""x""#)));
    let data = archive(&files);
    let standard = || profiled(&data, ClosureProfile::default()).unwrap_err();
    assert_eq!(standard().root(), &Error::Limit);
    let plan = profiled(&data, ClosureProfile::Nixpkgs).unwrap();
    assert_eq!(
        plan.derivations[&plan.drv_path].json["env"]["result"],
        "x".repeat(modules.len())
    );
    assert_eq!(standard().root(), &Error::Limit);
}

#[test]
fn resolve_reads_environment_only_when_supplied() {
    use jdix_nix_eval::verified::{SourceOptions, resolve_installable_at_with_sources};

    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = "env-" + (let v = builtins.getEnv "JDIX_TEST_TAG"; in if v == "" then "pure" else v);
            system = "x86_64-linux";
            builder = "/never";
        };
    }; }"#;
    let data = archive(&[("flake.nix", flake)]);
    let root = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let lock_json = lock(json!({}), json!({}));

    let pure = resolve_installable_at_with_sources(
        &lock_json,
        &root,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package("default"),
        SourceOptions::default(),
    )
    .unwrap()
    .closure;
    assert_eq!(pure.derivations[&pure.drv_path].json["name"], "env-pure");

    let env = BTreeMap::from([("JDIX_TEST_TAG".to_owned(), "impure".to_owned())]);
    let impure = resolve_installable_at_with_sources(
        &lock_json,
        &root,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package("default"),
        SourceOptions {
            environment: Some(&env),
            ..Default::default()
        },
    )
    .unwrap()
    .closure;
    assert_eq!(
        impure.derivations[&impure.drv_path].json["name"],
        "env-impure"
    );
    assert_ne!(pure.drv_path, impure.drv_path);
}

#[test]
fn large_recipe_arrays_are_bounded_and_require_the_nixpkgs_profile() {
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = (builtins.head (builtins.fromJSON (builtins.readFile ./recipes.json))).name;
            system = "x86_64-linux";
            builder = "/never";
        };
    }; }"#;
    let evaluate = |text: &str, profile| {
        profiled(
            &archive(&[("flake.nix", flake), ("recipes.json", text)]),
            profile,
        )
    };
    let mut recipes = String::from(r#"[{"name":"example"}]"#);
    recipes.extend(std::iter::repeat_n(' ', (8 << 20) - recipes.len()));
    assert_eq!(
        evaluate(&recipes, ClosureProfile::Standard)
            .unwrap_err()
            .root(),
        &Error::Limit
    );
    let plan = evaluate(&recipes, ClosureProfile::Nixpkgs).unwrap();
    assert_eq!(names(&plan), ["example"]);
    recipes.push(' ');
    assert_eq!(
        evaluate(&recipes, ClosureProfile::Nixpkgs)
            .unwrap_err()
            .root(),
        &Error::Limit
    );
}

#[test]
fn nixpkgs_profile_decodes_large_toml_catalogs_with_a_token_bound() {
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = (builtins.fromTOML (builtins.readFile ./catalog.toml)).name;
            system = "x86_64-linux";
            builder = "/never";
        };
    }; }"#;
    let evaluate = |text: &str, profile| {
        profiled(
            &archive(&[("flake.nix", flake), ("catalog.toml", text)]),
            profile,
        )
    };
    // The first line has six tokens. A comment is one token, and so is
    // each newline.
    let head = "name = \"example\"\n";
    let long = format!("{head}#{}", "x".repeat((2 << 20) - head.len() - 1));
    let dense = format!("{head}{}", "\n".repeat((512 << 10) - 6));
    for (mut text, last) in [(long, 'x'), (dense, '\n')] {
        let standard = evaluate(&text, ClosureProfile::Standard).unwrap_err();
        assert_eq!(standard.root(), &Error::Limit);
        let plan = evaluate(&text, ClosureProfile::Nixpkgs).unwrap();
        assert_eq!(names(&plan), ["example"]);
        text.push(last);
        let over = evaluate(&text, ClosureProfile::Nixpkgs).unwrap_err();
        assert_eq!(over.root(), &Error::Limit);
    }
}

#[test]
fn nixpkgs_profile_still_indexes_large_catalogs_outside_the_ordinary_byte_budget() {
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = builtins.seq (builtins.readFile ./pad)
                (builtins.fromJSON (builtins.readFile ./catalog.json)).entries.x.name;
            system = "x86_64-linux";
            builder = "/never";
        };
    }; }"#;
    let mut catalog = String::from(r#"{"entries":{"x":{"name":"indexed"}}}"#);
    catalog.extend(std::iter::repeat_n(' ', (4 << 20) - catalog.len()));
    // This leaves 3 of the 64 MiB, so the test fails if the catalog is charged.
    let pad = " ".repeat(61 << 20);
    let plan = profiled(
        &archive(&[
            ("flake.nix", flake),
            ("catalog.json", &catalog),
            ("pad", &pad),
        ]),
        ClosureProfile::Nixpkgs,
    )
    .unwrap();
    assert_eq!(names(&plan), ["indexed"]);
}

#[test]
fn deeper_closure_calls_still_have_a_hard_limit() {
    let count = |n: usize, profile| {
        let flake = r#"{ outputs = { self }: {
            packages.x86_64-linux.default = derivation {
                name = let go = n: if n == 0 then "ok" else go (n - 1); in go COUNT;
                system = "x86_64-linux";
                builder = "/never";
            };
        }; }"#
            .replace("COUNT", &n.to_string());
        profiled(&archive(&[("flake.nix", &flake)]), profile)
    };
    assert_eq!(
        count(1100, ClosureProfile::Standard).unwrap_err().root(),
        &Error::Limit
    );
    count(1100, ClosureProfile::Nixpkgs).unwrap();
    count(20_000, ClosureProfile::Nixpkgs).unwrap();
    assert_eq!(
        count(20_500, ClosureProfile::Nixpkgs).unwrap_err().root(),
        &Error::Limit
    );
}

#[test]
fn nixpkgs_closures_force_long_lazy_list_chains() {
    // As pub2nix's pubspec-lock.nix groups a Flutter app's dependencies:
    // each foldl' step leaves `previous ++ [ name ]` unevaluated, and the
    // derivation forces the whole chain at once. ente-auth has 391.
    let count = |n: usize, profile| {
        let flake = r#"{ outputs = { self }: {
            packages.x86_64-linux.default = derivation {
                name = "deps-${toString (builtins.length (builtins.foldl'
                  (acc: x: acc // { l = acc.l ++ [ x ]; }) { l = [ ]; }
                  (builtins.genList (x: x) COUNT)).l)}";
                system = "x86_64-linux";
                builder = "/never";
            };
        }; }"#
            .replace("COUNT", &n.to_string());
        profiled(&archive(&[("flake.nix", &flake)]), profile)
    };
    let plan = count(800, ClosureProfile::Nixpkgs).unwrap();
    assert!(
        plan.drv_path.ends_with("-deps-800.drv"),
        "{}",
        plan.drv_path
    );
    assert_eq!(
        count(800, ClosureProfile::Standard).unwrap_err().root(),
        &Error::Limit
    );
}

#[test]
fn copying_a_flake_root_keeps_its_store_basename_and_its_verified_contents() {
    // Nix 2.36.0, offline derivation show on this three-file flake.
    let flake = r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = derivation {
      name = "root-copy";
      system = "x86_64-linux";
      builder = "/never";
      original = self.outPath;
      lexical = toString ./.;
      src = ./.;
      interpolated = "${./.}";
      message = builtins.readFile "${./.}/data";
      fromOriginal = import ./where.nix;
      fromCopy = import "${./.}/where.nix";
      repeated = builtins.path { path = "${./.}"; };
      explicit = builtins.path { path = "${./.}"; name = "named"; };
    };
  };
}
"#;
    let files = archive(&[
        ("flake.nix", flake),
        ("data", "example"),
        ("where.nix", "toString ./.\n"),
    ]);
    let root = LargeSource::verify(&files.nar, &files.hash).unwrap();
    let lock = lock(json!({}), json!({}));
    let plan = flake_closure(&lock, &root, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let original = "/nix/store/r56pp6hkvn9bxhbmc6yfsgv8c1x6ll8n-source";
    let copied =
        "/nix/store/inqnss4366g60248fskvzqkh9y11jl9b-r56pp6hkvn9bxhbmc6yfsgv8c1x6ll8n-source";
    assert_eq!(
        plan.drv_path,
        "/nix/store/dyj526zk07izybfk57p58mgl4jsc0b8p-root-copy.drv"
    );
    let env = &plan.derivations[&plan.drv_path].json["env"];
    assert_eq!(env["original"], original);
    assert_eq!(env["lexical"], original);
    assert_eq!(env["src"], copied);
    assert_eq!(env["interpolated"], copied);
    assert_eq!(env["message"], "example");
    assert_eq!(env["fromOriginal"], original);
    assert_eq!(env["fromCopy"], copied);
    assert_eq!(
        env["explicit"],
        "/nix/store/s94s63fhvpnkn9rrrkg7y6q7i2m0rci6-named"
    );
    assert_eq!(
        env["repeated"],
        "/nix/store/bjnvyz914lfyfi76y0fc0ccsmhvp0imh-inqnss4366g60248fskvzqkh9y11jl9b-r56pp6hkvn9bxhbmc6yfsgv8c1x6ll8n-source"
    );
    assert!(plan.sources.contains(copied) && plan.sources.contains(original));
}

#[test]
fn a_copied_root_cannot_authorize_other_names_or_parent_components() {
    let lock = lock(json!({}), json!({}));
    for expr in [
        r#""${./.}/../flake.nix""#,
        r#""${./.}suffix/flake.nix""#,
        r#""${./.}${self.outPath}/flake.nix""#,
    ] {
        let flake = r#"{ outputs = { self }: { packages.x86_64-linux.default = derivation {
            name = "no-read"; system = "x86_64-linux"; builder = "/never";
            value = builtins.readFile (EXPR);
        }; }; }"#
            .replace("EXPR", expr);
        assert!(closure(&flake, &lock, &[], "default").is_err(), "{expr}");
    }
}

// Filtered copies are hashed during evaluation and rebuilt from the
// recorded decisions only for the returned closure. Pruned directories,
// kept subtrees and a regular root must come out byte for byte.
#[test]
fn rebuilt_filtered_nars_repeat_every_decision() {
    let flake = r#"{
      outputs = { self }: let
        name = builtins.baseNameOf;
        tree = builtins.path {
          path = self.outPath;
          name = "tree";
          filter = p: t: name p != "drop" && name p != "pruned" && name p != "flake.nix";
        };
        file = builtins.path {
          path = self.outPath + "/lib/keep";
          name = "file";
          filter = p: t: false;
        };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        srcs = [ tree file ];
      }; };
    }"#;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("drop", "zero"),
        ("lib/keep", "one"),
        ("lib/drop", "two"),
        ("lib/pruned/keep", "three"),
        ("lib/deeper/keep", "four"),
    ]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let tree = archive(&[("lib/keep", "one"), ("lib/deeper/keep", "four")]);
    // A regular root keeps its contents without consulting the filter.
    let mut file = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        "one",
        ")",
    ] {
        file.extend((token.len() as u64).to_le_bytes());
        file.extend(token.as_bytes());
        file.resize(file.len().next_multiple_of(8), 0);
    }
    let file_path = jdix_store::identity::nar("file", Sha256::digest(&file).into(), &[]).unwrap();
    let tree_path = LargeSource::verify(&tree.nar, &tree.hash)
        .unwrap()
        .named_path_metered("", "tree", |_| Ok(()))
        .unwrap();
    assert_eq!(
        result.generated_sources,
        [(tree_path, tree.nar), (file_path, file)].into()
    );
}

// The closure exports each filtered copy it uses as the archive Nix would
// store, and none that evaluation only computed. The store paths were
// observed with Nix 2.36.0 on the same trees.
#[test]
fn filtered_copies_export_exact_archives_only_when_used() {
    use nar::{Node, tree};
    let flake = r#"{
      outputs = { self }: let
        name = builtins.baseNameOf;
        emptied = builtins.path { path = ./proj; filter = p: t: t == "directory"; };
        pruned = builtins.filterSource (p: t: name p != "b") ./proj;
        linked = builtins.filterSource (p: t: throw "called for a file") ./lf;
        mixed = builtins.path { path = ./mixed; filter = p: t: name p != "drop"; };
        unused = builtins.path { path = ./proj; name = "unused"; filter = p: t: true; };
        unusedFile = builtins.path { path = ./f.txt; name = "unused"; filter = p: t: true; };
      in { packages.x86_64-linux.default = builtins.seq unused (builtins.seq unusedFile (derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        srcs = [ emptied pruned linked mixed ];
      })); };
    }"#;
    let root = tree(&[
        ("flake.nix", Node::File(flake)),
        ("f.txt", Node::File("hello\n")),
        ("lf", Node::Link("f.txt")),
        ("proj", Node::Directory),
        ("proj/a", Node::File("A")),
        ("proj/b", Node::Directory),
        ("proj/b/c", Node::File("C")),
        ("proj/b/d", Node::Directory),
        ("proj/b/d/e", Node::File("E")),
        ("proj/z", Node::Link("b")),
        ("mixed", Node::Directory),
        ("mixed/foo", Node::Directory),
        ("mixed/foo/drop", Node::Directory),
        ("mixed/foo/drop/x", Node::File("no")),
        ("mixed/foo/run", Node::Executable("#!/bin/sh\n")),
        ("mixed/foo-bar", Node::Link("../outside")),
        ("mixed/foo0", Node::File("")),
    ]);
    let verified = LargeSource::verify(&root, &nar_hash(&root)).unwrap();
    let lock = lock(json!({}), json!({}));
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let mut file = Vec::new();
    nar::tokens(
        &mut file,
        &[
            b"nix-archive-1",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"hello\n",
            b")",
        ],
    );
    let mixed = tree(&[
        ("foo", Node::Directory),
        ("foo/run", Node::Executable("#!/bin/sh\n")),
        ("foo-bar", Node::Link("../outside")),
        ("foo0", Node::File("")),
    ]);
    let mixed_path =
        jdix_store::identity::nar("mixed", Sha256::digest(&mixed).into(), &[]).unwrap();
    let expected: BTreeMap<_, _> = [
        (
            "/nix/store/rdgzccsxn89xhwyhcmq9kbqrkrs17yvs-proj".to_owned(),
            tree(&[("b", Node::Directory), ("b/d", Node::Directory)]),
        ),
        (
            "/nix/store/29jag0gz0sdviaj5h52ahblrbncb7zy2-proj".to_owned(),
            tree(&[("a", Node::File("A")), ("z", Node::Link("b"))]),
        ),
        (
            "/nix/store/615jbpm5yl37a6xz3dnv3kncbk2lqwz9-lf".to_owned(),
            file,
        ),
        (mixed_path, mixed),
    ]
    .into();
    assert_eq!(result.sources, expected.keys().cloned().collect());
    assert_eq!(result.generated_sources, expected);
}

// Nix checks a copy with this name as a derivation when it stores it, so a
// plan that used one could not be built.
#[test]
fn filtered_copies_cannot_be_named_like_derivations() {
    let flake = r#"{ outputs = { self }: {
      packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        src = builtins.path { path = ./.; name = "NAME"; filter = p: t: true; };
      };
    }; }"#;
    let lock = lock(json!({}), json!({}));
    let evaluate = |name: &str| closure(&flake.replace("NAME", name), &lock, &[], "default");
    evaluate("x.drv.txt").unwrap();
    assert!(matches!(
        evaluate("x.drv").unwrap_err().root(),
        Error::Unsupported(_)
    ));
}

// Every distinct copy pays for its contents and for the archive the closure
// may rebuild, so many copies of a large file exhaust the allowance.
#[test]
fn filtered_copies_are_charged_for_accepted_contents() {
    let flake = r#"{ outputs = { self }: let
        copies = builtins.genList (i: builtins.path {
          path = self.outPath;
          name = "c${toString i}";
          filter = p: t: builtins.baseNameOf p KEEP "big";
        }) 100;
      in { packages.x86_64-linux.default = builtins.deepSeq copies (derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/never";
      }); }; }"#;
    let big = "x".repeat(32 << 20);
    let evaluate = |keep: &str| {
        let flake = flake.replace("KEEP", keep);
        profiled(
            &archive(&[("flake.nix", &flake), ("big", &big)]),
            ClosureProfile::Standard,
        )
    };
    assert!(evaluate("!=").unwrap().generated_sources.is_empty());
    assert_eq!(evaluate("==").unwrap_err().root(), &Error::Limit);
}

// A plain copy of a filtered copy, or of a file inside it, still exports
// its own archive.
#[test]
fn plain_copies_of_filtered_copies_are_exported() {
    let flake = r#"{
      outputs = { self }: let
        tree = builtins.path {
          path = self.outPath;
          name = "tree";
          filter = p: t: builtins.baseNameOf p != "drop" && builtins.baseNameOf p != "flake.nix";
        };
        renamed = builtins.path { path = tree; name = "renamed"; };
        file = builtins.path { path = "${tree}/lib/keep"; name = "file"; };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        srcs = [ renamed file ];
      }; };
    }"#;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("drop", "zero"),
        ("lib/keep", "one"),
        ("lib/drop", "two"),
    ]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let tree = archive(&[("lib/keep", "one")]);
    let renamed = LargeSource::verify(&tree.nar, &tree.hash)
        .unwrap()
        .named_path_metered("", "renamed", |_| Ok(()))
        .unwrap();
    let (file_path, file) = LargeSource::verify(&tree.nar, &tree.hash)
        .unwrap()
        .filtered_path("lib/keep", "file", |_, _, _| Ok(false))
        .unwrap();
    assert_eq!(
        result.generated_sources,
        [(renamed, tree.nar), (file_path, file)].into()
    );
}

// Go vendoring copies a module's local replacements out of a filtered
// source, as `builtins.path { path = "${src}/cmd/tool/../../"; }`. Nix 2.36
// copies only what the filter kept, whether the copy itself has a filter,
// is made from another copy, or comes from an interpolated path.
#[test]
fn directories_inside_filtered_copies_are_copied_and_exported() {
    let flake = r#"{
      outputs = { self }: let
        view = builtins.path {
          path = self.outPath;
          name = "view";
          filter = p: t: ! builtins.elem (builtins.baseNameOf p) [ "drop" "gone" "flake.nix" ];
        };
        copy = path: builtins.path { inherit path; name = "source"; };
        lib = copy "${view}/cmd/tool/../../lib/";
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        inherit lib;
        same = [
          (copy "${view}/lib")
          (copy "${view}/alias")
          (builtins.path { path = "${view}/lib"; name = "source"; filter = _: _: true; })
        ];
        deep = copy "${lib}/deep";
        interpolated = import "${view}/mod.nix";
        read = [
          (builtins.attrNames (builtins.readDir lib))
          (builtins.readFile "${lib}/deep/keep")
          (builtins.pathExists "${lib}/drop")
          (builtins.attrNames (builtins.readDir "${import "${view}/mod.nix"}"))
        ];
      }; };
    }"#;
    let files = [
        ("cmd/tool/go.mod", "tool"),
        ("lib/deep/keep", "two"),
        ("lib/keep", "one"),
        ("mod.nix", r#""${./lib}""#),
    ];
    let dropped = [
        ("flake.nix", flake),
        ("gone/keep", "no"),
        ("lib/deep/drop", "no"),
        ("lib/drop", "no"),
        ("lib/gone/keep", "no"),
    ];
    let mut all = [files.as_slice(), &dropped].concat();
    all.sort();
    // The link sorts before the other entries.
    let mut nar = Vec::new();
    nar::tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    let header = nar.len();
    nar::link(&mut nar, "alias", b"lib");
    nar.extend(&archive(&all).nar[header..]);
    let verified = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let lock = lock(json!({}), json!({}));
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();

    let lib = archive(&[("deep/keep", "two"), ("keep", "one")]);
    let deep = archive(&[("keep", "two")]);
    let named = |source: &Archive, name: &str| {
        LargeSource::verify(&source.nar, &source.hash)
            .unwrap()
            .named_path_metered("", name, |_| Ok(()))
            .unwrap()
    };
    let env = &result.derivations[&result.drv_path].json["env"];
    let (copied, interpolated) = (named(&lib, "source"), named(&lib, "lib"));
    assert_eq!(env["lib"], json!(copied));
    assert_eq!(env["same"], json!([copied.as_str(); 3].join(" ")));
    assert_eq!(env["interpolated"], json!(interpolated));
    assert_eq!(env["read"], json!("deep keep two  deep keep"));
    assert_eq!(
        result.generated_sources,
        [
            (copied, lib.nar.clone()),
            (named(&deep, "source"), deep.nar.clone()),
            (interpolated, lib.nar.clone()),
        ]
        .into()
    );
}

// Each copy of a directory inside a filtered view hashes its files again,
// so repeating it spends the evaluation's work budget.
#[test]
fn directory_copies_inside_filtered_views_are_charged() {
    let flake = r#"{ outputs = { self }: let
        view = builtins.path {
          path = self.outPath;
          name = "view";
          filter = p: t: builtins.baseNameOf p != "flake.nix";
        };
        copies = builtins.genList
          (i: builtins.path { path = "${view}/dir"; name = "c${toString i}"; }) COUNT;
      in { packages.x86_64-linux.default = builtins.deepSeq copies (derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/never";
      }); }; }"#;
    let big = "x".repeat(32 << 20);
    let evaluate = |count: usize| {
        let flake = flake.replace("COUNT", &count.to_string());
        profiled(
            &archive(&[("dir/big", &big), ("flake.nix", &flake)]),
            ClosureProfile::Standard,
        )
    };
    evaluate(2).unwrap();
    assert_eq!(evaluate(160).unwrap_err().root(), &Error::Limit);
}

// Renamed copies of a filtered view reuse its cached digest, but the closure
// rebuilds each one, so each new name is charged for its archive.
#[test]
fn renamed_copies_of_filtered_views_are_charged_for_their_archives() {
    let flake = r#"{ outputs = { self }: let
        view = builtins.path {
          path = self.outPath;
          name = "view";
          filter = p: t: builtins.baseNameOf p == "big";
        };
        copies = builtins.genList
          (i: builtins.path { path = view; name = "c${toString i}"; }) COUNT;
      in { packages.x86_64-linux.default = builtins.deepSeq copies (derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/never";
      }); }; }"#;
    let big = "x".repeat(32 << 20);
    let evaluate = |count: usize| {
        let flake = flake.replace("COUNT", &count.to_string());
        profiled(
            &archive(&[("flake.nix", &flake), ("big", &big)]),
            ClosureProfile::Standard,
        )
    };
    evaluate(4).unwrap();
    assert_eq!(evaluate(160).unwrap_err().root(), &Error::Limit);
}

// A filter that keeps a whole directory under its basename has the same
// store path as an ordinary copy. A subdirectory has the same copy through
// either grant, and through a string that carries both in either order.
#[test]
fn ordinary_grants_win_over_filtered_grants_for_one_store_path() {
    let flake = r#"{
      outputs = { self }: let
        all = builtins.path { path = ./lib; name = "lib"; filter = p: t: true; };
        ordinary = "${./lib}";
        filtered = "${all}${builtins.substring 0 0 ordinary}";
        plain = "${ordinary}${builtins.substring 0 0 "${all}"}";
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        values = VALUES;
      }; };
    }"#;
    let evaluate = |values: &str| {
        let flake = flake.replace("VALUES", values);
        let root = archive(&[("flake.nix", &flake), ("lib/child/default.nix", "./.")]);
        let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let lock = lock(json!({}), json!({}));
        flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default")
            .map(|result| result.derivations[&result.drv_path].json["env"]["values"].clone())
    };
    let child = |string: &str| evaluate(&format!(r#""${{import "${{{string}}}/child"}}""#));
    // The ordinary copy of the child directory.
    let copied = child("ordinary").unwrap();
    assert_eq!(child("plain").unwrap(), copied);
    assert_eq!(child("filtered").unwrap(), copied);
    assert_eq!(child("all").unwrap(), copied);
}

// Interpolating the same store path's root through a filtered view and an
// ordinary copy gives its subdirectory the same copy in either order.
#[test]
fn ordinary_root_grants_win_within_one_interpolation() {
    let flake = r#"{
      outputs = { self }: let
        all = builtins.path { path = ./lib; name = "lib"; filter = p: t: true; };
        ordinary = import "${./lib}";
        filtered = import "${all}";
        first = s: builtins.substring 0 (builtins.stringLength "${ordinary}") s;
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        values = VALUES;
      }; };
    }"#;
    let evaluate = |values: &str| {
        let flake = flake.replace("VALUES", values);
        let root = archive(&[
            ("flake.nix", &flake),
            ("lib/default.nix", "./."),
            ("lib/child/default.nix", "./."),
        ]);
        let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let lock = lock(json!({}), json!({}));
        flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default")
            .map(|result| result.derivations[&result.drv_path].json["env"]["values"].clone())
    };
    let child = |string: &str| evaluate(&format!(r#""${{import "${{{string}}}/child"}}""#));
    let copied = child("ordinary").unwrap();
    assert_eq!(child(r#"first "${ordinary}${filtered}""#).unwrap(), copied);
    assert_eq!(child(r#"first "${filtered}${ordinary}""#).unwrap(), copied);
    assert_eq!(child("filtered").unwrap(), copied);
}

// A module inside a filtered view of a locked input that interpolates a
// retained file exports that file's archive, as builtins.path does.
#[test]
fn files_interpolated_in_filtered_views_of_inputs_are_exported() {
    let data = archive(&[
        ("src.nix", r#""${./keep}""#),
        ("keep", "one"),
        ("drop", "two"),
    ]);
    let mut node = github("data", &data.hash);
    node["flake"] = json!(false);
    let lock = lock(json!({ "data": node }), json!({ "data": "data" }));
    let flake = r#"{
      inputs.data = { url = "github:example/data"; flake = false; };
      outputs = { self, data }: let
        view = builtins.path {
          path = data.outPath;
          name = "view";
          filter = p: t: builtins.baseNameOf p != "drop";
        };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        src = import "${view}/src.nix";
      }; };
    }"#;
    let result = closure(flake, &lock, &[("data", &data)], "default").unwrap();
    let (file, nar) = LargeSource::verify(&data.nar, &data.hash)
        .unwrap()
        .filtered_path("keep", "keep", |_, _, _| Ok(false))
        .unwrap();
    assert_eq!(
        result.derivations[&result.drv_path].json["env"]["src"],
        file
    );
    assert_eq!(result.generated_sources.get(&file), Some(&nar));
}

// Nix copies a path inside a locked input to a new store path, even the
// input's root, which becomes <hash>-<input hash>-source, as nixpkgs' `path`
// does. No cache has these copies, so the closure exports each one it uses.
#[test]
fn copies_of_locked_inputs_are_exported() {
    let data = archive(&[
        (
            "src.nix",
            r#"{
              whole = "${./.}";
              file = "${./keep}";
              named = builtins.path { path = ./keep; name = "named"; };
              unused = "${./drop}";
            }"#,
        ),
        ("keep", "one"),
        ("drop", "two"),
    ]);
    let mut node = github("data", &data.hash);
    node["flake"] = json!(false);
    let lock = lock(json!({ "data": node }), json!({ "data": "data" }));
    let flake = r#"{
      inputs.data = { url = "github:example/data"; flake = false; };
      outputs = { self, data }: let src = import "${data}/src.nix"; in {
        packages.x86_64-linux.default = builtins.seq src.unused (derivation {
          name = "fixture";
          system = "x86_64-linux";
          builder = "/ignore";
          inherit (src) whole file named;
        });
      };
    }"#;
    let result = closure(flake, &lock, &[("data", &data)], "default").unwrap();
    let source = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let root = source.source_path().unwrap();
    let whole = source
        .named_path_metered("", &root[11..], |_| Ok(()))
        .unwrap();
    let (file, keep) = source
        .filtered_path("keep", "keep", |_, _, _| Ok(false))
        .unwrap();
    let named = source
        .named_path_metered("keep", "named", |_| Ok(()))
        .unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["whole"], whole);
    assert_eq!(env["file"], file);
    assert_eq!(env["named"], named);
    // The whole copy has the input's own archive under the new name.
    assert_eq!(
        result.generated_sources,
        [
            (whole, data.nar.clone()),
            (file, keep.clone()),
            (named, keep)
        ]
        .into()
    );
}

// A plain copy of a file in a filtered view needs only its identity during
// evaluation. Its archive is built and charged only if the closure exports
// it, so many unexported copies of a large file stay within the allowance.
#[test]
fn file_copies_from_filtered_views_are_charged_only_when_exported() {
    let flake = r#"{ outputs = { self }: let
        view = builtins.path {
          path = self.outPath;
          name = "view";
          filter = p: t: builtins.baseNameOf p == "big";
        };
        copies = builtins.genList
          (i: builtins.path { path = "${view}/big"; name = "c${toString i}"; }) 48;
      in { packages.x86_64-linux.default = builtins.deepSeq copies (derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/never";
        src = builtins.head copies;
      }); }; }"#;
    let big = "x".repeat(32 << 20);
    let result = profiled(
        &archive(&[("flake.nix", flake), ("big", &big)]),
        ClosureProfile::Standard,
    )
    .unwrap();
    assert_eq!(result.generated_sources.len(), 1);
    let nar = result.generated_sources.values().next().unwrap();
    assert!(nar.len() > big.len());
}

// Every reachable name of one filtered copy exports the same archive, which
// the closure rebuilds once.
#[test]
fn names_of_one_filtered_copy_share_its_archive() {
    let flake = r#"{
      outputs = { self }: let
        view = builtins.path {
          path = self.outPath;
          name = "view";
          filter = p: t: builtins.baseNameOf p == "keep";
        };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        srcs = [ view (builtins.path { path = view; name = "a"; }) (builtins.path { path = view; name = "b"; }) ];
      }; };
    }"#;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[("flake.nix", flake), ("keep", "one"), ("drop", "two")]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let kept = archive(&[("keep", "one")]);
    let kept = LargeSource::verify(&kept.nar, &kept.hash).unwrap();
    let expected: BTreeMap<_, _> = ["view", "a", "b"]
        .into_iter()
        .map(|name| {
            let (path, nar) = kept.filtered_path("", name, |_, _, _| Ok(true)).unwrap();
            (path, nar)
        })
        .collect();
    assert_eq!(result.generated_sources, expected);
}

// A subdirectory grant and a root grant can name one store path: a copy of
// ./lib's root keeps its complete basename, and ./<that basename> holds the
// same files. The later grant applies within one interpolation, and either
// order resolves the same child directory and file.
#[test]
fn root_and_subdirectory_grants_for_one_store_path_resolve_in_either_order() {
    let lib = [("default.nix", "./."), ("child/default.nix", "./.")];
    let alone = archive(&lib);
    let copied = LargeSource::verify(&alone.nar, &alone.hash)
        .unwrap()
        .named_path_metered("", "lib", |_| Ok(()))
        .unwrap();
    let twin = copied.rsplit('/').next().unwrap();
    let flake = r#"{
      outputs = { self }: let
        sub = ./TWIN;
        root = import "${./lib}";
        first = s: builtins.substring 0 (builtins.stringLength "${sub}") s;
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        values = VALUES;
      }; };
    }"#
    .replace("TWIN", twin);
    let mut files = Vec::new();
    for (name, text) in lib {
        files.push((format!("lib/{name}"), text));
        files.push((format!("{twin}/{name}"), text));
    }
    let evaluate = |values: &str| {
        let flake = flake.replace("VALUES", values);
        let mut entries = vec![("flake.nix", flake.as_str())];
        entries.extend(files.iter().map(|(name, text)| (name.as_str(), *text)));
        let root = archive(&entries);
        let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let lock = lock(json!({}), json!({}));
        flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default")
            .map(|result| result.derivations[&result.drv_path].json["env"]["values"].clone())
    };
    let names = evaluate(r#"[ "${sub}" "${root}" ]"#).unwrap();
    let names: Vec<_> = names.as_str().unwrap().split(' ').collect();
    // Both name the copy of ./lib's copied root, not ./lib's own copy.
    assert_eq!(names[0], names[1]);
    assert!(names[0].ends_with(&format!("-{twin}")));
    let child = |s: &str| {
        evaluate(&format!(
            r#"[ "${{import "${{{s}}}/child"}}" (builtins.readFile "${{{s}}}/./child/default.nix") ]"#
        ))
    };
    let expected = child(r#""${root}""#).unwrap();
    assert_eq!(child(r#"first "${sub}${root}""#).unwrap(), expected);
    assert_eq!(child(r#"first "${root}${sub}""#).unwrap(), expected);
}

/// A directory archive with `keep`, a `link` to it and `src.nix`, which
/// interpolates the link on its own.
fn linked_source() -> Archive {
    use nar::{file, link, tokens};
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "keep", b"one");
    link(&mut nar, "link", b"keep");
    file(&mut nar, "src.nix", br#""${./link}""#);
    tokens(&mut nar, &[b")"]);
    Archive {
        hash: nar_hash(&nar),
        nar,
    }
}

const LINKED_VIEW: &str = r#"{
  inputs.data = { url = "github:example/data"; flake = false; };
  outputs = { self, data }: let
    view = builtins.path { path = data.outPath; name = "view"; filter = p: t: true; };
  in { packages.x86_64-linux.default = builtins.seq FORCE (derivation {
    name = "fixture";
    system = "x86_64-linux";
    builder = "/ignore";
    src = import "${view}/src.nix";
  }); };
}"#;

fn linked_input_lock(data: &Archive) -> String {
    let mut node = github("data", &data.hash);
    node["flake"] = json!(false);
    lock(json!({ "data": node }), json!({ "data": "data" }))
}

/// The store path of the standalone link copy that `closure` names as `src`.
fn linked_src(closure: &FlakeClosure) -> String {
    let src = closure.derivations[&closure.drv_path].json["env"]["src"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(src.ends_with("-link"), "{src}");
    src
}

// Nix orders two paths by their absolute text wherever they come from, so
// store paths decide between paths of different sources.
#[test]
fn paths_of_different_inputs_order_by_their_store_paths() {
    let data = archive(&[("default.nix", "{ path = ./z; }")]);
    let mut node = github("data", &data.hash);
    node["flake"] = json!(false);
    let lock = lock(
        json!({ "data": node, "same": node }),
        json!({ "data": "data", "same": "same" }),
    );
    let flake = r#"{
      inputs.data = { url = "github:example/data"; flake = false; };
      inputs.same = { url = "github:example/data"; flake = false; };
      outputs = { self, data, same }: let
        other = (import data).path;
        twin = (import same).path;
        ordered = a: b: (a < b) == (toString a < toString b)
          && ([ a ] < [ b ]) == (toString a < toString b);
      in assert ordered other ./a && ordered ./a other;
         assert (other < ./a) != (./a < other) && other != ./a;
         assert other == twin && !(other < twin) && [ other 1 ] < [ twin 2 ];
      {
        packages.x86_64-linux.default = derivation {
          name = "ordered";
          system = "x86_64-linux";
          builder = "/ignore";
        };
      };
    }"#;
    let inputs = [("data", &data), ("same", &data)];
    let closure = closure(flake, &lock, &inputs, "default").unwrap();
    assert_eq!(names(&closure), ["ordered"]);
}

// A retained link copied on its own from a filtered view of a locked input
// has no archive to export. The closure still names it as a source, so a
// cache can supply the outputs that need it and a local build that must
// stage it fails when it is planned.
#[test]
fn links_interpolated_in_filtered_views_of_inputs_are_sources_without_archives() {
    let data = linked_source();
    let flake = LINKED_VIEW.replace("FORCE", "null");
    let closure = closure(
        &flake,
        &linked_input_lock(&data),
        &[("data", &data)],
        "default",
    )
    .unwrap();
    let src = linked_src(&closure);
    assert!(closure.sources.contains(&src));
    assert!(!closure.generated_sources.contains_key(&src));
}

// The same link copied from a filtered view of the project is the project's
// own link, which a plain `"${./link}"` already returns.
#[test]
fn links_interpolated_in_filtered_views_of_the_project_match_plain_copies() {
    use nar::{file, link, tokens};
    let evaluate = |flake: &str| {
        let mut nar = Vec::new();
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        file(&mut nar, "flake.nix", flake.as_bytes());
        file(&mut nar, "keep", b"one");
        link(&mut nar, "link", b"keep");
        file(&mut nar, "src.nix", br#""${./link}""#);
        tokens(&mut nar, &[b")"]);
        let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let lock = lock(json!({}), json!({}));
        flake_closure(&lock, &source, &BTreeMap::new(), SYSTEM, "default").unwrap()
    };
    let derivation = r#"{ outputs = { self }: let
        view = builtins.path { path = self.outPath; name = "view"; filter = p: t: true; };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        src = SRC;
      }; }; }"#;
    let plain = evaluate(&derivation.replace("SRC", "import ./src.nix"));
    let filtered = evaluate(&derivation.replace("SRC", r#"import "${view}/src.nix""#));
    let src =
        |closure: &FlakeClosure| closure.derivations[&closure.drv_path].json["env"]["src"].clone();
    assert_eq!(src(&filtered), src(&plain));
    assert_eq!(filtered.sources, plain.sources);
}

// A module inside a filtered copy that interpolates its own root makes a
// renamed copy of the filtered archive, which the closure exports.
#[test]
fn typed_roots_of_filtered_copies_are_exported() {
    let flake = r#"{
      outputs = { self }: let
        tree = builtins.path {
          path = self.outPath;
          name = "tree";
          filter = p: t: builtins.baseNameOf p != "drop" && builtins.baseNameOf p != "flake.nix";
        };
      in { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        src = import "${tree}/root.nix";
      }; };
    }"#;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("drop", "zero"),
        ("root.nix", r#""${./.}""#),
    ]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let tree = archive(&[("root.nix", r#""${./.}""#)]);
    let filtered = LargeSource::verify(&tree.nar, &tree.hash).unwrap();
    let tree_path = filtered.named_path_metered("", "tree", |_| Ok(())).unwrap();
    // Nix copies the store path's root again under its complete basename.
    let copied = filtered
        .named_path_metered("", tree_path.rsplit('/').next().unwrap(), |_| Ok(()))
        .unwrap();
    assert_eq!(result.sources, [copied.clone()].into());
    assert_eq!(result.generated_sources, [(copied, tree.nar)].into());
}

const ROOT: &str = include_str!("fixtures/flake-closure/app/flake.nix");

fn root_lock(pkgs: &Archive) -> String {
    lock(
        json!({ "nixpkgs": github("pkgs", &pkgs.hash) }),
        json!({ "nixpkgs": "nixpkgs" }),
    )
}

// `nix derivation show --recursive` output from official Nix 2.36 for
// these fixtures, with the same archive as a `path:` input.
fn assert_nix_closure(closure: &FlakeClosure, oracle: &str) {
    let official: BTreeMap<String, Value> = serde_json::from_str(oracle).unwrap();
    let ours: BTreeMap<&String, &Value> = closure
        .derivations
        .iter()
        .map(|(path, drv)| (path, &drv.json))
        .collect();
    assert_eq!(ours, official.iter().collect::<BTreeMap<_, _>>());
}

#[test]
fn legacy_packages_and_import_give_the_same_closure() {
    let pkgs = nixpkgs();
    let lock = root_lock(&pkgs);
    let inputs = [("nixpkgs", &pkgs)];
    let legacy = closure(ROOT, &lock, &inputs, "default").unwrap();
    let imported = closure(ROOT, &lock, &inputs, "imported").unwrap();
    assert_eq!(legacy.attribute, "packages.x86_64-linux.default");
    assert_eq!(imported.attribute, "packages.x86_64-linux.imported");
    assert_eq!(legacy.drv_path, imported.drv_path);
    assert_eq!(legacy.derivations, imported.derivations);
    assert_eq!(names(&legacy), ["greet", "hello", "setup"]);
    assert_eq!(
        legacy.drv_path,
        "/nix/store/fvpznrcgiiwhs1rs3chr4fr2cl3mq0dn-greet.drv"
    );
    assert_nix_closure(
        &legacy,
        include_str!("fixtures/flake-closure/nix-2.36/greet.json"),
    );

    let greet = &legacy.derivations[&legacy.drv_path];
    let json = &greet.json;
    assert_eq!(json["version"], 4);
    assert_eq!(json["builder"], "/bin/sh");
    let hello = legacy
        .derivations
        .iter()
        .find(|(_, d)| d.json["name"] == "hello")
        .unwrap();
    let hello_out = &hello.1.outputs["out"];
    assert_eq!(json["args"][1], format!("{hello_out} > $out"));
    assert_eq!(json["env"]["out"], greet.outputs["out"].as_str());
    let bare = |p: &str| p.strip_prefix("/nix/store/").unwrap().to_owned();
    assert_eq!(
        json["inputs"]["drvs"][bare(hello.0)],
        json!({ "dynamicOutputs": {}, "outputs": ["out"] })
    );
    assert_eq!(
        json["outputs"]["out"],
        json!({ "path": bare(&greet.outputs["out"]) })
    );
    // ./data is copied whole. setup.sh only enters through the setup recipe.
    let srcs = json["inputs"]["srcs"].as_array().unwrap();
    assert_eq!(srcs.len(), 1);
    assert!(srcs[0].as_str().unwrap().ends_with("-data"), "{srcs:?}");
    assert_eq!(legacy.sources.len(), 2);
    assert!(legacy.sources.iter().any(|p| p.ends_with("-setup.sh")));
    assert_eq!(legacy.outputs(), &greet.outputs);

    let document = legacy.to_json();
    let mut sorted = document.clone();
    sorted.sort_all_objects();
    assert_eq!(document.to_string(), sorted.to_string());
    assert_eq!(document["version"], 4);
    assert_eq!(document["derivations"][bare(&legacy.drv_path)], *json);
}

#[test]
fn falls_back_to_legacy_packages_like_nix_build() {
    let pkgs = nixpkgs();
    let lock = root_lock(&pkgs);
    let hello = closure(ROOT, &lock, &[("nixpkgs", &pkgs)], "hello").unwrap();
    assert_eq!(hello.attribute, "legacyPackages.x86_64-linux.hello");
    assert_eq!(names(&hello), ["hello"]);
    let missing = closure(ROOT, &lock, &[("nixpkgs", &pkgs)], "absent").unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("legacyPackages.x86_64-linux.absent"),
        "{missing}"
    );
}

#[test]
fn fixed_and_structured_outputs_match_nix_json() {
    let pkgs = nixpkgs();
    let lock = root_lock(&pkgs);
    let result = closure(ROOT, &lock, &[("nixpkgs", &pkgs)], "structured").unwrap();
    assert_eq!(names(&result), ["fetched.txt", "hello", "structured"]);
    assert_nix_closure(
        &result,
        include_str!("fixtures/flake-closure/nix-2.36/structured.json"),
    );
    let fetched = result
        .derivations
        .values()
        .find(|d| d.json["name"] == "fetched.txt")
        .unwrap();
    assert_eq!(
        fetched.json["outputs"],
        json!({ "out": { "hash": "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=", "method": "flat" } })
    );
    assert_eq!(fetched.json["env"]["out"], fetched.outputs["out"].as_str());
    let structured = &result.derivations[&result.drv_path];
    let env = structured.json["env"].as_object().unwrap();
    assert_eq!(env.keys().collect::<Vec<_>>(), ["doc", "out"]);
    let attrs = &structured.json["structuredAttrs"];
    assert_eq!(attrs["flags"], json!({ "level": 2, "strip": true }));
    assert_eq!(attrs["deps"][1], fetched.outputs["out"].as_str());
    assert!(attrs.get("__structuredAttrs").is_none());
    // The text goes into the IDs of recipes. `==` ignores the order of the keys.
    for derivation in result.derivations.values() {
        let mut sorted = derivation.json.clone();
        sorted.sort_all_objects();
        assert_eq!(derivation.json.to_string(), sorted.to_string());
    }
}

#[test]
fn exposes_locked_source_metadata_like_call_flake() {
    let pkgs = nixpkgs();
    let lock = root_lock(&pkgs);
    let result = closure(ROOT, &lock, &[("nixpkgs", &pkgs)], "meta").unwrap();
    let drv = &result.derivations[&result.drv_path].json;
    // self.narHash is the hash of the root NAR that closure() builds.
    let root = archive(&[("flake.nix", ROOT), ("flake.lock", &lock)]);
    assert_ne!(root.hash, pkgs.hash);
    assert_eq!(
        drv["args"],
        json!([
            REV,
            &REV[..7],
            "20231114221320",
            &REV[..7],
            "1700000000",
            pkgs.hash,
            root.hash
        ])
    );
    // The root source is a whole-archive input of the derivation.
    let src = drv["env"]["src"].as_str().unwrap();
    assert!(src.ends_with("-source"), "{src}");
    assert_eq!(
        drv["inputs"]["srcs"],
        json!([src.strip_prefix("/nix/store/").unwrap()])
    );
}

#[test]
fn follows_and_source_only_inputs() {
    let pkgs = nixpkgs();
    let tool = archive(&[(
        "flakes/tool/flake.nix",
        r#"{
              inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
              outputs = { self, nixpkgs }: {
                packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.hello;
              };
            }"#,
    )]);
    let data = archive(&[
        ("hello world.txt", "spaced\n"),
        ("message.txt", "from data\n"),
        ("sub/name.nix", r#""sub""#),
        ("sub/a b.txt", "path addition\n"),
        ("sub/spaced.nix", r#"builtins.readFile (./. + "/a b.txt")"#),
    ]);
    let mut nodes = json!({
        "nixpkgs": github("pkgs", &pkgs.hash),
        "tool": github("tool", &tool.hash),
        "data": github("data", &data.hash),
    });
    nodes["tool"]["original"]["dir"] = json!("flakes/tool");
    nodes["tool"]["locked"]["dir"] = json!("flakes/tool");
    nodes["tool"]["inputs"] = json!({ "nixpkgs": ["nixpkgs"] });
    nodes["data"]["flake"] = json!(false);
    let lock = lock(
        nodes,
        json!({ "nixpkgs": "nixpkgs", "tool": "tool", "data": "data" }),
    );
    let flake = r#"{
      inputs.nixpkgs.url = "github:example/pkgs";
      inputs.tool.url = "github:example/tool?dir=flakes/tool";
      inputs.tool.inputs.nixpkgs.follows = "nixpkgs";
      inputs.data = { url = "github:example/data"; flake = false; };
      outputs = { self, nixpkgs, tool, data }: {
        packages.x86_64-linux.default = derivation {
          name = "combined";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [
            (builtins.readFile (data + "/message.txt"))
            (import "${data}/sub/name.nix")
            (builtins.readFile "${data.outPath}/message.txt")
            (if builtins.pathExists "${data}/missing" then "yes" else "no")
            (builtins.concatStringsSep "," (builtins.attrNames (builtins.readDir data)))
            (builtins.readFile "${data}/hello world.txt")
            (import "${data}/sub/spaced.nix")
          ];
          tool = tool.packages.x86_64-linux.default;
          hello = nixpkgs.legacyPackages.x86_64-linux.hello;
        };
      };
    }"#;
    let inputs = [("nixpkgs", &pkgs), ("tool", &tool), ("data", &data)];
    let result = closure(flake, &lock, &inputs, "default").unwrap();
    let drv = &result.derivations[&result.drv_path].json;
    assert_eq!(
        drv["args"],
        json!([
            "from data\n",
            "sub",
            "from data\n",
            "no",
            "hello world.txt,message.txt,sub",
            "spaced\n",
            "path addition\n"
        ])
    );
    // Through follows, the tool's nixpkgs is the same value as the root's.
    assert_eq!(drv["env"]["tool"], drv["env"]["hello"]);
    assert_eq!(names(&result), ["combined", "hello"]);
}

// Nix 2.36.0 produced both derivations from each of these declarations:
// the flag in the lock decides whether flake.nix is evaluated.
#[test]
fn the_locked_flake_flag_matches_nix_2_36() {
    const FLAKE: &str = r#"{
      inputs.d = { url = "github:example/src"; };
      outputs = { self, d }: {
        packages.x86_64-linux.default = derivation {
          name = "flag";
          system = "x86_64-linux";
          builder = "/bin/sh";
          attrs = builtins.attrNames d;
          value = d.v or "none";
          src = d.outPath;
        };
      };
    }"#;
    let build = |repo: &str, declared: &str, lock: &str, inputs: &[(&str, &Archive)]| {
        let flake = FLAKE.replace("src\"; }", &format!("{repo}\"; {declared} }}"));
        closure(&flake, lock, inputs, "default").map(|c| c.drv_path)
    };
    let src = archive(&[
        ("flake.nix", "{ outputs = { self }: { v = \"flake\"; }; }\n"),
        ("file", "hello\n"),
    ]);
    for (locked, drv) in [
        (true, "cgr3q694a6xdhnys9jm43qmszc5y2gvw"),
        (false, "lym0cfc3pfrw6c4pq5vw224yls41f2wg"),
    ] {
        let mut node = github("src", &src.hash);
        if !locked {
            node["flake"] = json!(false);
        }
        let lock = lock(json!({ "d": node }), json!({ "d": "d" }));
        for declared in ["", "flake = false;"] {
            assert_eq!(
                build("src", declared, &lock, &[("d", &src)]).unwrap(),
                format!("/nix/store/{drv}-flag.drv")
            );
        }
        // The flag never excuses a declaration of another source.
        assert!(build("other", "flake = false;", &lock, &[("d", &src)]).is_err());
    }

    // An input evaluated as a flake needs its own inputs in the lock.
    let dep = archive(&[(
        "flake.nix",
        "{\n  inputs.o.url = \"github:example/other\";\n  outputs = { self, o }: { v = \"flake ${o.v}\"; };\n}\n",
    )]);
    let other = archive(&[("flake.nix", "{ outputs = { self }: { v = \"other\"; }; }\n")]);
    let mut nodes = json!({ "d": github("dep", &dep.hash), "o": github("other", &other.hash) });
    nodes["o"]["locked"]["rev"] = json!("1".repeat(40));
    nodes["d"]["inputs"] = json!({ "o": "o" });
    let complete = lock(nodes, json!({ "d": "d" }));
    assert_eq!(
        build(
            "dep",
            "flake = false;",
            &complete,
            &[("d", &dep), ("o", &other)]
        )
        .unwrap(),
        "/nix/store/n0vqlzzya150amx2349n09qw37yb0q43-flag.drv"
    );
    let missing = lock(
        json!({ "d": github("dep", &dep.hash) }),
        json!({ "d": "d" }),
    );
    assert!(build("dep", "flake = false;", &missing, &[("d", &dep)]).is_err());

    // Nor can a tree without flake.nix be one.
    let plain = archive(&[("x", "x\n")]);
    let lock = lock(
        json!({ "d": github("src", &plain.hash) }),
        json!({ "d": "d" }),
    );
    assert!(build("src", "flake = false;", &lock, &[("d", &plain)]).is_err());
}

#[test]
fn empty_follows_uses_the_root_and_rejects_demanded_recursion() {
    let child = archive(&[(
        "flake.nix",
        r#"{
          inputs.dep = { url = "github:rust-lang/rust-analyzer/nightly"; flake = false; };
          outputs = { self, dep }: {
            value = dep.marker;
            cyclic = dep.cyclic;
          };
        }"#,
    )]);
    let mut node = github("child", &child.hash);
    node["inputs"] = json!({ "dep": [] });
    let lock = lock(
        json!({ "child": node }),
        json!({
            "child": "child", "alias": ["child", "dep"]
        }),
    );
    let flake = r#"{
      inputs.child.url = "github:example/child";
      inputs.child.inputs.dep.follows = "";
      inputs.alias.follows = "child/dep";
      outputs = { self, child, alias }: {
        marker = "root marker";
        cyclic = child.cyclic;
        packages.x86_64-linux.default = derivation {
          name = "follows-root";
          system = "x86_64-linux";
          builder = "/ignore";
          args = [ child.value alias.marker ];
        };
        packages.x86_64-linux.loop = derivation {
          name = "loop";
          system = "x86_64-linux";
          builder = "/ignore";
          args = [ self.cyclic ];
        };
      };
    }"#;
    let inputs = [("child", &child)];
    let result = closure(flake, &lock, &inputs, "default").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/am60haik4zjh962xdc8nmj627va63x64-follows-root.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/0gnd74as6nvgkg6bqvg58ci84rrlyasq-follows-root"
    );
    assert_eq!(
        result.derivations[&result.drv_path].json["args"],
        json!(["root marker", "root marker"])
    );

    let error = closure(flake, &lock, &inputs, "loop").unwrap_err();
    assert!(error.to_string().contains("infinite recursion"), "{error}");
    // As in Nix 2.36, a path of slashes alone has no component to select.
    for path in ["/", "//"] {
        let slashes = flake.replace("follows = \"\"", &format!("follows = \"{path}\""));
        assert_eq!(
            closure(&slashes, &lock, &inputs, "default").unwrap(),
            result
        );
    }
    for path in ["child", "/child", ".", "/."] {
        let mismatch = flake.replace("follows = \"\"", &format!("follows = \"{path}\""));
        assert!(matches!(
            closure(&mismatch, &lock, &inputs, "default"),
            Err(Error::Inputs(_))
        ));
    }
}

// Nix 2.36.0 produced this derivation from the same lock, whose halves
// spell one GitHub repository differently.
#[test]
fn github_name_case_in_a_lock_matches_nix_2_36() {
    let data = archive(&[
        ("flake.nix", "{ outputs = { self }: { v = \"flake\"; }; }\n"),
        ("file", "hello\n"),
    ]);
    let mut node = github("data", &data.hash);
    node["original"] = json!({ "type": "github", "owner": "Example", "repo": "Data" });
    let flake = r#"{
      inputs.d.url = "github:Example/Data";
      outputs = { self, d }: {
        packages.x86_64-linux.default = derivation {
          name = "flag";
          system = "x86_64-linux";
          builder = "/bin/sh";
          attrs = builtins.attrNames d;
          value = d.v or "none";
          src = d.outPath;
        };
      };
    }"#;
    let lock = lock(json!({ "d": node }), json!({ "d": "d" }));
    let result = closure(flake, &lock, &[("d", &data)], "default").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/cgr3q694a6xdhnys9jm43qmszc5y2gvw-flag.drv"
    );
}

/// Inputs that follow each other or themselves evaluate until their outputs
/// demand each other.
#[test]
fn inputs_that_follow_each_other_are_lazy() {
    let flake = |other: &str| {
        archive(&[(
            "flake.nix",
            &format!(
                r#"{{
                  inputs.{other}.url = "github:example/{other}";
                  inputs.own.url = "github:example/elsewhere";
                  outputs = {{ self, own, {other} }}: {{
                    name = "not {other}";
                    others = {other}.name + ", " + own.name;
                    loop = {other}.loop;
                  }};
                }}"#
            ),
        )])
    };
    let (devenv, cachix) = (flake("cachix"), flake("devenv"));
    let node = |name: &str, other: &str, archive: &Archive| {
        let mut node = github(name, &archive.hash);
        node["inputs"] = json!({ "own": [name], other: [other] });
        node
    };
    let lock = lock(
        json!({
            "devenv": node("devenv", "cachix", &devenv),
            "cachix": node("cachix", "devenv", &cachix),
        }),
        json!({ "devenv": "devenv", "cachix": "cachix" }),
    );
    let root = r#"{
      inputs.devenv = {
        url = "github:example/devenv";
        inputs = { cachix.follows = "cachix"; own.follows = "devenv"; };
      };
      inputs.cachix = {
        url = "github:example/cachix";
        inputs = { devenv.follows = "devenv"; own.follows = "cachix"; };
      };
      outputs = { self, devenv, cachix }:
        let
          named = arg: derivation {
            name = "follows";
            system = "x86_64-linux";
            builder = "/ignore";
            args = arg;
          };
        in {
          packages.x86_64-linux.default = named [ devenv.others cachix.others ];
          packages.x86_64-linux.loop = named [ devenv.loop ];
        };
    }"#;
    let inputs = [("devenv", &devenv), ("cachix", &cachix)];
    let result = closure(root, &lock, &inputs, "default").unwrap();
    assert_eq!(
        result.derivations[&result.drv_path].json["args"],
        json!(["not devenv, not cachix", "not cachix, not devenv"])
    );
    let error = closure(root, &lock, &inputs, "loop").unwrap_err();
    assert!(error.to_string().contains("infinite recursion"), "{error}");
    // The declarations are still compared with the lock.
    let stale = root.replace(r#"cachix.follows = "cachix"; "#, "");
    let error = closure(&stale, &lock, &inputs, "default").unwrap_err();
    assert!(matches!(error, Error::Inputs(_)), "{error:?}");
}

#[test]
fn rejects_mismatched_archives_locks_and_declarations() {
    let pkgs = nixpkgs();
    let other = archive(&[("flake.nix", PKGS_FLAKE)]);
    let lock = root_lock(&pkgs);
    let wrong = closure(ROOT, &lock, &[("nixpkgs", &other)], "default").unwrap_err();
    assert!(matches!(wrong, Error::Inputs(_)), "{wrong:?}");
    let missing = closure(ROOT, &lock, &[], "default").unwrap_err();
    assert!(matches!(missing, Error::Inputs(_)), "{missing:?}");
    // The declared URL must agree with the lock.
    let moved = ROOT.replace("example/pkgs", "example/moved");
    let stale = closure(&moved, &lock, &[("nixpkgs", &pkgs)], "default").unwrap_err();
    assert!(matches!(stale, Error::Inputs(_)), "{stale:?}");

    // The root's own flake.lock must be the lock being evaluated.
    let root = archive(&[("flake.nix", ROOT), ("flake.lock", "{}")]);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let source = LargeSource::verify(&pkgs.nar, &pkgs.hash).unwrap();
    let inputs = BTreeMap::from([("nixpkgs".to_owned(), &source)]);
    assert!(flake_closure(&lock, &root, &inputs, SYSTEM, "default").is_err());
}

#[test]
fn unsupported_features_name_the_builtin_and_position() {
    let pkgs = nixpkgs();
    let lock = root_lock(&pkgs);
    let flake = ROOT.replace(
        "packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.greet;",
        "packages.x86_64-linux.default = builtins.fetchMercurial { url = \"x\"; };",
    );
    let error = closure(&flake, &lock, &[("nixpkgs", &pkgs)], "default").unwrap_err();
    let Error::At {
        file, line, error, ..
    } = &error
    else {
        panic!("{error:?}");
    };
    assert!(file.ends_with("-source/flake.nix"), "{file}");
    assert_eq!(*line, 4);
    assert_eq!(**error, Error::UnsupportedBuiltin("fetchMercurial".into()));
    let message = closure(&flake, &lock, &[("nixpkgs", &pkgs)], "default")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("builtins.fetchMercurial") && message.contains("flake.nix:4:"),
        "{message}"
    );
}

#[test]
fn the_closure_records_the_selected_output_name() {
    let flake = r#"{
      outputs = { self }:
        let
          drv = derivation {
            name = "multi";
            system = "x86_64-linux";
            builder = "/bin/sh";
            outputs = [ "out" "dev" ];
          };
        in {
          packages.x86_64-linux = {
            default = drv;
            dev = drv.dev;
            bare = builtins.removeAttrs drv [ "outputName" ];
            odd = drv // { outputName = 1; };
            thrown = drv // { outputName = throw "unused"; };
            asserted = drv // { outputName = assert false; "out"; };
            aborted = drv // { outputName = abort "fatal"; };
          };
          # nix develop never reads outputName, so even abort is unused.
          devShells.x86_64-linux.default = drv // { outputName = abort "unused"; };
        };
    }"#;
    let lock = lock(json!({}), json!({}));
    let default = closure(flake, &lock, &[], "default").unwrap();
    assert_eq!(default.output_name.as_deref(), Some("out"));
    assert_eq!(default.outputs().keys().collect::<Vec<_>>(), ["dev", "out"]);
    let dev = closure(flake, &lock, &[], "dev").unwrap();
    assert_eq!(
        (dev.drv_path.as_str(), dev.output_name.as_deref()),
        (default.drv_path.as_str(), Some("dev"))
    );
    let bare = closure(flake, &lock, &[], "bare").unwrap();
    assert_eq!(bare.output_name.as_deref(), Some("out"));
    // Like Nix, a non-string outputName fails only once the default output
    // is needed, so the closure still evaluates.
    // So does one that fails as builtins.tryEval would catch.
    for name in ["odd", "thrown", "asserted"] {
        let odd = closure(flake, &lock, &[], name).unwrap();
        assert_eq!(
            (odd.drv_path.as_str(), odd.output_name),
            (default.drv_path.as_str(), None),
            "{name}"
        );
    }
    let error = closure(flake, &lock, &[], "aborted").unwrap_err();
    assert!(error.to_string().contains("fatal"), "{error}");
    let root = archive(&[("flake.nix", flake), ("flake.lock", &lock)]);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let shell = installable_closure(
        &lock,
        &root,
        &BTreeMap::new(),
        SYSTEM,
        Installable::DevShell(None),
    )
    .unwrap();
    assert_eq!(
        (shell.drv_path, shell.output_name),
        (default.drv_path, None)
    );
}

#[test]
fn extra_sha256_sri_padding_is_preserved_in_the_recipe_only() {
    // Nix 2.36.0 derivation show on this synthetic fixed output.
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = "hash-probe"; system = "aarch64-darwin"; builder = "/ignore";
            outputHash = "HASH"; outputHashMode = "recursive";
        };
    }; }"#;
    let lock = lock(json!({}), json!({}));
    let plan = |hash: &str| closure(&flake.replace("HASH", hash), &lock, &[], "default");
    let canonical = "sha256-AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    let padded = format!("{canonical}=");
    let result = plan(&padded).unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/qf98x57x6w8dxpsy32qq49jhz4wzxpjq-hash-probe.drv"
    );
    let drv = &result.derivations[&result.drv_path];
    assert_eq!(drv.json["env"]["outputHash"], padded);
    assert_eq!(drv.json["outputs"]["out"]["hash"], canonical);
    assert_eq!(
        drv.outputs["out"],
        "/nix/store/lyjr1s2x9ycq3d6j99pjmn7w2ky5dzwf-hash-probe"
    );
    // Nix 2.36.0 gives each of these the same output path too.
    for loose in [
        padded.replace("8==", "9=="), // nonzero trailing bits
        padded.replace("8==", "8=A"),
        format!("{padded}="),
    ] {
        let result = plan(&loose).unwrap();
        let actual = &result.derivations[&result.drv_path];
        assert_eq!(actual.json["env"]["outputHash"], loose);
        assert_eq!(actual.json["outputs"]["out"]["hash"], canonical);
        assert_eq!(actual.outputs["out"], drv.outputs["out"]);
    }
    let short = padded.replace("8==", "==");
    assert!(plan(&short).is_err(), "{short}");
}

#[test]
fn trailing_whitespace_on_sri_output_hash_is_preserved_in_the_recipe_only() {
    // Verified against Nix 2.36.0 on this synthetic fixed-output derivation.
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = "t"; system = "x86_64-linux"; builder = "/bin/sh";
            outputHash = "HASH"; outputHashMode = "flat"; ALGO
        };
    }; }"#;
    let lock = lock(json!({}), json!({}));
    let plan = |hash: &str, algo: &str| {
        closure(
            &flake.replace("HASH", hash).replace("ALGO", algo),
            &lock,
            &[],
            "default",
        )
    };
    let canonical = "sha256-6rGUryL4Pp7c/VCoWmQ83Ha4XqkZIFQpSAK5gwZdwyQ=";
    let unpadded = canonical.strip_suffix('=').unwrap();
    let with_nl = format!("{canonical}\n");
    let result = plan(&format!("{canonical}\\n"), "").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/2w9gy16bn4y197q5lw206kprg0kbk19f-t.drv"
    );
    let drv = &result.derivations[&result.drv_path];
    assert_eq!(drv.json["env"]["outputHash"], with_nl);
    assert_eq!(drv.json["outputs"]["out"]["hash"], canonical);
    assert_eq!(
        drv.outputs["out"],
        "/nix/store/4mpdrjihdavh8b0hxy640pfih6y6ncz5-t"
    );
    // Nix ignores whatever follows the padding.
    for (suffix_expr, suffix_raw) in [
        (format!("\"{canonical} \""), " "),
        (format!("\"{canonical}\\t\""), "\t"),
        (format!("\"{canonical}\\r\\n\""), "\r\n"),
        (format!("\"{canonical}\\n\\n\""), "\n\n"),
        // nixpkgs' azure-mgmt-devtestlabs 4.0.0 ends in a stray letter.
        (format!("\"{canonical}r\""), "r"),
        (
            format!("builtins.fromJSON \"\\\"{canonical}\\\\u000c\\\"\""),
            "\x0c",
        ),
    ] {
        let res = closure(
            &flake.replace("\"HASH\"", &suffix_expr).replace("ALGO", ""),
            &lock,
            &[],
            "default",
        )
        .unwrap();
        let drv = &res.derivations[&res.drv_path];
        assert_eq!(
            drv.json["env"]["outputHash"],
            format!("{canonical}{suffix_raw}")
        );
        assert_eq!(drv.json["outputs"]["out"]["hash"], canonical);
        assert_eq!(
            drv.outputs["out"],
            "/nix/store/4mpdrjihdavh8b0hxy640pfih6y6ncz5-t"
        );
    }
    // Unpadded SRI skips only trailing '\n'; space, tab, CRLF, and FF stay rejected.
    for (suffix_expr, suffix_raw) in [
        (format!("\"{unpadded}\\n\""), "\n"),
        (format!("\"{unpadded}\\n\\n\""), "\n\n"),
    ] {
        let res = closure(
            &flake.replace("\"HASH\"", &suffix_expr).replace("ALGO", ""),
            &lock,
            &[],
            "default",
        )
        .unwrap();
        let drv = &res.derivations[&res.drv_path];
        assert_eq!(
            drv.json["env"]["outputHash"],
            format!("{unpadded}{suffix_raw}")
        );
        assert_eq!(drv.json["outputs"]["out"]["hash"], canonical);
        assert_eq!(
            drv.outputs["out"],
            "/nix/store/4mpdrjihdavh8b0hxy640pfih6y6ncz5-t"
        );
    }
    for suffix_expr in [
        format!("\"{unpadded} \""),
        format!("\"{unpadded}\\t\""),
        format!("\"{unpadded}\\r\\n\""),
        format!("builtins.fromJSON \"\\\"{unpadded}\\\\u000c\\\"\""),
    ] {
        assert!(
            closure(
                &flake.replace("\"HASH\"", &suffix_expr).replace("ALGO", ""),
                &lock,
                &[],
                "default",
            )
            .is_err(),
            "unpadded SRI should reject {suffix_expr}"
        );
    }
    // Leading whitespace and non-SRI trailing whitespace stay rejected.
    assert!(plan(&format!("\\n{canonical}"), "").is_err());
    assert!(
        plan(
            "0000000000000000000000000000000000000000000000000000000000000000\\n",
            r#"outputHashAlgo = "sha256";"#
        )
        .is_err()
    );
    assert!(
        plan(
            "0000000000000000000000000000000000000000000000000000\\n",
            r#"outputHashAlgo = "sha256";"#
        )
        .is_err()
    );
    // SHA-1 and MD5 SRI hashes (with and without trailing newline) match Nix 2.36.1.
    for (hash_expr, canonical_sri, expected_drv, expected_out) in [
        (
            "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=",
            "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=",
            "/nix/store/0ic2p3qr23wwhrcb3i808swj2aqisr25-t.drv",
            "/nix/store/mfnf4nq24ssir2a7r1gjdf8lm9wa6vks-t",
        ),
        (
            "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=\\n",
            "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=",
            "/nix/store/36lwhn2x5igdh3h67zy64whb3axzpwb3-t.drv",
            "/nix/store/mfnf4nq24ssir2a7r1gjdf8lm9wa6vks-t",
        ),
        (
            "md5-1B2M2Y8AsgTpgAmY7PhCfg==",
            "md5-1B2M2Y8AsgTpgAmY7PhCfg==",
            "/nix/store/5n9dczwdxwp0xzj73qrxrrmh40jrb2wx-t.drv",
            "/nix/store/603f0gj91v6h17fi9z4chvh5vmdpfvaj-t",
        ),
        (
            "md5-1B2M2Y8AsgTpgAmY7PhCfg==\\n",
            "md5-1B2M2Y8AsgTpgAmY7PhCfg==",
            "/nix/store/8xwmbk4gyxr7pw6npi5bvwgm131pprrz-t.drv",
            "/nix/store/603f0gj91v6h17fi9z4chvh5vmdpfvaj-t",
        ),
    ] {
        let res = plan(hash_expr, "").unwrap();
        assert_eq!(res.drv_path, expected_drv);
        let drv = &res.derivations[&res.drv_path];
        assert_eq!(drv.json["outputs"]["out"]["hash"], canonical_sri);
        assert_eq!(drv.outputs["out"], expected_out);
    }
    // Single '=' padding on 2-pad SHA-512/MD5 SRI (e.g. nixpkgs ghostscript-10.02.1)
    // is accepted by Nix and normalized in the output digest while preserved in env.
    for (single_pad, canonical_sri) in [
        (
            "sha512-7g91TBvYoYQorRTqo+rYD/i5YnWvUBLnqDhPHxBJDaBW7smuPMeRp6E6JOFuVN9bzN0QnH1ToUU0u9c2CjALEQ=",
            "sha512-7g91TBvYoYQorRTqo+rYD/i5YnWvUBLnqDhPHxBJDaBW7smuPMeRp6E6JOFuVN9bzN0QnH1ToUU0u9c2CjALEQ==",
        ),
        (
            "md5-1B2M2Y8AsgTpgAmY7PhCfg=",
            "md5-1B2M2Y8AsgTpgAmY7PhCfg==",
        ),
    ] {
        let single = plan(single_pad, "").unwrap();
        let full = plan(canonical_sri, "").unwrap();
        let drv = &single.derivations[&single.drv_path];
        assert_eq!(drv.json["env"]["outputHash"], single_pad);
        assert_eq!(drv.json["outputs"]["out"]["hash"], canonical_sri);
        assert_eq!(
            drv.outputs["out"],
            full.derivations[&full.drv_path].outputs["out"]
        );
    }
}

#[test]
fn filter_source_captures_the_named_nar_with_executable_metadata() {
    let flake = r#"{
      outputs = { self }: { packages.x86_64-linux.default = derivation {
        name = "fixture";
        system = "x86_64-linux";
        builder = "/ignore";
        src = builtins.filterSource (p: t: builtins.baseNameOf p == "keep") ./data;
      }; };
    }"#;
    let root = nar_from_files([
        ("flake.nix", flake.as_bytes(), false),
        ("data/keep", b"one", true),
        ("data/drop", b"two", false),
    ])
    .unwrap();
    let verified = LargeSource::verify(&root, &nar_hash(&root)).unwrap();
    let lock = lock(json!({}), json!({}));
    let result = flake_closure(&lock, &verified, &BTreeMap::new(), SYSTEM, "default").unwrap();
    // Independently evaluated with Nix 2.36.
    let path = "/nix/store/j78p613av05f1g4s86xq1820za66h3ir-data";
    let nar = nar_from_files([("keep", b"one".as_slice(), true)]).unwrap();
    assert_eq!(result.sources, [path.to_owned()].into());
    assert_eq!(result.generated_sources, [(path.to_owned(), nar)].into());
}

#[test]
fn release_tarballs_require_the_pinned_nar_before_evaluation() {
    check_release_tarball(
        "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz",
        "https://releases.nixos.org/nixos/unstable/nixos-26.11pre1234.0123456789ab/nixexprs.tar.xz",
    );
    check_release_tarball(
        "https://channels.nixos.org/nixos-25.11/nixexprs.tar.xz",
        "https://releases.nixos.org/nixos/25.11/nixos-25.11.12484.0123456789ab/nixexprs.tar.xz",
    );
}

fn check_release_tarball(channel: &str, url: &str) {
    let pkgs = nixpkgs();
    let flake = ROOT.replace("github:example/pkgs", channel);
    let node = json!({
        "original":{"type":"tarball","url":channel},
        "locked":{"type":"tarball","url":url,
            "rev":REV,"lastModified":123,"narHash":pkgs.hash}
    });
    let lock = lock(json!({"nixpkgs":node}), json!({"nixpkgs":"nixpkgs"}));
    let inputs = [("nixpkgs", &pkgs)];
    let actual = closure(&flake, &lock, &inputs, "default").unwrap();
    let expected = closure(ROOT, &root_lock(&pkgs), &inputs, "default").unwrap();
    assert_eq!(actual.drv_path, expected.drv_path);
    let changed = archive(&[("flake.nix", PKGS_FLAKE)]);
    let wrong = closure(&flake, &lock, &[("nixpkgs", &changed)], "default").unwrap_err();
    assert!(matches!(wrong, Error::Inputs(_)), "{wrong:?}");
}

#[test]
fn nested_parent_follows_is_lazy_as_in_nix_2_36() {
    let root = r#"{
      inputs.parent.url = "github:example/parent";
      outputs = { self, parent }: {
        packages.x86_64-linux.default = derivation {
          name = parent.childName;
          builder = "/never";
          system = "x86_64-linux";
        };
      };
    }"#;
    let parent = r#"{
      inputs.child.url = "github:example/child";
      inputs.child.inputs.back.follows = "";
      outputs = { self, child }: {
        label = "via-parent";
        childName = child.result;
      };
    }"#;
    let child = archive(&[(
        "flake.nix",
        r#"{
      inputs.back.url = "github:example/parent";
      outputs = { self, back }: { result = back.label; };
    }"#,
    )]);
    let run = |source: &str| {
        let mid = archive(&[("flake.nix", source)]);
        let pin = |repo: &str, hash: &str, inputs: Value| {
            json!({
              "original":{"type":"github","owner":"example","repo":repo},
              "locked":{"type":"github","owner":"example","repo":repo,"rev":REV,
                        "lastModified":1700000000,"narHash":hash},
              "inputs": inputs
            })
        };
        let lock = lock(
            json!({
                "mid":pin("parent",&mid.hash,json!({"child":"child"})),
                "child":pin("child",&child.hash,json!({"back":["parent"]})),
            }),
            json!({"parent":"mid"}),
        );
        closure(root, &lock, &[("mid", &mid), ("child", &child)], "default")
    };
    let result = run(parent).unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/rbqzwz9jkvpqrdbwi7irz13dbbzkjk7y-via-parent.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/396x8g628sbqay7q7pxd5f752cnyw0fc-via-parent"
    );
    let error = run(&parent.replace("\"via-parent\"", "child.result")).unwrap_err();
    assert_eq!(error.root(), &Error::Recursion);
}

#[test]
fn an_input_that_follows_its_own_flake_is_lazy_as_in_nix_2_36() {
    const ROOT: &str = r#"{
      inputs.dep.url = "github:example/dep";
      outputs = { self, dep }: {
        packages.x86_64-linux.default = derivation {
          name = "${dep.viaStub}-${if dep.same then "same" else "other"}";
          builder = "/never";
          system = "x86_64-linux";
        };
      };
    }"#;
    let child = r#"{
      inputs.stub.follows = "";
      outputs = { self, stub }: {
        label = "own";
        same = stub.narHash == self.narHash;
        viaStub = stub.label;
      };
    }"#;
    let mid = archive(&[(
        "flake.nix",
        r#"{
      inputs.child.url = "github:example/child";
      outputs = { self, child }: { inherit (child) same viaStub; };
    }"#,
    )]);
    let run = |child: &str, nested: bool, stub: Value| {
        let child = archive(&[("flake.nix", child)]);
        let node = |repo: &str, hash: &str, inputs: Value| {
            let mut node = github(repo, hash);
            node["inputs"] = inputs;
            node
        };
        let inputs = json!({ "stub": stub });
        let (nodes, dep) = if nested {
            let mid = node("dep", &mid.hash, json!({"child":"child"}));
            let child = node("child", &child.hash, inputs);
            (json!({"mid":mid,"child":child}), "mid")
        } else {
            (json!({"child":node("dep", &child.hash, inputs)}), "child")
        };
        let lock = lock(nodes, json!({ "dep": dep }));
        let all = [("mid", &mid), ("child", &child)];
        closure(ROOT, &lock, &all[usize::from(!nested)..], "default")
    };
    for (nested, path) in [(false, json!(["dep"])), (true, json!(["dep", "child"]))] {
        assert_eq!(
            run(child, nested, path.clone()).unwrap().drv_path,
            "/nix/store/dkrrsnwxh1fn7fnkikjk24ack7fl15s5-own-same.drv"
        );
        let loops = child.replace("\"own\"", "stub.label");
        let error = run(&loops, nested, path).unwrap_err();
        assert_eq!(error.root(), &Error::Recursion);
        // Only an alias can lead back, never a second copy of the node.
        let error = run(child, nested, json!("child")).unwrap_err();
        let Error::Inputs(error) = error.root() else {
            panic!("{error}");
        };
        assert_eq!(**error, jdix_nix_eval::locked_inputs::Error::Cycle);
    }
    // The declaration names the flake itself, not the one around it. Nix 2.36
    // uses such an edited lock as written, but jdix checks it against flake.nix.
    let error = run(child, true, json!(["dep"])).unwrap_err();
    assert_eq!(
        error.to_string(),
        "checking flake inputs: flake node \"child\": input \"dep/child/stub\" does not match its lock declaration: the flake.nix of \"dep/child\" has follows \"dep/child\", but flake.lock has follows \"dep\""
    );
}

#[test]
fn stale_sibling_follows_adds_no_child_input_as_in_nix_2_36() {
    let root = r#"{
      inputs.nixpkgs.url = "github:example/pkgs";
      inputs.crane.url = "github:example/crane";
      inputs.crane.inputs.nixpkgs.follows = "nixpkgs";
      outputs = { self, nixpkgs, crane }: {
        packages.x86_64-linux.default = derivation {
          name = crane.label + nixpkgs.label;
          builder = "/never";
          system = "x86_64-linux";
        };
      };
    }"#;
    let child = r#"{ outputs = { self, ... }@inputs: {
        label = if inputs ? nixpkgs then "injected-" else "plain-";
    }; }"#;
    let run = |source: &str, child: &str| {
        let pkgs = archive(&[(
            "flake.nix",
            r#"{ outputs = { self }: { label = "pkgs"; }; }"#,
        )]);
        let crane = archive(&[("flake.nix", child)]);
        let lock = lock(
            json!({
                "mid":github("pkgs",&pkgs.hash),
                "child":github("crane",&crane.hash),
            }),
            json!({"nixpkgs":"mid","crane":"child"}),
        );
        closure(
            source,
            &lock,
            &[("mid", &pkgs), ("child", &crane)],
            "default",
        )
    };
    let result = run(root, child).unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/kc033fzi8ycm36rx67rb05bmqhrwvh32-plain-pkgs.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/1shk7s64x1f8bn0hdihss3cmvj1i6j1l-plain-pkgs"
    );

    // Nix 2.36.0 gives an argument the override, also instead of its default.
    let lock_child = |child: &str| {
        let pkgs = archive(&[(
            "flake.nix",
            r#"{ outputs = { self }: { label = "pkgs"; }; }"#,
        )]);
        let crane = archive(&[("flake.nix", child)]);
        let mut crane_node = github("crane", &crane.hash);
        crane_node["inputs"] = json!({"nixpkgs": ["nixpkgs"]});
        let lock = lock(
            json!({"mid": github("pkgs", &pkgs.hash), "child": crane_node}),
            json!({"nixpkgs": "mid", "crane": "child"}),
        );
        closure(root, &lock, &[("mid", &pkgs), ("child", &crane)], "default")
    };
    for argument in ["nixpkgs", r#"nixpkgs ? { label = "default"; }"#] {
        let child =
            format!("{{ outputs = {{ self, {argument} }}: {{ label = nixpkgs.label; }}; }}");
        let drv_path = lock_child(&child).unwrap().drv_path;
        assert!(drv_path.ends_with("-pkgspkgs.drv"), "{drv_path}");
    }

    // The child may have renamed or dropped the input the parent overrides.
    let renamed = root.replace("nixpkgs.follows", "pkgs.follows");
    assert_eq!(run(&renamed, child).unwrap().drv_path, result.drv_path);
    // A Boolean flake flag beside follows has no effect, as on a live override.
    for flag in ["false", "true"] {
        let flagged = renamed.replace(
            "outputs = { self, nixpkgs, crane }",
            &format!(
                "inputs.crane.inputs.pkgs.flake = {flag}; outputs = {{ self, nixpkgs, crane }}"
            ),
        );
        assert_eq!(run(&flagged, child).unwrap().drv_path, result.drv_path);
        for bad in ["0", "\"false\"", "null"] {
            let bad = flagged.replace(&format!("flake = {flag}"), &format!("flake = {bad}"));
            assert!(run(&bad, child).is_err(), "{bad}");
        }
    }
    let undeclared = child.replace("nixpkgs", "pkgs");
    assert_eq!(
        run(&renamed, &undeclared).unwrap().drv_path,
        result.drv_path
    );
    for bad in [
        root.replace("nixpkgs.follows", "\"1bad\".follows"),
        // Nix 2.36: 'self' input attribute not allowed
        root.replace("nixpkgs.follows", "self.follows"),
        root.replace("nixpkgs.follows", "self.inputs.x.follows"),
        root.replace("follows = \"nixpkgs\"", "follows = \"missing\""),
        root.replace("follows = \"nixpkgs\"", "follows = \"\""),
        root.replace("follows = \"nixpkgs\"", "follows = \"nixpkgs/x\""),
        root.replace("follows = \"nixpkgs\"", "follows = \"crane\""),
        root.replace("follows = \"nixpkgs\"", "follows = throw \"ignored\""),
        root.replace("nixpkgs.follows", "nixpkgs.url"),
    ] {
        assert!(run(&bad, child).is_err(), "{bad}");
    }
    let missing = child.replace(
        "outputs =",
        r#"inputs.nixpkgs.url = "github:example/pkgs"; outputs ="#,
    );
    assert!(run(root, &missing).is_err());
    // A child that does declare or require the input still needs an edge.
    let renamed_missing = missing.replace("inputs.nixpkgs.url", "inputs.pkgs.url");
    assert!(run(&renamed, &renamed_missing).is_err());
    let required = child.replace("{ self, ... }@inputs", "{ self, pkgs, ... }@inputs");
    assert!(run(&renamed, &required).is_err());
}

// Checked against Nix 2.36.0: a stale override is ignored even if the sibling
// it names is itself a follows, in the root or because the root replaced it.
#[test]
fn stale_follows_can_name_a_sibling_that_follows_another_input() {
    let pkgs = archive(&[(
        "flake.nix",
        r#"{ outputs = { self }: { label = "pkgs"; }; }"#,
    )]);
    let shell = archive(&[(
        "flake.nix",
        r#"{ outputs = { self, ... }@inputs: {
            label = if inputs ? utils then "injected-" else "plain-";
        }; }"#,
    )]);
    let middle = archive(&[(
        "flake.nix",
        r#"{
          inputs.nixpkgs.url = "github:example/pkgs";
          inputs.shell.url = "github:example/shell";
          inputs.shell.inputs.utils.follows = "nixpkgs";
          outputs = { self, nixpkgs, shell }: { label = shell.label + nixpkgs.label; };
        }"#,
    )]);
    let body = |inputs: &str, arguments: &str, name: &str| {
        format!(
            r#"{{
              inputs = {{ middle.url = "github:example/middle"; {inputs} }};
              outputs = {{ self, middle, {arguments} }}: {{
                packages.x86_64-linux.default = derivation {{
                  name = {name}; builder = "/never"; system = "x86_64-linux";
                }};
              }};
            }}"#
        )
    };
    let nodes = |middle_pkgs| {
        json!({
            "pkgs": github("pkgs", &pkgs.hash),
            "shell": github("shell", &shell.hash),
            "middle": {
                "inputs": {"nixpkgs": middle_pkgs, "shell": "shell"},
                "locked": github("middle", &middle.hash)["locked"],
                "original": github("middle", &middle.hash)["original"],
            },
        })
    };
    let sources = [("pkgs", &pkgs), ("shell", &shell), ("middle", &middle)];
    let replaced = |target: &str| {
        let root = body(
            r#"nixpkgs.url = "github:example/pkgs"; middle.inputs.nixpkgs.follows = "nixpkgs";"#,
            "nixpkgs",
            "middle.label",
        );
        let lock = lock(
            nodes(json!([target])),
            json!({"nixpkgs": "pkgs", "middle": "middle"}),
        );
        closure(&root, &lock, &sources, "default")
    };
    let result = replaced("nixpkgs").unwrap();
    assert!(result.drv_path.ends_with("-plain-pkgs.drv"));
    assert!(replaced("middle").is_err());

    let mut nodes = nodes(json!("pkgs"));
    nodes["shell_2"] = github("shell", &shell.hash);
    let lock = lock(
        nodes,
        json!({"nixpkgs": ["middle", "nixpkgs"], "middle": "middle", "shell": "shell_2"}),
    );
    let sources = [
        ("pkgs", &pkgs),
        ("shell", &shell),
        ("shell_2", &shell),
        ("middle", &middle),
    ];
    let own = |target: &str| {
        let root = body(
            &format!(
                r#"nixpkgs.follows = "middle/nixpkgs"; shell.url = "github:example/shell";
                shell.inputs.utils.follows = "{target}";"#
            ),
            "nixpkgs, shell",
            "shell.label + nixpkgs.label",
        );
        closure(&root, &lock, &sources, "default")
    };
    assert_eq!(own("nixpkgs").unwrap().drv_path, result.drv_path);
    for target in ["missing", "shell", "", "middle/nixpkgs"] {
        assert!(own(target).is_err(), "{target}");
    }
}

#[test]
fn stale_nested_sibling_follows_adds_no_child_input() {
    let root = r#"{
      inputs.systems.url = "github:example/systems";
      inputs.devshell.url = "github:example/devshell";
      inputs.devshell.inputs.flake-utils.inputs.systems.follows = "systems";
      outputs = { self, systems, devshell }: {
        packages.x86_64-linux.default = derivation {
          name = devshell.label + systems.label;
          builder = "/never";
          system = "x86_64-linux";
        };
      };
    }"#;
    let child = r#"{ outputs = { self, ... }@inputs: {
        label = if inputs ? flake-utils || inputs ? systems then "injected-" else "plain-";
    }; }"#;
    let run = |source: &str| {
        let systems = archive(&[(
            "flake.nix",
            r#"{ outputs = { self }: { label = "systems"; }; }"#,
        )]);
        let devshell = archive(&[("flake.nix", child)]);
        let lock = lock(
            json!({
                "systems": github("systems", &systems.hash),
                "devshell": github("devshell", &devshell.hash),
            }),
            json!({"systems": "systems", "devshell": "devshell"}),
        );
        closure(
            source,
            &lock,
            &[("systems", &systems), ("devshell", &devshell)],
            "default",
        )
    };
    let result = run(root).unwrap();
    assert!(
        result.drv_path.ends_with("-plain-systems.drv"),
        "{}",
        result.drv_path
    );

    let renamed = root.replace("systems.follows", "unknown.follows");
    assert_eq!(run(&renamed).unwrap().drv_path, result.drv_path);
    for name in ["flake-utils", "flake-utils.inputs.systems"] {
        let flagged = |flag: &str| {
            root.replace(
                "outputs = { self, systems",
                &format!(
                    "inputs.devshell.inputs.{name}.flake = {flag}; outputs = {{ self, systems"
                ),
            )
        };
        assert_eq!(run(&flagged("false")).unwrap().drv_path, result.drv_path);
        assert_eq!(run(&flagged("true")).unwrap().drv_path, result.drv_path);
        assert!(run(&flagged("0")).is_err(), "{name}");
    }
    for bad in [
        root.replace(r#"follows = "systems""#, r#"follows = throw "ignored""#),
        root.replace(r#"follows = "systems""#, r#"follows = "missing""#),
        root.replace(r#"follows = "systems""#, r#"follows = "devshell""#),
        root.replace(
            r#"systems.follows = "systems""#,
            r#"devshell.follows = "devshell""#,
        ),
        root.replace("flake-utils", r#""1bad""#),
        root.replace("flake-utils", "self"),
        root.replace("systems.follows", "self.follows"),
        root.replace(r#"inputs.systems.follows = "systems";"#, "inputs = { };"),
        root.replace(
            r#"systems.follows = "systems""#,
            r#"systems.url = "github:example/systems""#,
        ),
    ] {
        assert!(run(&bad).is_err(), "{bad}");
    }
}

#[test]
fn identical_catalogs_in_different_trees_share_the_verified_allowance() {
    let catalog = format!(
        r#"{{"entries":{{"x":{{"name":"ok"}}}}}}{}"#,
        " ".repeat(3 << 20)
    );
    let left = archive(&[("data.json", &catalog), ("pad", &" ".repeat(9 << 20))]);
    let right = archive(&[("copy.json", &catalog)]);
    let mut nodes = json!({"left":github("left",&left.hash),"right":github("right",&right.hash)});
    nodes["left"]["flake"] = json!(false);
    nodes["right"]["flake"] = json!(false);
    let lock = lock(nodes, json!({"left":"left","right":"right"}));
    let flake = r#"{
      inputs.left = { url = "github:example/left"; flake = false; };
      inputs.right = { url = "github:example/right"; flake = false; };
      outputs = { self, left, right }: {
        packages.x86_64-linux.default = derivation {
          name = "duplicate"; system = "x86_64-linux"; builder = "/ignore";
          result = let read = p: (builtins.fromJSON (builtins.readFile p)).entries.x.name;
            in builtins.seq (builtins.readFile (left + "/pad"))
               (read (left + "/data.json") + read (right + "/copy.json"));
        };
      };
    }"#;
    let graph = closure(
        flake,
        &lock,
        &[("left", &left), ("right", &right)],
        "default",
    )
    .unwrap();
    assert_eq!(
        graph.derivations[&graph.drv_path].json["env"]["result"],
        "okok"
    );
}

#[test]
fn discarded_output_dependency_keeps_verified_aterms_for_the_recipe_closure_only() {
    let flake = r#"{
      outputs = { self }: let
        system = "x86_64-linux";
        boot = derivation {
          name = "boot";
          inherit system;
          builder = "/bin/sh";
          src = ./boot.txt;
        };
        helper = derivation {
          name = "helper";
          inherit system;
          builder = "/bin/sh";
        };
        fixture = derivation {
          name = "build-fail";
          inherit system;
          builder = "${boot}/bin/sh";
          extra = ./extra.txt;
          nested = builtins.unsafeDiscardOutputDependency helper.drvPath;
        };
        unrelated = derivation {
          name = "output-only";
          inherit system;
          builder = "/bin/sh";
        };
      in {
        packages.x86_64-linux.plain = unrelated;
        packages.x86_64-linux.default = derivation {
          name = "consumer";
          inherit system unrelated;
          builder = "/bin/sh";
          fixture = builtins.unsafeDiscardOutputDependency fixture.drvPath;
        };
      };
    }"#;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("flake.lock", &lock),
        ("boot.txt", "boot\n"),
        ("extra.txt", "extra\n"),
    ]);
    let root_source = LargeSource::verify(&root.nar, &root.hash).unwrap();

    let plain = flake_closure(&lock, &root_source, &BTreeMap::new(), SYSTEM, "plain").unwrap();
    assert!(plain.source_derivations.is_empty());

    let graph = flake_closure(&lock, &root_source, &BTreeMap::new(), SYSTEM, "default").unwrap();
    let fixture_drv = graph.derivations[&graph.drv_path].json["env"]["fixture"]
        .as_str()
        .unwrap()
        .to_owned();
    let helper_drv = graph.derivations[&fixture_drv].json["env"]["nested"]
        .as_str()
        .unwrap()
        .to_owned();
    let boot_drv = graph
        .derivations
        .iter()
        .find_map(|(path, drv)| (drv.json["name"] == "boot").then(|| path.clone()))
        .unwrap();
    let unrelated_drv = plain.drv_path;

    // Only the `.drv` referenced as a source and its recursive `.drv` closure
    // (`boot` via `inputDrvs` and `helper` via `.drv` `inputSrcs`) carry ATerms;
    // the consumer itself and ordinary output-only dependencies do not.
    assert_eq!(
        graph.source_derivations.keys().cloned().collect::<Vec<_>>(),
        {
            let mut expected = vec![fixture_drv.clone(), helper_drv.clone(), boot_drv.clone()];
            expected.sort();
            expected
        }
    );
    assert!(!graph.source_derivations.contains_key(&graph.drv_path));
    assert!(!graph.source_derivations.contains_key(&unrelated_drv));

    // Every retained ATerm hashes with its declared `.drv` + source references
    // to its exact store path, without referencing derivation outputs.
    for (drv_path, aterm) in &graph.source_derivations {
        let name = &drv_path["/nix/store/".len() + 33..];
        let inputs = &graph.derivations[drv_path].json["inputs"];
        let mut refs: Vec<String> = inputs["drvs"]
            .as_object()
            .unwrap()
            .keys()
            .map(|d| format!("/nix/store/{d}"))
            .collect();
        refs.extend(
            inputs["srcs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| format!("/nix/store/{}", s.as_str().unwrap())),
        );
        let ref_slices: Vec<&str> = refs.iter().map(String::as_str).collect();
        assert_eq!(
            jdix_store::identity::text(name, aterm.as_bytes(), &ref_slices).unwrap(),
            *drv_path
        );
    }
}

#[test]
fn retains_only_reachable_builtins_to_file_generated_texts_and_transitive_references() {
    let flake = r##"{
      outputs = { self }: let
        unused = builtins.toFile "unused.txt" "never referenced\n";
        plain = builtins.toFile "builder.sh" "#!/bin/sh\necho ok > $out\n";
        inner = builtins.toFile "inner.tsv" "data=${./extra.txt}\n";
        fixture = derivation {
          name = "fixture";
          system = "x86_64-linux";
          builder = "/bin/sh";
        };
        outer = builtins.toFile "outer.txt" "inner=${inner}\nfixture=${builtins.unsafeDiscardOutputDependency fixture.drvPath}\n";
      in {
        packages.x86_64-linux.plain = derivation {
          name = "plain-consumer";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ plain ];
        };
        packages.x86_64-linux.chained = derivation {
          name = "chained-consumer";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ outer ];
        };
        packages.x86_64-linux.unused_holder = derivation {
          name = "unused-holder";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ unused ];
        };
      };
    }"##;
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("flake.lock", &lock),
        ("extra.txt", "extra-bytes\n"),
    ]);
    let root_source = LargeSource::verify(&root.nar, &root.hash).unwrap();

    // Plain builtins.toFile (builder.sh / .tsv pattern)
    let plain = flake_closure(&lock, &root_source, &BTreeMap::new(), SYSTEM, "plain").unwrap();
    let plain_path = plain.derivations[&plain.drv_path].json["args"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(plain.generated_texts.len(), 1);
    assert!(!plain.generated_sources.contains_key(&plain_path));
    assert_eq!(
        plain.generated_texts[&plain_path],
        jdix_nix_eval::verified::GeneratedText {
            contents: b"#!/bin/sh\necho ok > $out\n".to_vec(),
            references: BTreeSet::new(),
        }
    );

    // Chained builtins.toFile -> builtins.toFile -> copied source + .drv
    let chained = flake_closure(&lock, &root_source, &BTreeMap::new(), SYSTEM, "chained").unwrap();
    let outer_path = chained.derivations[&chained.drv_path].json["args"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let extra_path = chained
        .generated_sources
        .keys()
        .find(|p| p.ends_with("-extra.txt"))
        .expect("transitive copied source referenced by inner toFile must be exported")
        .clone();
    let inner_path = chained
        .generated_texts
        .keys()
        .find(|p| p.ends_with("-inner.tsv"))
        .expect("chained inner toFile must be retained")
        .clone();
    let fixture_drv = chained
        .source_derivations
        .keys()
        .find(|p| p.ends_with("-fixture.drv"))
        .expect("referenced .drv must be retained in source_derivations")
        .clone();

    assert_eq!(chained.generated_texts.len(), 2);
    assert!(chained.sources.contains(&outer_path));
    assert!(chained.sources.contains(&inner_path));
    assert!(chained.sources.contains(&extra_path));
    assert!(!chained.generated_sources.contains_key(&outer_path));
    assert!(!chained.generated_sources.contains_key(&inner_path));
    assert_eq!(
        chained.generated_texts[&inner_path].references,
        BTreeSet::from([extra_path.clone()])
    );
    assert_eq!(
        chained.generated_texts[&outer_path].references,
        BTreeSet::from([inner_path.clone(), fixture_drv.clone()])
    );
    assert_eq!(
        chained.generated_texts[&inner_path].contents,
        format!("data={extra_path}\n").into_bytes()
    );
    assert_eq!(
        chained.generated_texts[&outer_path].contents,
        format!("inner={inner_path}\nfixture={fixture_drv}\n").into_bytes()
    );
}
