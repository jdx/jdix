//! ClosurePlan's choice among `fetchMixDeps` siblings with the same output, and
//! what it realizes from a cached project with a package and a Git dependency.
use super::fetchgit::{BUILD_SCRIPT, GRAMMAR, REPO_URL, repo_fixture, repo_with};
use super::*;
use flate2::{Compression, write::GzEncoder};
use std::io::Write;

const PROJECT: &str = "/nix/store/55555555555555555555555555555555-source";
const UNCACHED: &str = "/nix/store/99999999999999999999999999999999-source";
const MIX_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const NAME: &str = "app-mix-deps-1.0";
const ONE_URL: &str = "https://repo.hex.pm/tarballs/one-1.0.0.tar";
const METADATA: &str = "{<<\"build_tools\">>,[<<\"mix\">>]}.\n";
const MIX_EXS: &str = r#"defmodule App.MixProject do
  use Mix.Project

  def project do
    [app: :app, version: "1.0.0", deps: deps()]
  end

  defp deps do
    [
      {:one, "~> 1.0"},
      {:checks, "~> 1.0", only: [:dev, :test], runtime: false},
      {:json, git: "https://git.example.invalid/tree-sitter/tree-sitter-json.git",
       app: false, compile: false}
    ]
  end
end
"#;
const CONFIGURE_PHASE: &str = r#"runHook preConfigure
export HEX_HOME="$TEMPDIR/.hex";
export MIX_HOME="$TEMPDIR/.mix";
export MIX_DEPS_PATH="$TEMPDIR/deps";

# Rebar
export REBAR_GLOBAL_CONFIG_DIR="$TMPDIR/rebar3"
export REBAR_CACHE_DIR="$TMPDIR/rebar3.cache"
runHook postConfigure
"#;
const INSTALL_PHASE: &str = r#"runHook preInstall
mix deps.get ${MIX_ENV:+--only $MIX_ENV}
find "$TEMPDIR/deps" -path '*/.git/*' -a ! -name HEAD -exec rm -rf {} +
cp -r --no-preserve=mode,ownership,timestamps $TEMPDIR/deps $out
runHook postInstall
"#;

fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, bytes) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        tar.append_data(&mut header, name, *bytes).unwrap();
    }
    tar.into_inner().unwrap()
}

/// The archive of the package and its two checksums.
fn package() -> (Vec<u8>, [String; 2]) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&archive(&[("mix.exs", b"one")])).unwrap();
    let contents = gzip.finish().unwrap();
    let inner = Sha256::digest([b"3", METADATA.as_bytes(), &contents].concat());
    let tar = archive(&[
        ("VERSION", b"3"),
        ("CHECKSUM", hex::encode_upper(inner).as_bytes()),
        ("metadata.config", METADATA.as_bytes()),
        ("contents.tar.gz", &contents),
    ]);
    let outer = hex::encode(Sha256::digest(&tar));
    (tar, [hex::encode(inner), outer])
}

fn commit() -> String {
    hex::encode(repo_fixture(false).1)
}

fn project() -> Node {
    project_with(None)
}

/// The project, with its Git dependency in a directory of the repository.
fn project_with(subdir: Option<&str>) -> Node {
    let options = subdir.map_or(String::new(), |dir| format!("subdir: {dir:?}"));
    let mix_exs = match subdir {
        None => MIX_EXS.to_owned(),
        Some(_) => MIX_EXS.replace("app: false,", &format!("app: false, {options},")),
    };
    let (_, [inner, outer]) = package();
    let commit = commit();
    let lock = format!(
        r#"%{{
  "checks": {{:hex, :checks, "1.0.0", "{inner}", [:mix], [], "hexpm", "{outer}"}},
  "json": {{:git, "{REPO_URL}", "{commit}", [{options}]}},
  "one": {{:hex, :one, "1.0.0", "{inner}", [:mix], [], "hexpm", "{outer}"}},
}}
"#
    );
    Node::Dir(vec![
        ("mix.exs", Node::File(mix_exs.into(), false)),
        ("mix.lock", Node::File(lock.into(), false)),
    ])
}

/// The Erlang term that Hex leaves in each package.
fn manifest() -> Vec<u8> {
    let (_, [inner, outer]) = package();
    let mut term = b"\x83h\x02h\x03w\x03hexa\x02a\x00t\0\0\0\x06".to_vec();
    for (key, value) in [
        ("name", "one"),
        ("version", "1.0.0"),
        ("repo", "hexpm"),
        ("managers", ""),
        ("inner_checksum", &inner),
        ("outer_checksum", &outer),
    ] {
        term.extend([b'w', key.len() as u8]);
        term.extend(key.as_bytes());
        if key == "managers" {
            term.extend(b"l\0\0\0\x01w\x03mixj");
        } else {
            term.extend([b'm', 0, 0, 0, value.len() as u8]);
            term.extend(value.as_bytes());
        }
    }
    term
}

fn expected() -> Node {
    expected_with(false)
}

/// The output, also as an older Elixir leaves it if the Git dependency is in `bin`.
fn expected_with(old_elixir: bool) -> Node {
    let file = |bytes: &[u8]| Node::File(bytes.into(), false);
    let head = commit() + "\n";
    let git = Node::Dir(vec![("HEAD", file(head.as_bytes()))]);
    let mut bin = vec![("check", file(BUILD_SCRIPT))];
    if old_elixir {
        bin.insert(0, (".fetch", file(b"")));
    }
    let json = vec![
        (".git", git),
        ("bin", Node::Dir(bin)),
        ("grammar.js", file(GRAMMAR)),
    ];
    let mut one = vec![
        (".hex", file(&manifest())),
        ("hex_metadata.config", file(METADATA.as_bytes())),
        ("mix.exs", file(b"one")),
    ];
    if old_elixir {
        one.insert(0, (".fetch", file(b"")));
    }
    Node::Dir(vec![("json", Node::Dir(json)), ("one", Node::Dir(one))])
}

fn output() -> (String, String) {
    output_of(&expected())
}

fn output_of(tree: &Node) -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, tree);
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash(NAME, hash).unwrap().path;
    (path, hash.sri())
}

fn mix_deps(src: &str) -> Value {
    mix_deps_of(src, output())
}

fn mix_deps_of(src: &str, (out, sri): (String, String)) -> Value {
    let mut drv = derivation(
        NAME,
        None,
        json!({
            "MIX_DEBUG": "",
            "MIX_ENV": "prod",
            "configurePhase": CONFIGURE_PHASE,
            "dontBuild": "1",
            "installPhase": INSTALL_PHASE,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "src": src,
        }),
        &[],
        &[MIX_BUILDER, src],
    );
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", MIX_BUILDER]);
    drv["outputs"]["out"] = json!({ "hash": sri, "method": "nar" });
    drv
}

/// The package with two sources of the same output path, in `.drv` order.
fn siblings(first: Value, second: Value) -> FlakeClosure {
    let mut closure = with_second_source();
    let (out, _) = output();
    for (drv, json) in [(SRC_DRV, first), (SRC2_DRV, second)] {
        let entry = closure.derivations.get_mut(drv).unwrap();
        entry.outputs.insert("out".into(), out.clone());
        entry.json = json;
    }
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
    let sources = [MIX_BUILDER, PROJECT, UNCACHED].map(Into::into);
    closure.sources.extend(sources);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    cache.add(PROJECT, project(), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_that_is_supported_and_available() {
    let good = mix_deps(PROJECT);
    let mut patched = good.clone();
    patched["env"]["postInstall"] = json!("rm -r $out/one");
    let uncached = mix_deps(UNCACHED);
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (uncached, good, SRC2_DRV),
    ] {
        let closure = siblings(first, second);
        let cache = cache();
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [chosen]);
        assert_eq!(plan.builds(), [ROOT_DRV]);
        assert!(cache.requested(PROJECT));
    }
}

#[test]
fn realizes_packages_and_checkouts_of_a_cached_project() {
    let mut closure = siblings(mix_deps(PROJECT), mix_deps(PROJECT));
    closure.drv_path = SRC_DRV.into();
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    let (git, ..) = repo_fixture(false);
    let requests = RefCell::new(Vec::new());
    let report = plan
        .execute_trusted_with_requests(
            &mut BuildCache::default(),
            |request| {
                requests.borrow_mut().push(request.url.to_owned());
                if request.url == ONE_URL {
                    Ok(Cursor::new(package().0))
                } else {
                    git.respond(request)
                }
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, output().0);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected()));
    // Neither the tag nor the package of another environment.
    let git = ["info/refs?service=git-upload-pack", "git-upload-pack"];
    let mut expected = git.map(|path| format!("{REPO_URL}/{path}")).to_vec();
    expected.push(ONE_URL.into());
    assert_eq!(*requests.borrow(), expected);
}

#[test]
fn marks_only_the_project_within_a_checkout() {
    for (subdir, reason) in [
        ("bin", None),
        ("..", Some("..")),
        ("bin/..", Some("bin/..")),
        ("grammar.js", Some("without its directory grammar.js")),
        ("absent", Some("without its directory absent")),
    ] {
        let output = output_of(&expected_with(true));
        let mut closure = with_source(|_| {});
        closure.drv_path = SRC_DRV.into();
        let entry = closure.derivations.get_mut(SRC_DRV).unwrap();
        entry.outputs.insert("out".into(), output.0.clone());
        entry.json = mix_deps_of(PROJECT, output);
        closure
            .sources
            .extend([MIX_BUILDER, PROJECT].map(Into::into));
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        cache.add(PROJECT, project_with(Some(subdir)), &[]);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        let (git, ..) = repo_fixture(false);
        let result = plan.execute_trusted_with_requests(
            &mut BuildCache::default(),
            |request| {
                if request.url == ONE_URL {
                    Ok(Cursor::new(package().0))
                } else {
                    git.respond(request)
                }
            },
            &dirs.prefix,
            &dirs.prefix,
        );
        match reason {
            None => {
                let fetched = &result.unwrap().fetched[0];
                assert_eq!(fetched.nar_hash, node_nar_hash(&expected_with(true)));
            }
            Some(reason) => {
                let error = result.err().unwrap().to_string();
                assert!(error.contains(reason), "{subdir}: {error}");
            }
        }
    }
}

/// Mix reads Rebar's files only in a checkout without a `mix.exs`.
#[test]
fn a_mix_project_may_also_have_files_of_rebar() {
    const MIX: &[u8] = b"def project, do: [app: :json, deps: [{:one, \"~> 1.0\"}]]\n";
    const REBAR: &[u8] = b"{deps, [other]}.\n";
    for (files, accepted) in [
        (&[("mix.exs", MIX), ("rebar.config", REBAR)][..], true),
        (&[("rebar.config", REBAR)], false),
    ] {
        let (git, commit) = repo_with(files);
        let commit = hex::encode(commit);
        let file = |bytes: &[u8]| Node::File(bytes.into(), false);
        let Node::Dir(mut source) = project() else {
            unreachable!()
        };
        for (_, node) in &mut source {
            let Node::File(text, _) = node else {
                unreachable!()
            };
            let changed = String::from_utf8(text.to_vec()).unwrap();
            let changed = changed.replace("      {:one, \"~> 1.0\"},\n", "");
            *text = changed.replace(&self::commit(), &commit).into();
        }

        let head = Node::Dir(vec![("HEAD", file(format!("{commit}\n").as_bytes()))]);
        let mut json = vec![(".git", head)];
        json.extend(files.iter().map(|(name, bytes)| (*name, file(bytes))));
        let Node::Dir(mut expected) = expected() else {
            unreachable!()
        };
        expected[0].1 = Node::Dir(json);
        let output = output_of(&Node::Dir(expected));
        let mut closure = with_source(|_| {});
        closure.drv_path = SRC_DRV.into();
        let entry = closure.derivations.get_mut(SRC_DRV).unwrap();
        entry.outputs.insert("out".into(), output.0.clone());
        entry.json = mix_deps_of(PROJECT, output);
        closure
            .sources
            .extend([MIX_BUILDER, PROJECT].map(Into::into));
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        cache.add(PROJECT, Node::Dir(source), &[]);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        let result = plan.execute_trusted_with_requests(
            &mut BuildCache::default(),
            |request| {
                if request.url == ONE_URL {
                    Ok(Cursor::new(package().0))
                } else {
                    git.respond(request)
                }
            },
            &dirs.prefix,
            &dirs.prefix,
        );
        if accepted {
            result.unwrap();
        } else {
            let error = result.err().unwrap().to_string();
            assert!(error.contains("json, which uses Rebar"), "{error}");
        }
    }
}
