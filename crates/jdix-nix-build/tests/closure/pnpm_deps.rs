//! ClosurePlan's choice among `fetchPnpmDeps` siblings with the same output,
//! and the store it realizes.
use super::*;
use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use sha2::Sha512;

const PNPM_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const PNPM_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const PNPM: &str = "/nix/store/33333333333333333333333333333333-pnpm-9.15.9";
const ONE_URL: &str = "https://registry.npmjs.org/one/-/one-1.0.0.tgz";
const PACKAGE_JSON: &[u8] = br#"{"name":"one","version":"1.0.0"}"#;

const INSTALL_PHASE: &str = r#"runHook preInstall
export HOME=$(mktemp -d)
storePath=$out
pnpm config set store-dir $storePath
pnpm install \
    --force \
    --ignore-scripts \
    --registry="$NIX_NPM_REGISTRY" \
    --frozen-lockfile
echo 2 > $out/.fetcher-version
runHook postInstall
"#;
const FIXUP_PHASE: &str = r#"runHook preFixup
for f in $(find $storePath -name "*.json"); do
  jq --sort-keys "del(.. | .checkedAt?)" $f | sponge $f
done
runHook postFixup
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

fn integrity(bytes: &[u8]) -> String {
    format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(bytes)))
}

fn lock() -> String {
    format!(
        "lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      one:
        specifier: ^1.0.0
        version: 1.0.0

packages:

  one@1.0.0:
    resolution: {{integrity: {}}}

snapshots:

  one@1.0.0: {{}}
",
        integrity(&tarball())
    )
}

fn leak(text: String) -> &'static str {
    text.leak()
}

/// The store of pnpm 9 with the one package.
fn expected() -> Node {
    let index = format!(
        r#"{{
  "files": {{
    "package.json": {{
      "integrity": "{}",
      "mode": 420,
      "size": {}
    }}
  }},
  "name": "one",
  "requiresBuild": false,
  "version": "1.0.0"
}}
"#,
        integrity(PACKAGE_JSON),
        PACKAGE_JSON.len()
    );
    let file = hex::encode(Sha512::digest(PACKAGE_JSON));
    let package = hex::encode(Sha512::digest(tarball()));
    let mut files = [
        (file[..2].to_owned(), file[2..].to_owned(), PACKAGE_JSON),
        (
            package[..2].to_owned(),
            format!("{}-index.json", &package[2..]),
            index.as_bytes(),
        ),
    ];
    files.sort();
    let files = files.map(|(dir, name, bytes)| {
        let file = Node::File(bytes.to_vec(), false);
        (leak(dir), Node::Dir(vec![(leak(name), file)]))
    });
    Node::Dir(vec![
        (".fetcher-version", Node::File(b"2\n".to_vec(), false)),
        (
            "v3",
            Node::Dir(vec![("files", Node::Dir(files.into_iter().collect()))]),
        ),
    ])
}

fn output() -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash("app-pnpm-deps", hash).unwrap().path;
    (path, hash.sri())
}

/// `fetchPnpmDeps` reading its lockfile from a source, or from `src_drv`.
fn pnpm_deps(src: &str, src_drv: Option<&str>) -> Value {
    let (out, sri) = output();
    let mut drv = derivation(
        "app-pnpm-deps",
        None,
        json!({
            "dontBuild": "1",
            "dontConfigure": "1",
            "fetcherVersion": "2",
            "fixupPhase": FIXUP_PHASE,
            "installPhase": INSTALL_PHASE,
            "nativeBuildInputs": PNPM,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "src": src,
        }),
        src_drv.as_slice(),
        &[PNPM_BUILDER],
    );
    if src_drv.is_none() {
        drv["inputs"]["srcs"] = json!([base(PNPM_BUILDER), base(src)]);
    }
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", PNPM_BUILDER]);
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
    let sources = [PNPM_BUILDER.into(), PNPM_SRC.into()];
    closure.sources.extend(sources);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    let lock = Node::File(lock().into_bytes(), false);
    cache.add(PNPM_SRC, Node::Dir(vec![("pnpm-lock.yaml", lock)]), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_that_can_be_fetched() {
    let good = pnpm_deps(PNPM_SRC, None);
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("touch pnpm-lock.yaml");
    // TOOL_DRV stands in for a source that this host cannot build.
    let from_tool = pnpm_deps(TOOL, Some(TOOL_DRV));
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (from_tool, good, SRC2_DRV),
    ] {
        let mut closure = siblings(first, second);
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
        assert!(cache.requested(PNPM_SRC));
    }
}

#[test]
fn realizes_a_store_from_a_cached_source() {
    let mut closure = siblings(pnpm_deps(PNPM_SRC, None), pnpm_deps(PNPM_SRC, None));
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

/// The same with pnpm 11 and the fixup phase of a fetcher version.
fn pnpm_11(version: &str, dump: &str) -> Value {
    let mut drv = pnpm_deps(PNPM_SRC, None);
    let env = &mut drv["env"];
    env["fetcherVersion"] = json!(version);
    env["installPhase"] = json!(INSTALL_PHASE.replace("echo 2", &format!("echo {version}")));
    env["fixupPhase"] = json!(FIXUP_PHASE.replace(
        "runHook postFixup",
        &format!(
            "rm -rf $storePath/{{v3,v10,v11}}/projects
pnpm-fixup-state-db \"$storePath/v11\";
{dump}
--zstd -cf $out/pnpm-store.tar.zst .
runHook postFixup"
        ),
    ));
    env["nativeBuildInputs"] = json!(format!(
        "{} /nix/store/99999999999999999999999999999999-sqlite-3.51.2-bin",
        PNPM.replace("9.15.9", "11.27.0")
    ));
    drv
}

#[test]
fn plans_the_sibling_that_dumps_the_database_of_pnpm_11() {
    let raw = pnpm_11("3", "");
    let dumped = pnpm_11(
        "4",
        "sqlite3 \"$storePath/v11/index.db\" .dump > \"$storePath/v11/index.db.sql\"
rm \"$storePath/v11/index.db\"",
    );
    for (first, second, chosen) in [
        (raw.clone(), dumped.clone(), SRC2_DRV),
        (dumped, raw, SRC_DRV),
    ] {
        let cache = cache();
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&siblings(first, second), &cache);
        assert_eq!(plan.unwrap().fetches(), [chosen]);
    }
}
