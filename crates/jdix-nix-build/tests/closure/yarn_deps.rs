//! ClosurePlan's choice among `fetchYarnBerryDeps` siblings with the same
//! output, and the offline cache it realizes from two inputs.
use super::*;
use flate2::{Compression, write::GzEncoder};
use sha2::Sha512;

const YARN_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const MISSING: &str = "/nix/store/88888888888888888888888888888888-missing.json";
const UNCACHED: &str = "/nix/store/99999999999999999999999999999999-missing.json";
const YARN_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const FETCHER: &str = "/nix/store/33333333333333333333333333333333-yarn-berry-4-fetcher-1.3.1";
const ONE_URL: &str = "https://registry.npmjs.org/one/-/one-1.0.0.tgz";
const PACKAGE_JSON: &[u8] = b"{}";
const BUILD_PHASE: &str = "runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
yarn-berry-fetcher fetch $yarnLock $missingHashes

runHook postBuild
";
const LOCK: &str = r#"__metadata:
  version: 8
  cacheKey: 10c0

"one@npm:^1.0.0":
  version: 1.0.0
  resolution: "one@npm:1.0.0"
  conditions: os=linux
  languageName: node
  linkType: hard
"#;

fn tarball() -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut header = tar::Header::new_ustar();
    header.set_size(PACKAGE_JSON.len() as u64);
    header.set_mode(0o644);
    tar.append_data(&mut header, "package/package.json", PACKAGE_JSON)
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// Yarn's uncompressed archive of the one package.
fn zip() -> Vec<u8> {
    let mut crc = flate2::Crc::new();
    crc.update(PACKAGE_JSON);
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for (name, needed, mode, contents) in [
        ("node_modules/", 20, 0o040_755_u32, &b""[..]),
        ("node_modules/one/", 20, 0o040_755, b""),
        ("node_modules/one/package.json", 10, 0o100_644, PACKAGE_JSON),
    ] {
        let start = u8::try_from(out.len()).unwrap();
        let size = u8::try_from(contents.len()).unwrap();
        let sum = if contents.is_empty() { 0 } else { crc.sum() };
        let mut fields = vec![needed, 0, 0, 0, 0, 0, 0x40, 0xae, 0xd6, 0x08];
        fields.extend(sum.to_le_bytes());
        fields.extend([size, 0, 0, 0, size, 0, 0, 0]);
        fields.extend([u8::try_from(name.len()).unwrap(), 0, 0, 0]);
        out.extend([b"PK\x03\x04", &fields[..], name.as_bytes(), contents].concat());
        directory.extend([b"PK\x01\x02\x3f\x03", &fields[..], &[0; 6]].concat());
        directory.extend((mode << 16).to_le_bytes());
        directory.extend([start, 0, 0, 0]);
        directory.extend(name.as_bytes());
    }
    let [start, len] = [out.len(), directory.len()].map(|n| u32::try_from(n).unwrap());
    out.extend(directory);
    out.extend([b'P', b'K', 5, 6, 0, 0, 0, 0, 3, 0, 3, 0]);
    out.extend([len.to_le_bytes(), start.to_le_bytes()].concat());
    out.extend([0; 2]);
    out
}

fn missing() -> Vec<u8> {
    let digest = hex::encode(Sha512::digest(zip()));
    format!("{{\"one@npm:1.0.0\":\"{digest}\"}}").into_bytes()
}

fn expected() -> Node {
    let archive = Node::File(zip(), false);
    Node::Dir(vec![
        (
            "cache",
            Node::Dir(vec![("one-npm-1.0.0-d8f6d3c816-10c0.zip", archive)]),
        ),
        ("missing-hashes.json", Node::File(missing(), false)),
        ("yarn.lock", Node::File(LOCK.into(), false)),
    ])
}

fn output() -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash("offline", hash).unwrap().path;
    (path, hash.sri())
}

/// `fetchYarnBerryDeps` with `missing` as a source, or from `missing_drv`.
fn yarn_deps(missing: &str, missing_drv: Option<&str>) -> Value {
    let (out, sri) = output();
    let mut drv = derivation(
        "offline",
        None,
        json!({
            "buildPhase": BUILD_PHASE,
            "dontFixup": "1",
            "dontInstall": "1",
            "missingHashes": missing,
            "nativeBuildInputs": FETCHER,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "src": YARN_SRC,
        }),
        missing_drv.as_slice(),
        &[YARN_BUILDER],
    );
    let mut srcs = vec![base(YARN_BUILDER), base(YARN_SRC)];
    if missing_drv.is_none() {
        srcs.push(base(missing));
    }
    drv["inputs"]["srcs"] = json!(srcs);
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", YARN_BUILDER]);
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
    let sources = [YARN_BUILDER, YARN_SRC, MISSING].map(Into::into);
    closure.sources.extend(sources);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    let lock = Node::File(LOCK.into(), false);
    cache.add(YARN_SRC, Node::Dir(vec![("yarn.lock", lock)]), &[]);
    cache.add(MISSING, Node::File(missing(), false), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_whose_inputs_are_all_available() {
    let good = yarn_deps(MISSING, None);
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("touch yarn.lock");
    // TOOL_DRV stands in for a second input that this host cannot build.
    let from_tool = yarn_deps(TOOL, Some(TOOL_DRV));
    // The binary cache does not have this second input.
    let uncached = yarn_deps(UNCACHED, None);
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (from_tool, good.clone(), SRC2_DRV),
        (uncached, good, SRC2_DRV),
    ] {
        let mut closure = siblings(first, second);
        closure.sources.insert(UNCACHED.into());
        let tool = closure.derivations.get_mut(TOOL_DRV).unwrap();
        tool.json["env"]["requiredSystemFeatures"] = json!("kvm");
        // The package itself does not need the tool here.
        let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
        root["inputs"]["drvs"]
            .as_object_mut()
            .unwrap()
            .remove(base(TOOL_DRV));
        let cache = cache();
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [chosen]);
        assert_eq!(plan.builds(), [ROOT_DRV]);
        assert!(cache.requested(YARN_SRC) && cache.requested(MISSING));
    }
}

#[test]
fn realizes_an_offline_cache_from_cached_sources() {
    let mut closure = siblings(yarn_deps(MISSING, None), yarn_deps(MISSING, None));
    closure.drv_path = SRC_DRV.into();
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url: &str| {
                assert_eq!(url, ONE_URL);
                Ok(Cursor::new(tarball()))
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, output().0);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected()));
}
