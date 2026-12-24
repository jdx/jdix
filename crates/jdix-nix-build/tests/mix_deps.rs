//! nixpkgs' `fetchMixDeps` realized natively from synthetic projects.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Fetcher, Input, LocalObject, StoreInputs, StoreOutput,
};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::nar_from_files;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use temp::TempDir;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const SRC: &str = "44444444444444444444444444444444-source";
const DEPS_DRV: &str = "55555555555555555555555555555555-app-mix-deps-1.0.drv";
const NAME: &str = "app-mix-deps-1.0";
const METADATA: &str = "{<<\"build_tools\">>,[<<\"mix\">>]}.\n";
const MIX_EXS: &str = r#"defmodule App.MixProject do
  use Mix.Project

  def project do
    [app: :app, version: "1.0.0", deps: deps()]
  end

  defp deps do
    [{:one, "~> 1.0"}, {:three, "~> 1.0", only: :test}]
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

/// The archive of a package with its name in one file, and its two checksums.
fn package(name: &str) -> (Vec<u8>, [String; 2]) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    let contents = archive(&[("lib/name.ex", name.as_bytes())]);
    gzip.write_all(&contents).unwrap();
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

/// `one` needs `two`. `three` is for tests.
fn lock() -> String {
    let entry = |name: &str, deps: &str| {
        let (_, [inner, outer]) = package(name);
        format!(
            "  \"{name}\": {{:hex, :{name}, \"1.0.0\", \"{inner}\", [:mix], [{deps}], \"hexpm\", \"{outer}\"}},\n"
        )
    };
    let two = r#"{:two, "~> 1.0", [hex: :two, repo: "hexpm", optional: false]}"#;
    [
        "%{\n",
        &entry("one", two),
        &entry("three", ""),
        &entry("two", ""),
        "}\n",
    ]
    .concat()
}

/// The Erlang term that Hex leaves in each package, also with Erlang/OTP 25.
fn manifest(name: &str, old: bool) -> Vec<u8> {
    let (_, [inner, outer]) = package(name);
    let atom: &[u8] = if old { b"d\0" } else { b"w" };
    let mut term = [b"\x83h\x02h\x03", atom, b"\x03hexa\x02a\x00t\0\0\0\x06"].concat();
    let mut pairs = [
        ("name", name),
        ("version", "1.0.0"),
        ("repo", "hexpm"),
        ("managers", ""),
        ("inner_checksum", &inner),
        ("outer_checksum", &outer),
    ];
    if old {
        pairs.sort_unstable();
    }
    for (key, value) in pairs {
        term.extend(atom);
        term.push(key.len() as u8);
        term.extend(key.as_bytes());
        if key == "managers" {
            term.extend([b"l\0\0\0\x01", atom, b"\x03mixj"].concat());
        } else {
            term.extend([b'm', 0, 0, 0, value.len() as u8]);
            term.extend(value.as_bytes());
        }
    }
    term
}

/// The hash of the dependencies `names`, which are in order.
fn output(names: &[&str]) -> FixedHash {
    output_of(names, false, false)
}

/// The same with an older Elixir or Erlang.
fn output_of(names: &[&str], old_elixir: bool, old_erlang: bool) -> FixedHash {
    let mut files = Vec::new();
    for name in names {
        if old_elixir {
            files.push((format!("{name}/.fetch"), Vec::new()));
        }
        files.push((format!("{name}/.hex"), manifest(name, old_erlang)));
        files.push((format!("{name}/hex_metadata.config"), METADATA.into()));
        files.push((format!("{name}/lib/name.ex"), (*name).into()));
    }
    let files = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice(), false));
    FixedHash::Nar(Sha256::digest(nar_from_files(files).unwrap()).into())
}

/// `fetchMixDeps` as nixpkgs generates it without structured attributes.
fn deps(hash: FixedHash) -> Value {
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "HEX_HTTP_CONCURRENCY": "1",
            "HEX_HTTP_TIMEOUT": "120",
            "MIX_DEBUG": "",
            "MIX_ENV": "prod",
            "MIX_TARGET": "host",
            "builder": BASH,
            "configurePhase": CONFIGURE_PHASE,
            "dontBuild": "1",
            "installPhase": INSTALL_PHASE,
            "name": NAME,
            "out": FixedOutput::from_hash(NAME, hash).unwrap().path,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
            "patches": "",
            "src": format!("{STORE}{SRC}"),
        },
        "inputs": { "srcs": [DEFAULT_BUILDER, SOURCE_STDENV, SRC], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": hash.sri() } },
    })
}

/// The same derivation with structured attributes.
fn structured(mut drv: Value) -> Value {
    let mut attrs = drv["env"].as_object().unwrap().clone();
    let out = attrs.remove("out").unwrap();
    let env: serde_json::Map<_, _> = attrs
        .iter()
        .filter(|(key, _)| key.starts_with("MIX_") || key.starts_with("HEX_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    attrs.retain(|key, _| !env.contains_key(key));
    attrs.insert("env".into(), json!(env));
    attrs["dontBuild"] = json!(true);
    attrs["patches"] = json!([]);
    drv["env"] = json!({ "out": out });
    drv["structuredAttrs"] = Value::Object(attrs);
    drv
}

struct Dirs {
    _tmp: TempDir,
    builds: PathBuf,
    store: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = |name: &str| {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            dir
        };
        Self {
            builds: dir("builds"),
            store: dir("store"),
            _tmp: tmp.into(),
        }
    }

    fn realize(
        &self,
        drv: &Value,
        files: &[(&str, &str)],
        get: impl FnMut(&str) -> io::Result<Cursor<Vec<u8>>>,
    ) -> Result<StoreOutput, BuildError> {
        let path = self.store.join(SRC);
        fs::create_dir(&path).unwrap();
        for (name, text) in files {
            fs::write(path.join(name), text).unwrap();
        }
        let nar = nar_from_files(
            files
                .iter()
                .map(|(name, text)| (*name, text.as_bytes(), false)),
        );
        let store_path = format!("{STORE}{SRC}");
        let inputs = StoreInputs {
            bindings: BTreeMap::from([(Input::Source(SRC.into()), store_path.clone())]),
            objects: vec![LocalObject {
                store_path,
                nar_hash: format!("sha256:{}", nix32(&Sha256::digest(nar.unwrap()))),
                path,
                references: BTreeSet::new(),
            }],
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        };
        let doc = json!({ "version": 4, "derivations": { DEPS_DRV: drv } });
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&doc, DEPS_DRV, &self.builds, &inputs)?;
        let result = graph
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(get))
            .map(|mut outputs| outputs.remove("out").unwrap());
        if result.is_err() {
            assert_eq!(fs::read_dir(&self.builds).unwrap().count(), 0);
        }
        result
    }
}

fn nix32(digest: &[u8]) -> String {
    const CHARS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    (0..52)
        .rev()
        .map(|n| {
            let (byte, bit) = (n * 5 / 8, n * 5 % 8);
            let low = u16::from(digest[byte]) >> bit;
            let high = digest
                .get(byte + 1)
                .map_or(0, |b| u16::from(*b) << (8 - bit));
            CHARS[usize::from((low | high) & 31)] as char
        })
        .collect()
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    let name = url
        .strip_prefix("https://repo.hex.pm/tarballs/")
        .and_then(|name| name.strip_suffix("-1.0.0.tar"))
        .unwrap_or_else(|| panic!("unexpected download of {url}"));
    Ok(Cursor::new(package(name).0))
}

fn no_download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

#[test]
fn realizes_the_packages_of_one_environment() {
    let production = deps(output(&["one", "two"]));
    let mut every = deps(output(&["one", "three", "two"]));
    every["env"]["MIX_ENV"] = json!("");
    for (drv, downloads) in [
        (production.clone(), 2),
        (structured(production), 2),
        (every.clone(), 3),
        (structured(every), 3),
    ] {
        let mut requested = 0;
        let files = [("mix.exs", MIX_EXS), ("mix.lock", &lock())];
        let out = Dirs::new()
            .realize(&drv, &files, |url| {
                requested += 1;
                get(url)
            })
            .unwrap()
            .object;
        assert_eq!(requested, downloads);
        // The output hash covers every path and mode. Nothing else stays.
        assert!(
            out.path
                .ends_with(out.store_path.strip_prefix(STORE).unwrap())
        );
    }
}

#[test]
fn realizes_what_older_tools_write() {
    let files = [("mix.exs", MIX_EXS), ("mix.lock", &lock())];
    for (elixir, erlang) in [(true, false), (false, true), (true, true)] {
        let drv = deps(output_of(&["one", "two"], elixir, erlang));
        Dirs::new().realize(&drv, &files, get).unwrap();
    }
}

#[test]
fn rejects_other_archives_and_outputs() {
    let drv = deps(output(&["one", "two"]));
    let files = [("mix.exs", MIX_EXS), ("mix.lock", &lock())];
    let error = Dirs::new()
        .realize(&drv, &files, |_| Ok(Cursor::new(package("other").0)))
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("one-1.0.0.tar: "), "{error}");
    assert!(error.contains("checksum"), "{error}");

    let drv = deps(output(&["one"]));
    let error = Dirs::new().realize(&drv, &files, get).err().unwrap();
    assert!(error.to_string().contains("mismatch"), "{error}");
}

#[test]
fn refuses_other_builds_before_any_download() {
    let good = deps(output(&["one", "two"]));
    for (key, value, reason) in [
        (
            "postInstall",
            "rm -r $out/one",
            "postInstall is unsupported",
        ),
        ("preConfigure", "x", "preConfigure is unsupported"),
        ("dontBuild", "", "requires dontBuild"),
        ("dontUnpack", "1", "dontUnpack is unsupported"),
        (
            "installPhase",
            "mix deps.get",
            "unsupported fetchMixDeps installPhase",
        ),
        (
            "configurePhase",
            "",
            "unsupported fetchMixDeps configurePhase",
        ),
        (
            "HEX_MIRROR",
            "https://example.invalid",
            "HEX_MIRROR is unsupported",
        ),
        ("MIX_ENV", "a b", "unsupported fetchMixDeps MIX_ENV"),
    ] {
        let mut drv = good.clone();
        drv["env"][key] = json!(value);
        let error = Dirs::new()
            .realize(&drv, &[("mix.lock", "%{}")], no_download)
            .err()
            .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(error) if error.contains(reason)),
            "{error}"
        );
    }
}

#[test]
fn refuses_other_projects_before_any_download() {
    let drv = deps(output(&["one", "two"]));
    let lock = lock();
    let computed = MIX_EXS.replace("deps: deps()", "deps: deps() ++ more()");
    let git = MIX_EXS.replace("\"~> 1.0\"}", "git: \"https://example.invalid/one\"}");
    let git_lock = r#"%{"one": {:git, "https://example.invalid/one", "0123456789abcdef0123456789abcdef01234567", []}}"#;
    let long = format!("subdir: \"{}\"", "a/".repeat(2049));
    let long_git = git.replace("/one\"}", &format!("/one\", {long}}}"));
    let long_lock = git_lock.replace("[]", &format!("[{long}]"));
    for (files, reason) in [
        (
            &[("mix.exs", long_git.as_str()), ("mix.lock", &long_lock)][..],
            "has a too long subdir for one",
        ),
        (&[("mix.exs", MIX_EXS)][..], "mix.lock"),
        (&[("mix.lock", lock.as_str())], "requires mix.exs in src"),
        (
            &[("mix.exs", computed.as_str()), ("mix.lock", &lock)],
            "mix.exs ",
        ),
        (
            &[("mix.exs", MIX_EXS), ("mix.lock", "%{}")],
            "mix.lock does not have one",
        ),
        (
            &[("mix.exs", git.as_str()), ("mix.lock", git_lock)],
            "requires Fetcher::with_requests for Git",
        ),
    ] {
        let error = Dirs::new().realize(&drv, files, no_download).err().unwrap();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn refuses_large_files_of_mix_before_any_download() {
    let drv = deps(output(&["one", "two"]));
    let lock = lock();
    let words = format!("~w({})", "a ".repeat(2_200_000));
    let large_lock = lock.replacen("%{", &format!("%{{\"zero\": {words}, "), 1);
    // A function with a long text that is called 16 times.
    let calls = MIX_EXS.replace(
        "deps: deps()",
        &format!("deps: d(){}", " ++ d()".repeat(15)),
    );
    let list = format!(
        "  defp d, do: [{{:one, git: \"{}\"}}]\nend\n",
        "u".repeat(10_000_000)
    );
    let calls = calls.trim_end().strip_suffix("end").unwrap().to_owned() + &list;
    for (exs, lock, name) in [
        (MIX_EXS, &large_lock, "mix.lock"),
        (&calls, &lock, "mix.exs"),
    ] {
        let files = [("mix.exs", exs), ("mix.lock", lock.as_str())];
        let error = Dirs::new()
            .realize(&drv, &files, no_download)
            .err()
            .unwrap();
        let reason = format!("{name} is too large");
        assert!(
            matches!(&error, BuildError::Unsupported(error) if error.contains(&reason)),
            "{error}"
        );
    }
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_dependency() {
    let drv = deps(output(&["one", "two"]));
    let rev = "0123456789abcdef0123456789abcdef01234567";
    for url in secrets::urls("git.example.invalid/one") {
        let exs = MIX_EXS.replace("\"~> 1.0\"}", &format!("git: \"{url}\"}}"));
        let same = format!(r#"%{{"one": {{:git, "{url}", "{rev}", []}}}}"#);
        let other = same.replace("/one", "/other");
        let option = same.replace("[]", &format!("[x: \"{url}\"]"));
        for (exs, lock) in [
            (exs.as_str(), &same),
            (&exs, &other),
            (&exs, &option),
            (MIX_EXS, &same),
        ] {
            let error = Dirs::new()
                .realize(
                    &drv,
                    &[("mix.exs", exs), ("mix.lock", lock)],
                    secrets::refuse,
                )
                .err()
                .unwrap();
            secrets::check(&error, &url);
        }
    }
}
