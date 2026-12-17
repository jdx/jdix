//! Local-only parity probe: the native evaluator against official Nix on a
//! small real flake with pinned nixpkgs. See README.md for inputs and output.
mod dev_shells;
mod native;
mod source;

use mise_pkg_nix_runtime::{DerivationClosure, NixRuntime};
use native::{Info, Native};
use serde_json::{Map, Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Error};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

const FLAKE: &str = include_str!("fixture/flake.nix");
const LOCK: &str = include_str!("fixture/flake.lock");
const SYSTEM: &str = "x86_64-linux";
const FIXTURES: &[&str] = &["default", "script", "imported"];
const MATRIX: &[&str] = &[
    "hello",
    "jq",
    "zlib",
    "openssl",
    "sqlite",
    "curl",
    "git",
    "bash",
    "coreutils",
    "gnumake",
    "ripgrep",
    "fd",
    "bat",
    "fzf",
    "shfmt",
    "yq-go",
    "python3",
    "nodejs",
    "go",
    "rustc",
];

fn select(args: &[String]) -> io::Result<Vec<&str>> {
    match args {
        [] => Ok(FIXTURES.to_vec()),
        [flag] if flag == "--matrix" => Ok(MATRIX.to_vec()),
        names => {
            let mut selected = Vec::new();
            for name in names {
                let name = name.as_str();
                if !FIXTURES.contains(&name) && !MATRIX.contains(&name) {
                    return Err(Error::other(format!("unknown parity package: {name}")));
                }
                if selected.contains(&name) {
                    return Err(Error::other(format!("duplicate parity package: {name}")));
                }
                selected.push(name);
            }
            Ok(selected)
        }
    }
}

// The runtime mounts the flake source read-only at this path on Linux.
const SANDBOX_NIXPKGS: &str = "/source/nixpkgs";

fn setting(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

fn runtime(scratch: &Path) -> io::Result<NixRuntime> {
    if let Some(nix) = setting("MISE_PKG_TEST_NIX") {
        let runtime = NixRuntime::new(nix)?;
        return match setting("MISE_PKG_TEST_NIX_STORE") {
            Some(store) => runtime.with_linux_store(&store),
            None => Ok(runtime),
        };
    }
    let archive = setting("MISE_PKG_TEST_NIX_ARCHIVE").ok_or_else(|| {
        Error::other(
            "set MISE_PKG_TEST_NIX_ARCHIVE to the official nix-2.36.0 tar.xz, \
             or MISE_PKG_TEST_NIX and MISE_PKG_TEST_NIX_STORE",
        )
    })?;
    NixRuntime::provision_linux(&scratch.join("cache"), |_| File::open(archive))
}

/// The pinned input as recorded in the fixture lock.
struct Pin {
    rev: String,
    nar_hash: String,
}

fn pin() -> io::Result<Pin> {
    let lock: Json = serde_json::from_str(LOCK)?;
    let locked = &lock["nodes"]["nixpkgs"]["locked"];
    let text = |key: &str| {
        locked[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::other(format!("fixture lock lacks nixpkgs {key}")))
    };
    Ok(Pin {
        rev: text("rev")?,
        nar_hash: text("narHash")?,
    })
}

/// Official Nix cannot fetch the GitHub input offline. Point the same input
/// at the verified snapshot instead, keeping its narHash and therefore its
/// store path. Everything else in the flake stays byte-for-byte identical.
fn nix_source(dir: &Path, nixpkgs: &Path, pin: &Pin) -> io::Result<()> {
    let declared = format!(
        r#"inputs.nixpkgs.url = "github:NixOS/nixpkgs/{}";"#,
        pin.rev
    );
    if FLAKE.matches(&declared).count() != 1 {
        return Err(Error::other("fixture must declare the nixpkgs URL once"));
    }
    let flake = FLAKE.replace(
        &declared,
        &format!(r#"inputs.nixpkgs.url = "path:{SANDBOX_NIXPKGS}";"#),
    );
    let mut lock: Json = serde_json::from_str(LOCK)?;
    lock["nodes"]["nixpkgs"] = json!({
        "locked": { "narHash": pin.nar_hash, "path": SANDBOX_NIXPKGS, "type": "path" },
        "original": { "path": SANDBOX_NIXPKGS, "type": "path" }
    });
    fs::write(dir.join("flake.nix"), flake)?;
    fs::write(dir.join("flake.lock"), serde_json::to_string_pretty(&lock)?)?;
    source::link_tree(nixpkgs, &dir.join("nixpkgs"))
}

fn bare(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap_or(path)
}

fn full(object: &str) -> String {
    format!("/nix/store/{}", bare(object))
}

/// Map every output path in the Nix closure to its derivation.
fn output_index(closure: &DerivationClosure) -> BTreeMap<String, String> {
    let mut index = BTreeMap::new();
    for (drv, value) in &closure.derivations {
        if let Some(outputs) = value["outputs"].as_object() {
            for (name, output) in outputs {
                let path = output["path"]
                    .as_str()
                    .map(full)
                    .or_else(|| value["env"][name].as_str().map(str::to_owned));
                if let Some(path) = path {
                    index.insert(path, drv.clone());
                }
            }
        }
    }
    index
}

/// Show where two long strings first differ instead of printing both.
fn excerpt(nix: &str, native: &str) -> Json {
    let at = nix
        .bytes()
        .zip(native.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or(nix.len().min(native.len()));
    let window = |s: &str| {
        let mut start = at.saturating_sub(60);
        while !s.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = (at + 60).min(s.len());
        while !s.is_char_boundary(end) {
            end += 1;
        }
        s[start..end].to_owned()
    };
    if nix.len() <= 160 && native.len() <= 160 {
        return json!({ "nix": nix, "native": native });
    }
    json!({
        "first_difference_at_byte": at,
        "nix_len": nix.len(), "native_len": native.len(),
        "nix": window(nix), "native": window(native),
    })
}

/// Output paths as Nix's JSON reports them. Fixed outputs keep theirs in env.
fn nix_outputs(nix: &Json) -> BTreeMap<String, Option<String>> {
    let mut outputs = BTreeMap::new();
    for (name, output) in nix["outputs"].as_object().into_iter().flatten() {
        let path = output["path"]
            .as_str()
            .map(full)
            .or_else(|| nix["env"][name].as_str().map(str::to_owned));
        outputs.insert(name.clone(), path);
    }
    outputs
}

/// Compare the derivation fields the native side can observe, in the order
/// a `.drv` file lists them. Inputs are compared as sets of store paths.
fn compare(info: &Info, nix: &Json) -> Vec<Json> {
    let mut diffs = Vec::new();
    // A missing field stays distinct from an explicit null.
    let mut present = |name: &str, nix: Option<Json>, native: Option<Json>| {
        if nix != native {
            let detail = match (&nix, &native) {
                (Some(Json::String(a)), Some(Json::String(b))) => excerpt(a, b),
                (Some(a), Some(b)) => json!({ "nix": a, "native": b }),
                (None, b) => json!({ "absent": "nix", "native": b }),
                (a, None) => json!({ "absent": "native", "nix": a }),
            };
            diffs.push(json!({ "field": name, "difference": detail }));
        }
    };
    present(
        "outputs",
        Some(json!(nix_outputs(nix))),
        Some(json!(info.outputs)),
    );
    let mut field = |name: &str, nix: Json, native: Json| present(name, Some(nix), Some(native));
    let mut nix_drvs = BTreeSet::new();
    if let Some(drvs) = nix["inputs"]["drvs"].as_object() {
        nix_drvs.extend(drvs.keys().map(|d| full(d)));
    }
    field(
        "inputs.drvs",
        json!(nix_drvs.difference(&info.input_drvs).collect::<Vec<_>>()),
        json!(info.input_drvs.difference(&nix_drvs).collect::<Vec<_>>()),
    );
    let nix_srcs: BTreeSet<String> = nix["inputs"]["srcs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(full)
        .collect();
    field(
        "inputs.srcs",
        json!(nix_srcs.difference(&info.input_srcs).collect::<Vec<_>>()),
        json!(info.input_srcs.difference(&nix_srcs).collect::<Vec<_>>()),
    );
    field("system", nix["system"].clone(), json!(info.system));
    field("builder", nix["builder"].clone(), json!(info.builder));
    field("args", nix["args"].clone(), json!(info.args));
    let empty = Map::new();
    let nix_env = nix["env"].as_object().unwrap_or(&empty);
    let keys: BTreeSet<&String> = nix_env.keys().chain(info.env.keys()).collect();
    for key in keys {
        present(
            &format!("env.{key}"),
            nix_env.get(key).cloned(),
            info.env.get(key).map(|v| json!(v)),
        );
    }
    let official = nix.get("structuredAttrs").filter(|v| !v.is_null());
    match (official, &info.json) {
        (Some(a), Some(b)) => {
            let (a, b) = (
                a.as_object().unwrap_or(&empty),
                b.as_object().unwrap_or(&empty),
            );
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                present(
                    &format!("structuredAttrs.{key}"),
                    a.get(key).cloned(),
                    b.get(key).cloned(),
                );
            }
        }
        (None, None) => {}
        (a, b) => present("structuredAttrs", a.cloned(), b.clone()),
    }
    diffs
}

/// A derivation the walk reached, by native selector and Nix store path.
struct Node {
    address: String,
    selector: String,
    nix_drv: String,
}

struct Walk<'a> {
    native: &'a Native<'a>,
    package: &'a str,
    substitute: bool,
    closure: &'a DerivationClosure,
    outputs: BTreeMap<String, String>,
    evaluations: usize,
}

impl Walk<'_> {
    /// Depth-first over Nix's input derivations, paired with native values
    /// through the attribute that references them. Returns the deepest
    /// diverging derivation on the first diverging branch.
    fn visit(&mut self, node: &Node, chain: &mut Vec<String>) -> io::Result<Option<Json>> {
        chain.push(format!("{} ({})", node.address, node.nix_drv));
        self.evaluations += 1;
        let info = match self
            .native
            .package_info(self.package, self.substitute, &node.selector)
        {
            Ok(info) => info,
            Err(error) => {
                return Ok(Some(json!({
                    "kind": "native-error-while-walking",
                    "chain": chain, "error": error,
                })));
            }
        };
        let nix = &self.closure.derivations[&node.nix_drv];
        // The same .drv with different outputs is still reported here.
        if info.drv_path == node.nix_drv && info.outputs == nix_outputs(nix) {
            chain.pop();
            return Ok(None);
        }
        let diffs = compare(&info, nix);
        let mut unpaired = Vec::new();
        let mut children = Vec::new();
        // Wrappers can expose another derivation's `all` and `drvAttrs`.
        // With the same .drv, report the output mismatch at this node.
        if info.drv_path != node.nix_drv
            && let Some(drvs) = nix["inputs"]["drvs"].as_object()
        {
            for child in drvs.keys().map(|d| full(d)) {
                // A shared .drv normally fixes its outputs. Where the native
                // parent holds the input in an attribute, require its output
                // map to equal Nix's too. One referenced only through text
                // cannot be followed, so the .drv path has to do.
                let consistent = || {
                    info.dep_outputs.get(&child).is_none_or(|maps| {
                        let official = nix_outputs(&self.closure.derivations[&child]);
                        maps.iter().all(|outputs| *outputs == official)
                    })
                };
                // No visited set: a diverging node ends the walk, so it only
                // descends one path, and a matching child costs one
                // evaluation. Skipping inputs seen elsewhere could hide one
                // that differs here.
                if info.input_drvs.contains(&child) && consistent() {
                    continue;
                }
                match self.pair(&info, nix, node, &child) {
                    next if !next.is_empty() => children.extend(next),
                    _ => {
                        // Reached only through text, such as a builder path.
                        // Show native inputs with the same name for reference.
                        let name = |p: &str| bare(p).split_once('-').map(|(_, n)| n.to_owned());
                        let similar: Vec<&String> = info
                            .input_drvs
                            .iter()
                            .filter(|d| name(d) == name(&child))
                            .collect();
                        unpaired.push(json!({ "nix": child, "native_same_name": similar }));
                    }
                }
            }
        }
        for child in children {
            if let Some(found) = self.visit(&child, chain)? {
                return Ok(Some(found));
            }
        }
        let report = json!({
            "kind": "first-diverging-derivation",
            "chain": chain,
            "nix_drv": node.nix_drv,
            "native_drv": info.drv_path,
            "name": nix["name"],
            "differences": diffs,
            "unpaired_nix_inputs": unpaired,
        });
        chain.pop();
        Ok(Some(report))
    }

    /// Find a native selector for a Nix input derivation: an attribute whose
    /// Nix value is exactly one of the input's output paths, or the same
    /// position in a list of derivations. References embedded in longer
    /// strings (for example a builder path) cannot be followed natively.
    /// Every native selector that holds `child`, including each matching
    /// list position. Each is walked, so one that matches cannot hide
    /// another whose outputs differ.
    fn pair(&self, info: &Info, nix: &Json, parent: &Node, child: &str) -> Vec<Node> {
        let mut nodes = Vec::new();
        let Some(env) = nix["env"].as_object() else {
            return nodes;
        };
        // Structured attributes keep values, including lists, as JSON.
        let empty = Map::new();
        let structured = nix["structuredAttrs"].as_object().unwrap_or(&empty);
        let candidates = env
            .iter()
            .filter_map(|(k, v)| Some((k, v.as_str()?.split_ascii_whitespace().collect())))
            .chain(structured.iter().filter_map(|(k, v)| {
                let tokens: Vec<&str> = match v {
                    Json::String(s) => vec![s.as_str()],
                    Json::Array(items) => items.iter().map(|i| i.as_str().unwrap_or("")).collect(),
                    _ => return None,
                };
                Some((k, tokens))
            }));
        let positions = candidates.flat_map(|(key, tokens)| {
            let matching: Vec<usize> = (0..tokens.len())
                .filter(|&i| self.outputs.get(tokens[i]).is_some_and(|d| d == child))
                .collect();
            let len = tokens.len();
            matching.into_iter().map(move |index| (key, len, index))
        });
        for (key, len, index) in positions {
            let selector = match info.kinds.get(key) {
                Some(native::Kind::Derivation) if len == 1 => {
                    format!("({}).drvAttrs.{}", parent.selector, native::attr(key))
                }
                Some(native::Kind::List(items))
                    if items.len() == len
                        && matches!(items.get(index), Some(native::Kind::Derivation)) =>
                {
                    format!(
                        "builtins.elemAt ({}).drvAttrs.{} {index}",
                        parent.selector,
                        native::attr(key)
                    )
                }
                _ => continue,
            };
            let address = match info.kinds.get(key) {
                Some(native::Kind::List(_)) => format!("{}.{key}[{index}]", parent.address),
                _ => format!("{}.{key}", parent.address),
            };
            nodes.push(Node {
                address,
                selector,
                nix_drv: child.to_owned(),
            });
        }
        nodes
    }
}

fn timed<T>(run: impl FnOnce() -> T) -> (T, u128) {
    let start = Instant::now();
    let value = run();
    (value, start.elapsed().as_millis())
}

/// Compare one native strategy's result with Nix and walk on a mismatch.
fn verdict(
    native: &Native<'_>,
    closure: &DerivationClosure,
    package: &str,
    substitute: bool,
    result: Result<Info, Json>,
) -> io::Result<Json> {
    let info = match result {
        Ok(info) => info,
        Err(error) => return Ok(json!({ "status": "native-rejected", "error": error })),
    };
    let root = &closure.root;
    let official: BTreeMap<String, Option<String>> = root
        .outputs
        .iter()
        .map(|(name, path)| (name.clone(), Some(path.clone())))
        .collect();
    if info.drv_path == root.drv_path && info.outputs == official {
        return Ok(json!({
            "status": "match", "drv_path": info.drv_path, "outputs": info.outputs,
        }));
    }
    let mut walk = Walk {
        native,
        package,
        substitute,
        closure,
        outputs: output_index(closure),
        evaluations: 0,
    };
    let node = Node {
        address: format!("packages.{SYSTEM}.{package}"),
        selector: native::PACKAGE.to_owned(),
        nix_drv: root.drv_path.clone(),
    };
    let (divergence, walk_ms) = timed(|| walk.visit(&node, &mut Vec::new()));
    Ok(json!({
        "status": "mismatch",
        "drv_path": info.drv_path,
        "outputs": info.outputs,
        "divergence": divergence?,
        "walk_evaluations": walk.evaluations,
        "walk_ms": walk_ms,
    }))
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [mode, scratch] = args.as_slice()
        && mode == "--dev-shells"
    {
        return dev_shells::run(Path::new(scratch));
    }
    let selected = select(&args)?;
    let nixpkgs = setting("MISE_PKG_TEST_NIXPKGS").ok_or_else(|| {
        Error::other("set MISE_PKG_TEST_NIXPKGS to an unpacked nixpkgs tree (see README.md)")
    })?;
    let pin = pin()?;
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;

    let (nar, nar_ms) = timed(|| source::nar(&nixpkgs));
    let (nar, actual) = nar?;
    if actual != pin.nar_hash {
        return Err(Error::other(format!(
            "nixpkgs snapshot NAR hash {actual} differs from the pinned {}",
            pin.nar_hash
        )));
    }
    eprintln!(
        "verified nixpkgs snapshot ({} bytes, {nar_ms} ms)",
        nar.len()
    );
    let mut native = Native::new(&nar, &pin.nar_hash, FLAKE, LOCK)?;
    if let Ok(overlay) = std::env::var("MISE_PKG_PARITY_NATIVE_OVERLAY") {
        eprintln!("self-test: adding a native-only overlay to the substituted run");
        native.overlay = format!("({overlay})");
    }

    let runtime = runtime(scratch.path())?;
    let dir = scratch.path().join("source");
    fs::create_dir(&dir)?;
    nix_source(&dir, &nixpkgs, &pin)?;

    let probes = native.probes();
    for probe in &probes {
        eprintln!("probe {}: {}", probe["probe"], probe["native"]);
    }
    let dump = setting("MISE_PKG_PARITY_DUMP");
    let packages = compare_packages(&native, &selected, dump.as_deref(), |package| {
        runtime.plan_closure(&dir, SYSTEM, package)
    })?;
    let incomplete = packages.iter().any(|row| row["status"] == "official-error");
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "fixture": { "system": SYSTEM, "nixpkgs": pin.rev, "nar_hash": pin.nar_hash },
            "probes": probes,
            "packages": packages,
        }))?
    );
    scratch.close()?;
    if incomplete {
        return Err(Error::other(
            "official reference missing for one or more packages",
        ));
    }
    Ok(())
}

fn compare_packages(
    native: &Native<'_>,
    selected: &[&str],
    dump: Option<&Path>,
    mut plan: impl FnMut(&str) -> io::Result<DerivationClosure>,
) -> io::Result<Vec<Json>> {
    let mut packages = Vec::new();
    for &package in selected {
        eprintln!("evaluating {package} with official Nix");
        let (closure, nix_ms) = timed(|| plan(package));
        let closure = match closure {
            Ok(closure) => closure,
            Err(error) => {
                eprintln!("{package}: official-error {error}");
                packages.push(json!({
                    "package": package, "status": "official-error",
                    "nix": {"error": error.to_string(), "ms": nix_ms}, "native": {},
                }));
                continue;
            }
        };
        if let Some(dump) = dump {
            let file = dump.join(format!("{package}.closure.json"));
            fs::write(&file, serde_json::to_string_pretty(&closure.derivations)?)?;
            eprintln!("wrote the official closure to {}", file.display());
        }
        let mut strategies = Map::new();
        eprintln!("evaluating {package} natively (flake-closure)");
        let (result, closure_ms) = timed(|| native.flake_closure(package));
        strategies.insert(
            "flake-closure".into(),
            json!({ "ms": closure_ms, "result": native::closure_verdict(result, &closure) }),
        );
        for (name, substitute) in [("archive", false), ("archive-substituted", true)] {
            eprintln!("evaluating {package} natively ({name})");
            let (result, ms) = timed(|| native.package(package, substitute));
            let mut entry = verdict(native, &closure, package, substitute, result).unwrap_or_else(
                |error| json!({"status": "mismatch", "walk_error": error.to_string()}),
            );
            entry["ms"] = json!(ms);
            strategies.insert(name.into(), entry);
        }
        let report = json!({
            "package": package,
            "status": strategies["flake-closure"]["result"]["status"],
            "nix": {
                "drv_path": closure.root.drv_path,
                "outputs": closure.root.outputs,
                "closure_size": closure.derivations.len(),
                "ms": nix_ms,
            },
            "native": strategies,
        });
        eprintln!("{package}: {}", summary(&report));
        packages.push(report);
    }
    Ok(packages)
}

fn summary(report: &Json) -> String {
    let mut parts = Vec::new();
    if let Some(strategies) = report["native"].as_object() {
        for (name, entry) in strategies {
            let result = if entry["result"].is_object() {
                &entry["result"]
            } else {
                entry
            };
            let status = result["status"].as_str().unwrap_or("?");
            let detail = match status {
                "native-rejected" => result["error"].to_string(),
                "mismatch" if result.get("differing").is_some() => format!(
                    "{} missing, {} extra, {} differing",
                    result["missing_from_native"].as_array().map_or(0, Vec::len),
                    result["extra_in_native"].as_array().map_or(0, Vec::len),
                    result["differing"].as_array().map_or(0, Vec::len),
                ),
                "match" if result.get("derivations").is_some() => format!(
                    "({} derivations, {} sources)",
                    result["derivations"], result["sources"]
                ),
                "mismatch" if result.get("walk_error").is_some() => {
                    result["walk_error"].to_string()
                }
                "mismatch" => result["divergence"]["chain"]
                    .as_array()
                    .and_then(|c| c.last())
                    .map(Json::to_string)
                    .unwrap_or_default(),
                _ => String::new(),
            };
            parts.push(format!("{name}={status} {detail}"));
        }
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mise_pkg_nix_runtime::DerivationPlan;

    // A miniature nixpkgs: root depends on b directly and on a via a list;
    // b depends on a. Its flake exposes legacyPackages like the real one.
    const MODULE: &str = r#"{ }:
      let
        mk = name: attrs: derivation ({ inherit name; system = "x86_64-linux"; builder = "/bin/sh"; } // attrs);
        a = mk "a" { };
        b = mk "b" { dep = a; };
        # The same .drv as a with another output path, as an inconsistent
        # evaluator could produce. It sorts after nativeBuildInputs.
        alias = a // { all = [ (a // { outPath = "/nix/store/00000000000000000000000000000000-a-alias"; }) ]; };
        # Nix sees a twice here; the native second item is the alias.
      in {
        inherit a b;
        root = mk "root" {
          zzz = alias; twice = [ a alias ]; stdenv = b; nativeBuildInputs = [ a b ]; flags = [ [ ] "x" [ ] "y" ];
        };
      }"#;
    const NIXPKGS_FLAKE: &str =
        r#"{ outputs = { self }: { legacyPackages.x86_64-linux = import ./. { }; }; }"#;
    const ROOT_FLAKE: &str = r#"{
      outputs = { self, nixpkgs }: {
        packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.root;
      };
    }"#;

    fn fake(name: &str) -> String {
        format!("/nix/store/{}-{name}", "z".repeat(32))
    }

    fn drv(name: &str, inputs: &[&str], env: Json, out: &str) -> Json {
        let drvs: Map<String, Json> = inputs
            .iter()
            .map(|d| (bare(d).to_owned(), json!({ "outputs": ["out"] })))
            .collect();
        let mut env = env;
        env["out"] = out.into();
        env["builder"] = "/bin/sh".into();
        env["system"] = SYSTEM.into();
        json!({
            "version": 4, "name": name, "system": SYSTEM, "builder": "/bin/sh", "args": [],
            "env": env, "inputs": { "drvs": drvs, "srcs": [] },
            "outputs": { "out": { "path": bare(out) } },
        })
    }

    #[test]
    fn selects_only_known_packages_in_request_order() {
        assert_eq!(select(&[]).unwrap(), FIXTURES);
        assert_eq!(select(&["--matrix".into()]).unwrap(), MATRIX);
        assert_eq!(
            select(&["zlib".into(), "default".into()]).unwrap(),
            ["zlib", "default"]
        );
        for args in [
            vec!["../bad".into()],
            vec!["jq".into(), "jq".into()],
            vec!["--matrix".into(), "git".into()],
        ] {
            assert!(select(&args).is_err());
        }
        let (_, inherited) = FLAKE.split_once("inherit (pkgs)").unwrap();
        let (names, _) = inherited.split_once(';').unwrap();
        assert_eq!(names.split_whitespace().collect::<Vec<_>>(), MATRIX);
    }

    #[test]
    fn missing_official_reference_does_not_hide_later_comparisons() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("default.nix"), MODULE).unwrap();
        fs::write(dir.path().join("flake.nix"), NIXPKGS_FLAKE).unwrap();
        let (nar, hash) = source::nar(dir.path()).unwrap();
        let native = Native::new(&nar, &hash, ROOT_FLAKE, LOCK).unwrap();
        let root = native.package("default", false).unwrap();
        let reports = compare_packages(&native, &["git", "default"], None, |package| {
            if package == "git" {
                return Err(Error::other("reference too large"));
            }
            let out = root.outputs["out"].clone().unwrap();
            let derivation = drv("root", &[], json!({}), &out);
            Ok(DerivationClosure {
                derivations: BTreeMap::from([(root.drv_path.clone(), derivation.clone())]),
                root: DerivationPlan {
                    drv_path: root.drv_path.clone(),
                    outputs: BTreeMap::from([("out".into(), out)]),
                    derivation,
                },
            })
        })
        .unwrap();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0]["status"], "official-error");
        assert_eq!(reports[0]["nix"]["error"], "reference too large");
        assert_eq!(reports[1]["package"], "default");
        assert_eq!(reports[1]["native"]["archive"]["status"], "match");
        // The synthetic archive lacks the real fixture's locked hash.
        assert_eq!(reports[1]["status"], "native-rejected");
    }

    #[test]
    fn walk_reports_the_deepest_diverging_input() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("default.nix"), MODULE).unwrap();
        fs::write(dir.path().join("flake.nix"), NIXPKGS_FLAKE).unwrap();
        let (nar, hash) = source::nar(dir.path()).unwrap();
        let native = Native::new(&nar, &hash, ROOT_FLAKE, LOCK).unwrap();
        let root = native.package("default", false).unwrap();
        let a = native
            .package_info(
                "default",
                false,
                "builtins.elemAt (package).drvAttrs.nativeBuildInputs 0",
            )
            .unwrap();
        let a_out = a.outputs["out"].clone().unwrap();
        // Nix omits the separator after an empty nested list.
        assert_eq!(root.env["flags"], "x y");

        // Pretend Nix computed different paths for b and therefore root,
        // while agreeing on a. The walk must stop at b, not root or a.
        let (b_drv, b_out) = (fake("b.drv"), fake("b"));
        let (root_drv, root_out) = (
            format!("/nix/store/{}-root.drv", "y".repeat(32)),
            fake("root"),
        );
        let derivations = BTreeMap::from([
            (
                a.drv_path.clone(),
                drv("a", &[], json!({ "name": "a" }), &a_out),
            ),
            (
                b_drv.clone(),
                drv(
                    "b",
                    &[&a.drv_path],
                    json!({ "name": "b", "dep": a_out }),
                    &b_out,
                ),
            ),
            (
                root_drv.clone(),
                drv(
                    "root",
                    &[&a.drv_path, &b_drv],
                    json!({
                        "name": "root", "stdenv": b_out, "flags": "x y",
                        "nativeBuildInputs": format!("{a_out} {b_out}"),
                    }),
                    &root_out,
                ),
            ),
        ]);
        let closure = DerivationClosure {
            root: DerivationPlan {
                drv_path: root_drv.clone(),
                outputs: BTreeMap::from([("out".into(), root_out)]),
                derivation: derivations[&root_drv].clone(),
            },
            derivations,
        };
        let report = verdict(&native, &closure, "default", false, Ok(root)).unwrap();
        assert_eq!(report["status"], "mismatch");
        let divergence = &report["divergence"];
        assert_eq!(
            divergence["kind"], "first-diverging-derivation",
            "{report:#}"
        );
        assert_eq!(divergence["nix_drv"], b_drv);
        assert_eq!(divergence["name"], "b");
        let chain = divergence["chain"].as_array().unwrap();
        assert_eq!(chain.len(), 2);
        // Attributes are tried in name order, so the list position wins.
        let step = format!("packages.x86_64-linux.default.nativeBuildInputs[1] ({b_drv})");
        assert_eq!(chain[1], step.as_str());
        let fields: Vec<&str> = divergence["differences"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["field"].as_str().unwrap())
            .collect();
        assert_eq!(fields, ["outputs", "env.out"]);

        // Identical results need no walk.
        let same = native.package("default", false).unwrap();
        let mut agreeing = closure;
        agreeing.root.drv_path = same.drv_path.clone();
        agreeing.root.outputs =
            BTreeMap::from([("out".into(), same.outputs["out"].clone().unwrap())]);
        let report = verdict(&native, &agreeing, "default", false, Ok(same)).unwrap();
        assert_eq!(report["status"], "match");

        // The same .drv with another output path is a mismatch reported at
        // the root, not a match or an empty divergence.
        let same = native.package("default", false).unwrap();
        let other = fake("root-other");
        let mut moved = agreeing;
        moved.root.outputs = BTreeMap::from([("out".into(), other.clone())]);
        // Retain the divergent b input. Following it would misattribute
        // the wrapper's output mismatch to a different derivation.
        let mut wrapper = moved.derivations[&root_drv].clone();
        wrapper["outputs"]["out"]["path"] = bare(&other).into();
        wrapper["env"]["out"] = other.into();
        moved.derivations.insert(same.drv_path.clone(), wrapper);
        let report = verdict(&native, &moved, "default", false, Ok(same)).unwrap();
        assert_eq!(report["status"], "mismatch");
        assert_eq!(report["divergence"]["chain"].as_array().unwrap().len(), 1);
        assert_eq!(report["divergence"]["differences"][0]["field"], "outputs");

        // An input with the official .drv path but another output path is
        // still visited and reported, not skipped as shared.
        let root = native.package("default", false).unwrap();
        let a_other = fake("a-other");
        let (root_drv, root_out) = (
            format!("/nix/store/{}-root.drv", "y".repeat(32)),
            fake("root"),
        );
        let derivations = BTreeMap::from([
            (
                a.drv_path.clone(),
                drv("a", &[], json!({ "name": "a" }), &a_other),
            ),
            (
                root_drv.clone(),
                drv(
                    "root",
                    &[&a.drv_path],
                    json!({ "name": "root", "nativeBuildInputs": format!("{a_other} {}", fake("b")) }),
                    &root_out,
                ),
            ),
        ]);
        let closure = DerivationClosure {
            root: DerivationPlan {
                drv_path: root_drv.clone(),
                outputs: BTreeMap::from([("out".into(), root_out)]),
                derivation: derivations[&root_drv].clone(),
            },
            derivations,
        };
        let report = verdict(&native, &closure, "default", false, Ok(root)).unwrap();
        assert_eq!(
            report["divergence"]["nix_drv"],
            a.drv_path.as_str(),
            "{report:#}"
        );

        // Two attributes share a's .drv but disagree on outputs. The one
        // that matches sorts first; the walk still follows the other.
        let root = native.package("default", false).unwrap();
        let derivations = BTreeMap::from([
            (
                a.drv_path.clone(),
                drv("a", &[], json!({ "name": "a" }), &a_out),
            ),
            (
                root_drv.clone(),
                drv(
                    "root",
                    &[&a.drv_path],
                    json!({ "name": "root", "nativeBuildInputs": format!("{a_out} {}", fake("b")), "zzz": a_out }),
                    &fake("root"),
                ),
            ),
        ]);
        let closure = DerivationClosure {
            root: DerivationPlan {
                drv_path: root_drv.clone(),
                outputs: BTreeMap::from([("out".into(), fake("root"))]),
                derivation: derivations[&root_drv].clone(),
            },
            derivations,
        };
        let report = verdict(&native, &closure, "default", false, Ok(root)).unwrap();
        let divergence = &report["divergence"];
        assert_eq!(divergence["nix_drv"], a.drv_path.as_str(), "{report:#}");
        let step = format!("packages.x86_64-linux.default.zzz ({})", a.drv_path);
        assert_eq!(divergence["chain"][1], step.as_str());

        // One list holds a twice; only the second native item differs.
        let root = native.package("default", false).unwrap();
        let derivations = BTreeMap::from([
            (
                a.drv_path.clone(),
                drv("a", &[], json!({ "name": "a" }), &a_out),
            ),
            (
                root_drv.clone(),
                drv(
                    "root",
                    &[&a.drv_path],
                    json!({ "name": "root", "twice": format!("{a_out} {a_out}") }),
                    &fake("root"),
                ),
            ),
        ]);
        let closure = DerivationClosure {
            root: DerivationPlan {
                drv_path: root_drv.clone(),
                outputs: BTreeMap::from([("out".into(), fake("root"))]),
                derivation: derivations[&root_drv].clone(),
            },
            derivations,
        };
        let report = verdict(&native, &closure, "default", false, Ok(root)).unwrap();
        let step = format!("packages.x86_64-linux.default.twice[1] ({})", a.drv_path);
        assert_eq!(
            report["divergence"]["chain"][1],
            step.as_str(),
            "{report:#}"
        );

        // Both root inputs diverge, and the first one walked (native b) also
        // holds the second (native a). Queuing the second at root must not
        // stop the walk from reaching it through the first.
        let root = native.package("default", false).unwrap();
        let first = format!("/nix/store/{}-b.drv", "1".repeat(32));
        let second = format!("/nix/store/{}-a.drv", "2".repeat(32));
        let (first_out, second_out) = (fake("b-moved"), fake("a-moved"));
        let derivations = BTreeMap::from([
            (
                second.clone(),
                drv("a", &[], json!({ "name": "a" }), &second_out),
            ),
            (
                first.clone(),
                drv(
                    "b",
                    &[&second],
                    json!({ "name": "b", "dep": second_out }),
                    &first_out,
                ),
            ),
            (
                root_drv.clone(),
                drv(
                    "root",
                    &[&first, &second],
                    json!({ "name": "root", "stdenv": first_out, "nativeBuildInputs": format!("{second_out} {first_out}") }),
                    &fake("root"),
                ),
            ),
        ]);
        let closure = DerivationClosure {
            root: DerivationPlan {
                drv_path: root_drv.clone(),
                outputs: BTreeMap::from([("out".into(), fake("root"))]),
                derivation: derivations[&root_drv].clone(),
            },
            derivations,
        };
        let report = verdict(&native, &closure, "default", false, Ok(root)).unwrap();
        let divergence = &report["divergence"];
        assert_eq!(divergence["nix_drv"], second.as_str(), "{report:#}");
        assert_eq!(divergence["chain"].as_array().unwrap().len(), 3);
    }
}
