//! nixpkgs' `fetchPnpmDeps` realized natively from synthetic lockfiles.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Fetcher, Input, LocalObject, StoreInputs, StoreOutput,
};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::nar_from_files;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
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
const PNPM_9: &str = "/nix/store/33333333333333333333333333333333-pnpm-9.15.9";
const PNPM_10: &str = "/nix/store/33333333333333333333333333333333-pnpm-10.26.1";
const PNPM_11: &str = "/nix/store/33333333333333333333333333333333-pnpm-11.27.0";
const PNPM_12: &str = "/nix/store/33333333333333333333333333333333-pnpm-12.9.0";
const SQLITE: &str = "/nix/store/99999999999999999999999999999999-sqlite-3.53.3-bin";
const SRC: &str = "44444444444444444444444444444444-source";
const DEPS_DRV: &str = "55555555555555555555555555555555-app-pnpm-deps.drv";
const NAME: &str = "app-pnpm-deps";

const INSTALL_PHASE: &str = r#"runHook preInstall

lockfileVersion="$(yq -r .lockfileVersion pnpm-lock.yaml)"
if [[ ${lockfileVersion:0:1} -gt @m@ ]]; then
  echo "ERROR: lockfileVersion $lockfileVersion in pnpm-lock.yaml is too new for the provided pnpm version @m@!"
  exit 1
fi

export HOME=$(mktemp -d)

# A comment.
if [[ @v@ -ge 3 ]]; then
  mkdir $out
  storePath=$(mktemp -d)
else
  storePath=$out
fi

pushd ..
pnpm config set manage-package-manager-versions false
popd

pnpm config set store-dir $storePath
pnpm config set side-effects-cache false
pnpm config set update-notifier false
pnpm install \
    --force \
    --ignore-scripts \
    @filter@ \
    --registry="$NIX_NPM_REGISTRY" \
    --frozen-lockfile

if [[ @v@ -gt 1 ]]; then
  echo @v@ > $out/.fetcher-version
fi

runHook postInstall
"#;

const FIXUP_PHASE: &str = r#"runHook preFixup

for f in $(find $storePath -name "*.json"); do
  jq --sort-keys "del(.. | .checkedAt?)" $f | sponge $f
done

if [[ @v@ -ge 2 ]]; then
  find $storePath -type f -name "*-exec" -print0 | xargs -0 chmod 555
  find $storePath -type f -not -name "*-exec" -print0 | xargs -0 chmod 444
  find $storePath -type d -print0 | xargs -0 chmod 555
fi

if [[ @v@ -ge 3 ]]; then
  (
    cd $storePath
    tar --sort=name \
      --mtime="@$SOURCE_DATE_EPOCH" \
      --owner=0 --group=0 --numeric-owner \
      --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
      --zstd -cf $out/pnpm-store.tar.zst .
  )
fi

runHook postFixup
"#;

/// What it has for pnpm 11 before the modes are set.
const DUMP_PHASE: &str = r#"
rm -rf $storePath/{v3,v10,v11}/projects

if [ -f "$storePath/v11/index.db" ]; then
  pnpm-fixup-state-db "$storePath/v11";
  if [[ @v@ -ge 4 ]]; then
    sqlite3 "$storePath/v11/index.db" .dump > "$storePath/v11/index.db.sql"
    rm "$storePath/v11/index.db"
    sed -i "s/,x'/,X'/g" "$storePath/v11/index.db.sql"
  fi
fi
"#;

const LEFT_URL: &str = "https://registry.npmjs.org/left/-/left-1.0.0.tgz";
const RIGHT_URL: &str = "https://registry.npmjs.org/@scope/right/-/right-2.0.0-rc.1.tgz";
const TOOL_URL: &str = "https://mirror.example.invalid/tool.tgz";

/// A file of a package: name, contents and mode.
type Entry = (&'static str, &'static str, u32);

const LEFT: &[Entry] = &[
    // The key order here is not the one of the index.
    (
        "package/package.json",
        "\u{feff}{\"version\":\"1.0.0\",\"name\":\"left\"}",
        0o644,
    ),
    ("package/lib/é.js", "shared", 0o644),
    ("package/bin/run", "shared", 0o755),
];
const RIGHT: &[Entry] = &[
    (
        "right/package.json",
        "{\"name\":\"@scope/right\",\"version\":\"2.0.0-rc.1\",\"scripts\":{\"postinstall\":\"make\"}}",
        0o100_644,
    ),
    // Replaced by the entry after it, so its contents are not stored.
    ("right/index.js", "old", 0o644),
    ("right/index.js", "", 0o644),
];
const TOOL: &[Entry] = &[("package/binding.gyp", "{}", 0o600)];

fn tarball(entries: &[Entry]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (name, contents, mode) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_size(contents.len() as u64);
        header.set_mode(*mode);
        tar.append_data(&mut header, name, contents.as_bytes())
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn sha512(bytes: &[u8]) -> String {
    format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(bytes)))
}

fn sha1(bytes: &[u8]) -> String {
    format!("sha1-{}", BASE64_STANDARD.encode(Sha1::digest(bytes)))
}

fn lock() -> String {
    format!(
        "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true

importers:

  .:
    dependencies:
      left:
        specifier: ^1.0.0
        version: 1.0.0(@scope/right@2.0.0-rc.1)
      web:
        specifier: workspace:*
        version: link:packages/web

  packages/web:
    dependencies:
      local:
        specifier: file:../local
        version: file:packages/local
    devDependencies:
      alias:
        specifier: npm:tool@3.0.0
        version: tool@3.0.0

packages:

  '@scope/right@2.0.0-rc.1':
    resolution: {{integrity: {}}}

  left@1.0.0:
    resolution: {{integrity: {}}}
    engines: {{node: '>=8'}}
    peerDependencies:
      '@scope/right': '*'

  local@file:packages/local:
    resolution: {{directory: packages/local, type: directory}}

  tool@3.0.0:
    resolution: {{integrity: {}, tarball: {TOOL_URL}}}
    os: [darwin]

  unused@4.0.0:
    resolution: {{integrity: {}}}

snapshots:

  '@scope/right@2.0.0-rc.1': {{}}

  left@1.0.0(@scope/right@2.0.0-rc.1):
    dependencies:
      '@scope/right': 2.0.0-rc.1

  local@file:packages/local: {{}}

  tool@3.0.0: {{}}

  unused@4.0.0: {{}}
",
        sha512(&tarball(RIGHT)),
        sha512(&tarball(LEFT)),
        sha1(&tarball(TOOL)),
        sha512(b"unused"),
    )
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    Ok(Cursor::new(tarball(match url {
        LEFT_URL => LEFT,
        RIGHT_URL => RIGHT,
        TOOL_URL => TOOL,
        other => return Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    })))
}

/// Files by path, with whether they are executable.
type Files = BTreeMap<String, (Vec<u8>, bool)>;

/// The store of `packages`, written out by hand from pnpm's store format.
fn store(pnpm: u8, packages: &[(&str, &[Entry])]) -> Files {
    let mut files = Files::new();
    for (id, entries) in packages {
        let tarball = tarball(entries);
        let digest = match *id {
            "tool@3.0.0" | "tool@3.0.0+twin" => hex::encode(Sha1::digest(&tarball)),
            _ => hex::encode(Sha512::digest(&tarball)),
        };
        let last: BTreeMap<_, _> = entries
            .iter()
            .map(|(name, contents, mode)| (name.split_once('/').unwrap().1, (*contents, *mode)))
            .collect();
        let mut listed = Vec::new();
        for (name, (contents, mode)) in last {
            let hex = hex::encode(Sha512::digest(contents));
            let executable = mode & 0o111 != 0;
            let suffix = if executable { "-exec" } else { "" };
            let root = if pnpm == 9 { "v3" } else { "v10" };
            files.insert(
                format!("{root}/files/{}/{}{suffix}", &hex[..2], &hex[2..]),
                (contents.into(), executable),
            );
            listed.push(format!(
                "    \"{name}\": {{\n      \"integrity\": \"{}\",\n      \"mode\": {mode},\n      \"size\": {}\n    }}",
                sha512(contents.as_bytes()),
                contents.len()
            ));
        }
        let listed = listed.join(",\n");
        let index = match *id {
            "left@1.0.0" => format!(
                "{{\n  \"files\": {{\n{listed}\n  }},\n  \"name\": \"left\",\n  \"requiresBuild\": false,\n  \"version\": \"1.0.0\"\n}}\n"
            ),
            "@scope/right@2.0.0-rc.1" => format!(
                "{{\n  \"files\": {{\n{listed}\n  }},\n  \"name\": \"@scope/right\",\n  \"requiresBuild\": true,\n  \"version\": \"2.0.0-rc.1\"\n}}\n"
            ),
            // It has no package.json.
            _ => format!("{{\n  \"files\": {{\n{listed}\n  }},\n  \"requiresBuild\": true\n}}\n"),
        };
        let path = match pnpm {
            9 => format!("v3/files/{}/{}-index.json", &digest[..2], &digest[2..]),
            _ => format!(
                "v10/index/{}/{}-{}.json",
                &digest[..2],
                &digest[2..digest.len().min(64)],
                id.replace('/', "+")
            ),
        };
        files.insert(path, (index.into_bytes(), false));
    }
    files
}

/// A short string in `MessagePack`, and one of 32 to 255 bytes.
fn text(text: &str) -> Vec<u8> {
    let len = u8::try_from(text.len()).unwrap();
    let mut bytes = match len {
        0..32 => vec![0xa0 | len],
        _ => vec![0xd9, len],
    };
    bytes.extend(text.as_bytes());
    bytes
}

/// The definition of the record `name` with these keys.
fn record(name: u8, keys: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0xd4, 0x72, name, 0x90 | keys.len() as u8];
    bytes.extend(keys.iter().flat_map(|key| text(key)));
    bytes
}

/// The store of pnpm 11 for all packages, with a dump of its database, in which
/// `tool_id` stands for the package without a name.
fn store_db(pnpm: u8, tool_id: &str) -> Files {
    // pnpm 12 has the same fields in another order.
    let rust = pnpm == 12;
    let algo = text("sha512");
    let root = match rust {
        true => [
            record(0x40, &["algo", "requiresBuild", "manifest", "files"]),
            algo.clone(),
        ]
        .concat(),
        false => record(0x40, &["requiresBuild", "manifest", "algo", "files"]),
    };
    let left = [
        vec![0xc2],
        record(0x41, &["version", "name"]),
        text("1.0.0"),
        text("left"),
    ];
    let right = [
        vec![0xc3],
        record(0x41, &["version", "name", "scripts"]),
        text("2.0.0-rc.1"),
        text("@scope/right"),
        record(0x42, &["postinstall"]),
        text("make"),
    ];
    // Without a package.json the manifest is undefined, and pnpm adds the file.
    let tool = [vec![0xc3, 0xd4, 0, 0]];
    let tool_root = match rust {
        true => [
            record(0x40, &["algo", "requiresBuild", "files"]),
            algo.clone(),
        ]
        .concat(),
        false => root.clone(),
    };
    let mut tool_files = TOOL.to_vec();
    tool_files.push(("package/package.json", PLACEHOLDER, 0o644));

    let mut files = Files::new();
    let mut rows = BTreeMap::new();
    for (id, sri, root, start, entries, last_record) in [
        (
            "left@1.0.0",
            sha512(&tarball(LEFT)),
            &root,
            left.concat(),
            LEFT,
            0x42,
        ),
        (
            "@scope/right@2.0.0-rc.1",
            sha512(&tarball(RIGHT)),
            &root,
            right.concat(),
            // The replaced file is not in the store.
            &[RIGHT[0], RIGHT[2]],
            0x43,
        ),
        (
            tool_id,
            sha1(&tarball(TOOL)),
            &tool_root,
            match rust {
                true => vec![0xc3],
                false => tool.concat(),
            },
            &tool_files,
            0x41,
        ),
    ] {
        let mut index = [root.clone(), start].concat();
        let mut entries = entries.to_vec();
        let mut keys = ["checkedAt", "digest", "mode", "size"];
        if rust {
            entries.sort();
            keys.rotate_left(1);
        } else {
            index.extend(&algo);
        }
        index.push(0x80 | entries.len() as u8);
        for (at, (name, contents, mode)) in entries.iter().enumerate() {
            let hex = hex::encode(Sha512::digest(contents));
            index.extend(text(name.split_once('/').unwrap().1));
            if at == 0 {
                index.extend(record(last_record, &keys));
            } else {
                index.push(last_record);
            }
            if !rust {
                index.push(0);
            }
            index.extend(text(&hex));
            index.push(0xcd);
            index.extend(u16::try_from(*mode).unwrap().to_be_bytes());
            match contents.len() {
                size @ 0..64 => index.push(size as u8),
                size => index.extend([0xcc, size as u8]),
            }
            if rust {
                index.push(0);
            }
            let executable = mode & 0o111 != 0;
            let suffix = if executable { "-exec" } else { "" };
            files.insert(
                format!("v11/files/{}/{}{suffix}", &hex[..2], &hex[2..]),
                ((*contents).into(), executable),
            );
        }
        let row = format!(
            "INSERT INTO package_index VALUES(unistr('{sri}\\u0009{id}'),X'{}');\n",
            hex::encode(index)
        );
        rows.insert(sri, row);
    }
    let table = match rust {
        true => {
            "
              key TEXT PRIMARY KEY,
              data BLOB NOT NULL
            ) WITHOUT ROWID"
        }
        false => {
            "
          key TEXT PRIMARY KEY,
          data BLOB NOT NULL
        ) WITHOUT ROWID
      "
        }
    };
    let dump = format!(
        "PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE package_index ({table};
{}ANALYZE sqlite_schema;
INSERT INTO sqlite_stat1 VALUES('package_index','package_index','3 1');
COMMIT;
",
        rows.into_values().collect::<String>()
    );
    files.insert("v11/index.db.sql".into(), (dump.into(), false));
    files
}

/// What pnpm 11 and later add to a package without a `package.json`.
const PLACEHOLDER: &str = "{\"_pnpmPlaceholder\":\"This file was generated by pnpm. The original package did not contain a package.json.\"}";

const ALL: &[(&str, &[Entry])] = &[
    ("left@1.0.0", LEFT),
    ("@scope/right@2.0.0-rc.1", RIGHT),
    ("tool@3.0.0", TOOL),
];

/// A block of a tar archive in the form GNU tar writes for POSIX archives.
fn block(name: &str, mode: &str, size: usize, kind: u8) -> Vec<u8> {
    let mut block = vec![0; 512];
    let mut put = |at: usize, bytes: &[u8]| block[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &name.as_bytes()[..name.len().min(100)]);
    put(100, mode.as_bytes());
    put(108, b"0000000\x000000000\0");
    put(
        124,
        format!("{size:011o}\x0002263523000\0        ").as_bytes(),
    );
    put(156, &[kind]);
    put(257, b"ustar\x0000");
    let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

/// The compressed archive of a store of pnpm 10 or 11 with its empty directories.
fn archive(pnpm: u8, files: &Files) -> Vec<u8> {
    // The version of the store, which pnpm 12 shares with 11.
    let pnpm = pnpm.min(11);
    let mut entries: BTreeMap<String, Option<&(Vec<u8>, bool)>> = BTreeMap::new();
    entries.insert("./".into(), None);
    entries.insert(format!("./v{pnpm}/"), None);
    let kinds: &[&str] = if pnpm == 10 {
        &["files", "index"]
    } else {
        &["files"]
    };
    for kind in kinds {
        entries.insert(format!("./v{pnpm}/{kind}/"), None);
        for byte in 0..=255 {
            entries.insert(format!("./v{pnpm}/{kind}/{byte:02x}/"), None);
        }
    }
    for (path, file) in files {
        entries.insert(format!("./{path}"), Some(file));
    }
    let mut tar = Vec::new();
    for (path, file) in entries {
        if path.len() > 100 {
            let (dir, name) = path.rsplit_once('/').unwrap();
            // The length of the record includes its own three digits.
            let record = format!("{} path={path}\n", path.len() + 10);
            assert_eq!(record.len(), path.len() + 10);
            let header = format!("{dir}/PaxHeaders/{name}");
            tar.extend(block(&header, "0000644", record.len(), b'x'));
            tar.extend(record.into_bytes());
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        let (contents, executable) = file.map_or((&[][..], true), |(c, e)| (c, *e));
        let mode = if executable { "0000555" } else { "0000444" };
        let kind = if file.is_some() { b'0' } else { b'5' };
        tar.extend(block(&path, mode, contents.len(), kind));
        tar.extend(contents);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize((tar.len() + 1024).next_multiple_of(10240), 0);
    let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.multithread(2).unwrap();
    encoder.write_all(&tar).unwrap();
    encoder.finish().unwrap()
}

/// The output of a fetcher version.
fn expected(version: u8, pnpm: u8, packages: &[(&str, &[Entry])]) -> Files {
    let files = match pnpm {
        11 | 12 => store_db(pnpm, packages.last().unwrap().0),
        _ => store(pnpm, packages),
    };
    finished(version, pnpm, files)
}

/// The output with this store.
fn finished(version: u8, pnpm: u8, mut files: Files) -> Files {
    if version > 2 {
        files = Files::from([("pnpm-store.tar.zst".into(), (archive(pnpm, &files), false))]);
    }
    if version > 1 {
        files.insert(
            ".fetcher-version".into(),
            (format!("{version}\n").into(), false),
        );
    }
    files
}

fn hash(files: &Files) -> FixedHash {
    let nar = nar_from_files(files.iter().map(|(p, (b, x))| (p.as_str(), &b[..], *x))).unwrap();
    FixedHash::Nar(Sha256::digest(&nar).into())
}

/// `fetchPnpmDeps` as nixpkgs generated it without structured attributes.
fn deps(files: &Files, version: u8, pnpm: &str, filter: &str) -> Value {
    let major = pnpm.split("pnpm-").nth(1).unwrap().split('.').next();
    let render = |phase: &str| {
        phase
            .replace("@v@", &version.to_string())
            .replace("@m@", major.unwrap())
            .replace("@filter@", filter)
    };
    let fixup = match major {
        Some("11" | "12") => FIXUP_PHASE.replacen("\ndone\n", &format!("\ndone\n{DUMP_PHASE}"), 1),
        _ => FIXUP_PHASE.to_owned(),
    };
    let install = match major {
        Some("12") => INSTALL_PHASE.replace(
            "pushd ..",
            "export pnpm_config_force_ignores_platform=true\npushd ..",
        ),
        _ => INSTALL_PHASE.to_owned(),
    };
    let hash = hash(files);
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "builder": BASH,
            "dontBuild": "1",
            "dontConfigure": "1",
            "fetcherVersion": version.to_string(),
            "fixupPhase": render(&fixup),
            "installPhase": render(&install),
            "name": NAME,
            "nativeBuildInputs": format!("{STORE}88888888888888888888888888888888-jq-1.8 {pnpm} {SQLITE}"),
            "out": FixedOutput::from_hash(NAME, hash).unwrap().path,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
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
    attrs["dontBuild"] = json!(true);
    attrs["dontConfigure"] = json!(true);
    let version = attrs["fetcherVersion"].as_str().unwrap().parse::<u8>();
    attrs["fetcherVersion"] = json!(version.unwrap());
    let tools = attrs["nativeBuildInputs"].as_str().unwrap().to_owned();
    attrs["nativeBuildInputs"] = tools.split(' ').collect();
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

    fn source(&self, files: &[(&str, &str)]) -> StoreInputs {
        let path = self.store.join(SRC);
        for (name, text) in files {
            let path = path.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let nar = nar_from_files(files.iter().map(|(p, b)| (*p, b.as_bytes(), false))).unwrap();
        StoreInputs {
            objects: vec![LocalObject {
                store_path: format!("{STORE}{SRC}"),
                nar_hash: format!("sha256:{}", nix32(&Sha256::digest(&nar))),
                path,
                references: BTreeSet::new(),
            }],
            bindings: BTreeMap::from([(Input::Source(SRC.into()), format!("{STORE}{SRC}"))]),
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        }
    }

    /// The source of a workspace with two projects.
    fn workspace(&self) -> StoreInputs {
        self.source(&[
            ("package.json", "{\"name\":\"app\"}"),
            ("packages/web/package.json", "{\"name\":\"@app/web\"}"),
            ("pnpm-lock.yaml", &lock()),
            ("pnpm-workspace.yaml", "packages:\n  - packages/*\n"),
        ])
    }

    fn realize(
        &self,
        drv: &Value,
        inputs: &StoreInputs,
        get: impl FnMut(&str) -> io::Result<Cursor<Vec<u8>>>,
    ) -> Result<StoreOutput, BuildError> {
        let doc = json!({ "version": 4, "derivations": { DEPS_DRV: drv } });
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&doc, DEPS_DRV, &self.builds, inputs)?;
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

fn no_download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

#[test]
fn realizes_the_store_of_each_fetcher_version() {
    for (version, pnpm, major) in [
        (1, PNPM_9, 9),
        (2, PNPM_9, 9),
        (3, PNPM_10, 10),
        (5, PNPM_10, 10),
        (4, PNPM_11, 11),
        (5, PNPM_11, 11),
        (4, PNPM_12, 12),
        (5, PNPM_12, 12),
    ] {
        let files = expected(version, major, ALL);
        let drv = deps(&files, version, pnpm, "");
        for drv in [drv.clone(), structured(drv)] {
            let dirs = Dirs::new();
            let inputs = dirs.workspace();
            let mut requested = Vec::new();
            let out = dirs
                .realize(&drv, &inputs, |url| {
                    requested.push(url.to_owned());
                    get(url)
                })
                .unwrap()
                .object;
            requested.sort();
            assert_eq!(requested, [TOOL_URL, RIGHT_URL, LEFT_URL]);
            // The output hash covers every path and mode. Nothing else stays.
            assert_eq!(fs::read_dir(out.path.parent().unwrap()).unwrap().count(), 1);
        }
    }
}

#[test]
fn installs_from_a_directory_of_the_source() {
    let realize = |root: &str, files: &[(&str, &str)]| {
        let dirs = Dirs::new();
        let lock = lock();
        let mut all = vec![
            ("app/ui/package.json", "{}"),
            ("app/ui/pnpm-lock.yaml", &lock),
        ];
        all.extend(files);
        all.sort_unstable();
        let inputs = dirs.source(&all);
        let mut drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
        let mut words = root.split(' ');
        drv["env"]["sourceRoot"] = json!(words.next());
        if let Some(dir) = words.next() {
            drv["env"]["preInstall"] = json!(format!("cd {dir}\n"));
        }
        if let Some(dir) = words.next() {
            let install = drv["env"]["installPhase"].as_str().unwrap();
            let install = install.replace("pnpm install", &format!("cd {dir}\npnpm install"));
            drv["env"]["installPhase"] = json!(install);
        }
        dirs.realize(&drv, &inputs, get).map_err(|e| e.to_string())
    };
    // The hooks can change the directory too.
    for root in [
        "source/app/ui",
        "source/app ui",
        "source app/ui",
        "source app ui",
    ] {
        realize(root, &[("pnpm-lock.yaml", "other")]).unwrap();
    }
    // Only one before the install counts for it.
    for (from, to) in [
        ("\npopd\n", "\ncd app/ui\npopd\n"),
        (
            "\npnpm install",
            "\nif [[ 3 -ge 3 ]]; then\ncd app/ui\nfi\npnpm install",
        ),
        ("\nrunHook postInstall", "\ncd app/ui\nrunHook postInstall"),
        ("runHook preInstall\n", "cd app/ui\nrunHook preInstall\n"),
        ("runHook preInstall\n", "cd app/ui\n"),
    ] {
        let dirs = Dirs::new();
        let lock = lock();
        let inputs = dirs.source(&[
            ("app/ui/package.json", "{}"),
            ("app/ui/pnpm-lock.yaml", &lock),
        ]);
        let mut drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
        let install = drv["env"]["installPhase"].as_str().unwrap();
        assert_eq!(install.matches(from).count(), 1, "{from}");
        drv["env"]["installPhase"] = json!(install.replace(from, to));
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = "installPhase: cd app/ui";
        assert!(error.to_string().contains(reason), "{to}: {error}");
    }
    for (root, files, reason) in [
        ("source", vec![], "pnpm-lock.yaml"),
        ("other/app/ui", vec![], "sourceRoot other/app/ui"),
        ("source/app/web", vec![], "no directory app/web"),
        ("source/app web", vec![], "no directory app/web"),
        ("source/app/ui ..", vec![], "preInstall is unsupported"),
        // pnpm would install the workspace above.
        (
            "source/app/ui",
            vec![("app/pnpm-workspace.yaml", "packages: []\n")],
            "is in another workspace",
        ),
        (
            "source/app/ui",
            vec![("app/ui/.npmrc", "production=true")],
            "production in .npmrc",
        ),
    ] {
        let error = realize(root, &files).unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn accepts_options_that_change_nothing_in_the_store() {
    let with = |filter: &str, setting: &str| {
        let mut drv = deps(&expected(3, 10, ALL), 3, PNPM_10, filter);
        let install = drv["env"]["installPhase"].as_str().unwrap();
        let install = install.replace("pnpm install", &format!("{setting}\npnpm install"));
        drv["env"]["installPhase"] = json!(install);
        let dirs = Dirs::new();
        let inputs = dirs.workspace();
        dirs.realize(&drv, &inputs, get).map_err(|e| e.to_string())
    };
    with(
        "--shamefully-hoist '--network-concurrency=2'",
        "pnpm config set fetch-timeout 300000",
    )
    .unwrap();
    for (flags, setting) in [
        ("--prod", ""),
        ("--shamefully-hoist --prod", ""),
        ("'--network-concurrency=2 --prod'", ""),
        ("", "pnpm config set fetch-timeout $(id)"),
        ("", "pnpm config set registry 1"),
    ] {
        let error = with(flags, setting).unwrap_err();
        assert!(error.contains("installPhase"), "{flags} {setting}: {error}");
    }
}

/// What pnpm 11 and later write before a lockfile, for a project that pins its
/// pnpm.
const ENVIRONMENT: &str = "---
lockfileVersion: '9.0'

importers:

  .:
    configDependencies: {}
    packageManagerDependencies:
      pnpm:
        specifier: 12.0.0
        version: 12.0.0

packages:

  pnpm@12.0.0:
    resolution: {integrity: sha512-AA==}

snapshots:

  pnpm@12.0.0: {}

---
";

#[test]
fn skips_the_document_before_the_lockfile() {
    let realize = |pnpm: &str, lock: &str| {
        // pnpm since 10.27 needs a fixup that removes its links.
        let mut drv = deps(&expected(3, 10, ALL), 3, pnpm, "");
        let fixup = drv["env"]["fixupPhase"].as_str().unwrap();
        let links = "rm -rf $storePath/{v3,v10}/projects\n\nrunHook postFixup";
        drv["env"]["fixupPhase"] = json!(fixup.replace("runHook postFixup", links));
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("package.json", "{}"), ("pnpm-lock.yaml", lock)]);
        let mut requested = BTreeSet::new();
        dirs.realize(&drv, &inputs, |url| {
            requested.insert(url.to_owned());
            get(url)
        })
        .map(|_| requested)
    };
    let new = PNPM_10.replace("10.26.1", "10.33.0");
    let old = PNPM_10.replace("10.26.1", "10.32.1");
    let lock = lock();
    let both = format!("{ENVIRONMENT}{lock}");
    // Nothing of the first document is downloaded, and nothing in it is read.
    let urls = BTreeSet::from([LEFT_URL, RIGHT_URL, TOOL_URL].map(str::to_owned));
    for lock in [&lock, &both, &format!("---\n&a [\n---\n{lock}")] {
        assert_eq!(realize(&new, lock).unwrap(), urls);
    }
    assert_eq!(realize(&old, &lock).unwrap(), urls);
    for (pnpm, lock, reason) in [
        // pnpm before 10.33 takes only one document.
        (&old, both.clone(), "invalid pnpm-lock.yaml: line 1"),
        // Later ones look for no more than two.
        (
            &new,
            format!("{ENVIRONMENT}{both}"),
            "invalid pnpm-lock.yaml: line 1",
        ),
        (&new, format!("{both}---\n"), "invalid pnpm-lock.yaml: line"),
        // No pnpm writes a marker without a first document, or another one.
        (
            &new,
            format!("---\n{lock}"),
            "invalid pnpm-lock.yaml: line 1",
        ),
        (
            &new,
            both.replacen("---", "--- #", 1),
            "invalid pnpm-lock.yaml: line 1",
        ),
        // pnpm 10 does not find these either.
        (
            &new,
            both.replace('\n', "\r\n"),
            "invalid pnpm-lock.yaml: line 1",
        ),
        // The first document alone is no lockfile.
        (&new, ENVIRONMENT.to_owned(), "lockfileVersion"),
    ] {
        let error = realize(pnpm, &lock).unwrap_err().to_string();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn accepts_a_slash_after_the_src_directory() {
    let mut drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
    drv["env"]["src"] = json!(format!("{STORE}{SRC}/"));
    let dirs = Dirs::new();
    dirs.realize(&drv, &dirs.workspace(), get).unwrap();
}

/// The lockfile of a workspace whose root project does not link to another one,
/// but `packages/other` does.
fn unlinked() -> String {
    let link = "      web:
        specifier: workspace:*
        version: link:packages/web
";
    let lock = lock();
    assert!(lock.contains(link));
    let other = format!(
        "  packages/other:\n    dependencies:\n{}\npackages:\n",
        link.replace("link:packages/web", "link:../web")
    );
    lock.replace(link, "").replace("packages:\n", &other)
}

#[test]
fn installs_only_the_filtered_workspaces() {
    type Cases<'a> = &'a [(&'a str, &'a [(&'a str, &'a [Entry])])];
    let filters = |pnpm: &str, settings: [&str; 2], lock: String, cases: Cases| {
        for (filter, packages) in cases {
            // pnpm looks for what `...` adds in the manifest.
            let specifier = match lock.contains("specifier: link:../web") {
                true => "link:../web",
                false => "workspace:*",
            };
            let other = json!({"name": "other", "dependencies": {"@app/web": specifier}});
            let other = other.to_string();
            let dirs = Dirs::new();
            let inputs = dirs.source(&[
                ("package.json", "{\"name\":\"app\"}"),
                ("packages/other/package.json", &other),
                ("packages/web/package.json", "{\"name\":\"@app/web\"}"),
                ("pnpm-lock.yaml", &lock),
                (".npmrc", settings[0]),
                ("pnpm-workspace.yaml", settings[1]),
            ]);
            // The other versions have the empty directories of pnpm 10 too.
            let (version, major) = if pnpm.contains("-pnpm-10.") {
                (3, 10)
            } else if pnpm == PNPM_11 {
                (4, 11)
            } else {
                (2, 9)
            };
            let drv = deps(&expected(version, major, packages), version, pnpm, filter);
            if let Err(error) = dirs.realize(&drv, &inputs, get) {
                panic!("{pnpm} {settings:?} {filter}: {error}");
            }
        }
    };
    // The root project is always part of it.
    filters(
        PNPM_9,
        ["", ""],
        unlinked(),
        &[
            ("--filter=app", &ALL[..2]),
            ("'--filter=.'", &ALL[..2]),
            ("'--filter=@app/web'", ALL),
            ("'--filter=.' '--filter=@app/web'", ALL),
            // pnpm does not follow a link between two other projects.
            ("--filter=other", &ALL[..2]),
            // It does if asked for the dependencies.
            ("--filter=other...", ALL),
            ("'--filter=@app/web...'", ALL),
            ("--filter=app...", &ALL[..2]),
        ],
    );
    // A project can depend on a copy of another one, with its peers.
    let copied = unlinked()
        .replace("link:../web", "file:packages/web(left@1.0.0)")
        .replace(
            "packages:\n\n",
            "packages:\n\n  '@app/web@file:packages/web':\n    resolution: {directory: packages/web, type: directory}\n\n",
        )
        .replace(
            "snapshots:\n\n",
            "snapshots:\n\n  '@app/web@file:packages/web(left@1.0.0)': {}\n\n",
        )
        .replacen("      web:\n", "      '@app/web':\n", 1);
    assert_eq!(copied.matches("file:packages/web").count(), 3);
    filters(
        PNPM_9,
        ["", ""],
        copied,
        &[("--filter=other", &ALL[..2]), ("--filter=other...", ALL)],
    );
    // The copy also leads to what it links to, whatever the filter is.
    let leads = |to: &str| {
        lock()
            .replace("version: link:packages/web", "version: link:elsewhere")
            .replacen(
                "\npackages:\n",
                "\n  packages/other:\n    dependencies:\n      copy:\n        specifier: file:../copy\n        version: file:packages/copy\n\npackages:\n\n  copy@file:packages/copy:\n    resolution: {directory: packages/copy, type: directory}\n",
                1,
            )
            .replacen(
                "snapshots:\n",
                &format!("snapshots:\n\n  copy@file:packages/copy:\n    dependencies:\n      '@app/web': {to}\n"),
                1,
            )
    };
    filters(
        PNPM_9,
        ["", ""],
        leads("link:packages/web"),
        &[("--filter=other", ALL), ("--filter=app", &ALL[..2])],
    );
    filters(
        PNPM_9,
        ["", ""],
        leads("link:../web"),
        &[("--filter=other", &ALL[..2])],
    );
    // A filter does not follow a plain link.
    filters(
        PNPM_9,
        ["", ""],
        unlinked().replace("specifier: workspace:*", "specifier: link:../web"),
        &[("--filter=other...", &ALL[..2])],
    );
    // So is a project it links to.
    filters(
        PNPM_9,
        ["node-linker=isolated", ""],
        lock(),
        &[("--filter=app", ALL), ("'--filter=.'", ALL)],
    );
    // These install the whole workspace.
    let old = PNPM_9.replace("9.15.9", "9.4.0");
    filters(&old, ["", ""], unlinked(), &[("--filter=app", ALL)]);
    let pnpm_10_5 = &PNPM_10.replace("10.26.1", "10.5.2");
    let pnpm_10_6 = &PNPM_10.replace("10.26.1", "10.6.0");
    for (pnpm, settings, packages) in [
        (PNPM_9, ["node-linker = hoisted", ""], ALL),
        (PNPM_10, ["", "nodeLinker: 'hoisted'"], ALL),
        // The workspace's setting comes first where pnpm knows it.
        (
            PNPM_10,
            ["node-linker=hoisted", "nodeLinker: isolated"],
            &ALL[..2],
        ),
        (
            PNPM_10,
            ["node-linker=isolated", "nodeLinker: hoisted"],
            ALL,
        ),
        (
            pnpm_10_6,
            ["node-linker=hoisted", "nodeLinker: isolated"],
            &ALL[..2],
        ),
        (
            pnpm_10_5,
            ["node-linker=hoisted", "nodeLinker: isolated"],
            ALL,
        ),
        (PNPM_9, ["node-linker=hoisted", "nodeLinker: isolated"], ALL),
        // Of the same setting in one file the last does.
        (
            PNPM_9,
            ["node-linker=hoisted\nnode-linker=isolated", ""],
            &ALL[..2],
        ),
        // Comments, quotes and escapes are not part of a value.
        (PNPM_9, ["node-linker=hoisted # all", ""], ALL),
        (PNPM_9, ["node-linker=hoisted;all", ""], ALL),
        (PNPM_9, ["node-linker = 'hoisted'", ""], ALL),
        (PNPM_9, ["node-linker=\"hoisted\" # all", ""], ALL),
        (PNPM_9, ["node-linker='\"\\u0068oisted\"'", ""], ALL),
        // pnpm knows no other spellings, and older ones no settings there.
        (PNPM_9, ["nodeLinker=hoisted", ""], &ALL[..2]),
        (PNPM_9, ["", "nodeLinker: hoisted"], &ALL[..2]),
        (pnpm_10_5, ["", "nodeLinker: hoisted"], &ALL[..2]),
    ] {
        filters(pnpm, settings, unlinked(), &[("--filter=app", packages)]);
    }
    // An excluded project is installed then too.
    for (pnpm, linker, packages) in [
        (PNPM_10, "hoisted", ALL),
        (PNPM_10, "isolated", &ALL[..2]),
        (PNPM_11, "hoisted", ALL),
    ] {
        let setting = format!("nodeLinker: {linker}");
        let cases: Cases = &[("'--filter=!@app/web'", packages)];
        filters(pnpm, ["", &setting], unlinked(), cases);
    }
}

#[test]
fn filters_find_projects_that_the_lockfile_does_not_link() {
    for (specifier, settings, packages) in [
        ("workspace:*", "", ALL),
        ("^1.0.0", "link-workspace-packages=true", ALL),
        ("^1.0.0", "link-workspace-packages = deep", ALL),
        ("^1.0.0", "link-workspace-packages=false", &ALL[..2]),
        ("^1.0.0", "", &ALL[..2]),
        // Only this spelling is a setting there.
        ("^1.0.0", "linkWorkspacePackages=true", &ALL[..2]),
    ] {
        let other = json!({"name": "other", "peerDependencies": {"@app/web": specifier}});
        let dirs = Dirs::new();
        let inputs = dirs.source(&[
            (".npmrc", settings),
            ("package.json", "{\"name\":\"app\"}"),
            ("packages/other/package.json", &other.to_string()),
            (
                "packages/web/package.json",
                "{\"name\":\"@app/web\",\"version\":\"1.0.0\"}",
            ),
            (
                "pnpm-lock.yaml",
                &lock()
                    .replace("version: link:packages/web", "version: link:elsewhere")
                    .replace("\npackages:\n", "\n  packages/other: {}\n\npackages:\n"),
            ),
        ]);
        let drv = deps(&expected(2, 9, packages), 2, PNPM_9, "--filter=other...");
        if let Err(error) = dirs.realize(&drv, &inputs, get) {
            panic!("{specifier} {settings}: {error}");
        }
    }
}

#[test]
fn stores_packages_with_the_same_tarball() {
    // The IDs differ, but not the bytes.
    let twin = |lock: String| {
        let tool = "  tool@3.0.0:\n";
        let (_, resolution) = lock.split_once(tool).unwrap();
        let resolution = resolution.split("\n\n").next().unwrap();
        let twin = format!("  tool@3.0.0+twin:\n{resolution}\n\n{tool}");
        lock.replacen(tool, &twin, 1)
            .replace("  tool@3.0.0: {}", "  tool@3.0.0+twin: {}\n\n  tool@3.0.0: {}")
            .replace(
                "    devDependencies:\n",
                "    devDependencies:\n      twin:\n        specifier: npm:tool@3.0.0+twin\n        version: tool@3.0.0+twin\n",
            )
    };
    // pnpm 9 has one index for both, pnpm 10 one for each.
    let mut both = ALL.to_vec();
    both.push(("tool@3.0.0+twin", TOOL));
    for (version, pnpm, major) in [(2, PNPM_9, 9), (3, PNPM_10, 10)] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[
            ("package.json", "{\"name\":\"app\"}"),
            ("pnpm-lock.yaml", &twin(lock())),
        ]);
        let drv = deps(&expected(version, major, &both), version, pnpm, "");
        dirs.realize(&drv, &inputs, get).unwrap();
    }
}

#[test]
fn accepts_the_default_registry_and_date() {
    for (version, key, value) in [
        (3, "NIX_NPM_REGISTRY", ""),
        (3, "NIX_NPM_REGISTRY", "https://registry.npmjs.org"),
        (3, "SOURCE_DATE_EPOCH", "315532800"),
        // Only the archive has a date.
        (2, "SOURCE_DATE_EPOCH", "1"),
    ] {
        let (pnpm, major) = if version > 2 {
            (PNPM_10, 10)
        } else {
            (PNPM_9, 9)
        };
        let mut drv = deps(&expected(version, major, ALL), version, pnpm, "");
        drv["env"][key] = json!(value);
        for drv in [drv.clone(), structured(drv)] {
            let dirs = Dirs::new();
            let inputs = dirs.workspace();
            dirs.realize(&drv, &inputs, get).unwrap();
        }
    }
}

#[test]
fn rejects_wrong_tarballs_and_outputs() {
    let dirs = Dirs::new();
    let inputs = dirs.workspace();
    let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
    let error = dirs
        .realize(&drv, &inputs, |_| Ok(Cursor::new(b"tampered".to_vec())))
        .unwrap_err();
    assert!(error.to_string().contains("integrity mismatch"), "{error}");
    // Every tarball matches the lockfile, but the output is pinned to another
    // store.
    let drv = deps(&expected(3, 10, &ALL[1..]), 3, PNPM_10, "");
    let error = dirs.realize(&drv, &inputs, get).unwrap_err();
    assert!(matches!(error, BuildError::Fixed { .. }));
    assert!(error.to_string().contains("hash mismatch"), "{error}");
}

#[test]
fn fails_closed_on_unsupported_derivations() {
    let dirs = Dirs::new();
    let inputs = dirs.workspace();
    let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
    let phase = |key: &str| drv["env"][key].as_str().unwrap().to_owned();
    for (key, value, reason) in [
        (
            "postPatch",
            "cp ${./lock} pnpm-lock.yaml".into(),
            "postPatch is unsupported",
        ),
        (
            "sourceRoot",
            "source/../web".into(),
            "fetchPnpmDeps sourceRoot source/../web",
        ),
        ("dontUnpack", "1".into(), "dontUnpack is unsupported"),
        ("dontBuild", String::new(), "requires dontBuild"),
        ("fetcherVersion", "6".into(), "fetcherVersion 6"),
        (
            "nativeBuildInputs",
            PNPM_10.replace("10.26.1", "12.0.0"),
            "fetchPnpmDeps with pnpm 12.0.0",
        ),
        (
            // It links the store to the projects, which nothing here removes.
            "nativeBuildInputs",
            PNPM_10.replace("10.26.1", "10.27.0"),
            "keeps links to its projects",
        ),
        (
            "installPhase",
            phase("installPhase") + "touch $out/extra\n",
            "installPhase: touch $out/extra",
        ),
        (
            "installPhase",
            phase("installPhase").replace("    --force \\", "    '--filter=./packages/**' \\"),
            "workspace filter",
        ),
        (
            "fixupPhase",
            phase("fixupPhase").replace("chmod 555", "chmod 755"),
            "fetchPnpmDeps fixupPhase",
        ),
        (
            "src",
            "/nix/store/99999999999999999999999999999999-other".into(),
            "requires src",
        ),
        (
            "NIX_NPM_REGISTRY",
            "https://npm.example.invalid/".into(),
            "with the registry https://npm.example.invalid/",
        ),
        (
            "npm_config_node_linker",
            "hoisted".into(),
            "npm_config_node_linker is unsupported",
        ),
        ("SOURCE_DATE_EPOCH", "1".into(), "with SOURCE_DATE_EPOCH 1"),
        ("NODE_ENV", "production".into(), "with NODE_ENV production"),
    ] {
        let mut drv = drv.clone();
        drv["env"][key] = json!(value);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{key}: {error}"
        );
    }
}

#[test]
fn refuses_databases_of_pnpm_11_without_a_known_text() {
    let dirs = Dirs::new();
    let inputs = dirs.workspace();
    let files = expected(4, 11, ALL);
    let raw = "is not reproducible";
    let edit = |version, key: &str, from: &str, to: &str| {
        let mut drv = deps(&files, version, PNPM_11, "");
        let value = drv["env"][key].as_str().unwrap();
        assert!(value.contains(from), "{from}");
        drv["env"][key] = json!(value.replace(from, to));
        drv
    };
    let sqlite = |name: &str| edit(4, "nativeBuildInputs", "sqlite-3.53.3-bin", name);
    let sed = "sed -i \"s/,x'/,X'/g\" \"$storePath/v11/index.db.sql\"";
    for (drv, reason) in [
        // Without a dump the store has the database itself.
        (deps(&files, 3, PNPM_11, ""), raw),
        (
            edit(
                4,
                "fixupPhase",
                "pnpm-fixup-state-db \"$storePath/v11\";",
                "",
            ),
            raw,
        ),
        (
            edit(4, "fixupPhase", "rm \"$storePath/v11/index.db\"", ""),
            raw,
        ),
        // SQLite since 3.53 spells blobs with a lowercase x.
        (
            edit(4, "fixupPhase", sed, ""),
            "a dump by sqlite 3.53.3-bin",
        ),
        (
            edit(4, "nativeBuildInputs", SQLITE, ""),
            "a dump by sqlite of an unknown version",
        ),
        (sqlite("sqlite-3"), "a dump by sqlite 3"),
        (sqlite("sqlite-abc"), "a dump by sqlite abc"),
        (sqlite("sqlite-2.8.17"), "a dump by sqlite 2.8.17"),
        (sqlite("sqlite-3.x.1"), "a dump by sqlite 3.x.1"),
        (sqlite("sqlite-3.49.2"), "a dump by sqlite 3.49.2"),
        (sqlite("sqlite-4.60.0"), "a dump by sqlite 4.60.0"),
        (
            edit(
                4,
                "fixupPhase",
                "rm -rf $storePath/{v3,v10,v11}/projects",
                "",
            ),
            "keeps links to its projects",
        ),
        (
            edit(4, "nativeBuildInputs", "11.27.0", "11.28.0"),
            "fetchPnpmDeps with pnpm 11.28.0",
        ),
        (
            edit(4, "nativeBuildInputs", "11.27.0", "11.0.0-rc.1"),
            "fetchPnpmDeps with pnpm 11.0.0-rc.1",
        ),
    ] {
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{reason}: {error}"
        );
    }
    // Older versions of SQLite have no other spelling to undo, but those before
    // 3.50 also have no `unistr`.
    for removed in ["", sed] {
        let with = |version: &str| {
            let mut drv = edit(4, "fixupPhase", removed, "");
            let tools = drv["env"]["nativeBuildInputs"].as_str().unwrap();
            drv["env"]["nativeBuildInputs"] = json!(tools.replace("3.53.3", version));
            drv
        };
        for version in ["3.50.0", "3.51.2"] {
            let dirs = Dirs::new();
            let inputs = dirs.workspace();
            dirs.realize(&with(version), &inputs, get).unwrap();
        }
        let drv = with("3.49.2");
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = "a dump by sqlite 3.49.2-bin";
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{error}"
        );
    }
}

#[test]
fn reads_the_lockfile_and_settings_of_pnpm_11() {
    let own = "---
lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      settings:
        specifier: 1.0.0
        version: 1.0.0
    packageManagerDependencies:
      pnpm:
        specifier: 11.27.0
        version: 11.27.0

packages:

  pnpm@11.27.0:
    resolution: {integrity: sha512-AAAA}

---
"
    .to_owned();
    let twice = lock().replace(
        &sha1(&tarball(TOOL)),
        &format!("{0} {0}", sha1(&tarball(TOOL))),
    );
    for (lock, npmrc, workspace, reason) in [
        (lock(), "", "", None),
        // The document before the last one is for pnpm itself, which does not
        // install from it: nixpkgs sets `pm_on_fail=ignore`, and settings with
        // `configDependencies` are refused.
        (format!("{own}{}", lock()), "", "", None),
        (
            format!("\u{feff}{own}{}", lock()).replace('\n', "\r\n"),
            "",
            "",
            None,
        ),
        (format!("{own}{own}{}", lock()), "", "", Some("line 1")),
        // Only pnpm-workspace.yaml has settings.
        (lock(), "node-linker=hoisted", "", None),
        (lock(), "", "nodeLinker: hoisted\n", None),
        (format!("---\n{}", lock()), "", "", Some("line 1")),
        (
            twice,
            "",
            "",
            Some("an integrity of tool@3.0.0 that is not one hash"),
        ),
        (
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n".into(),
            "",
            "",
            Some("without packages is unsupported"),
        ),
        (
            lock(),
            "",
            "pnprServer: https://pnpr.example.invalid\n",
            Some("pnprServer in pnpm-workspace.yaml"),
        ),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[
            (".npmrc", npmrc),
            ("package.json", "{\"name\":\"app\"}"),
            ("packages/web/package.json", "{\"name\":\"@app/web\"}"),
            ("pnpm-lock.yaml", &lock),
            (
                "pnpm-workspace.yaml",
                &format!("packages:\n  - packages/*\n{workspace}"),
            ),
        ]);
        let drv = deps(&expected(4, 11, ALL), 4, PNPM_11, "");
        match reason {
            None => {
                dirs.realize(&drv, &inputs, get).unwrap();
            }
            Some(reason) => {
                let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
                assert!(error.to_string().contains(reason), "{reason}: {error}");
            }
        }
    }
}

#[test]
fn installs_the_projects_that_pnpm_12_does() {
    // Here the root project does not lead to the one it links to, which has the
    // last package.
    let root_only = |files: &mut Files| {
        let dump = &mut files.get_mut("v11/index.db.sql").unwrap().0;
        let mut text = String::from_utf8(std::mem::take(dump)).unwrap();
        let start = text
            .find(&format!(
                "INSERT INTO package_index VALUES(unistr('{}",
                sha1(&tarball(TOOL))
            ))
            .unwrap();
        let end = start + text[start..].find('\n').unwrap() + 1;
        text.replace_range(start..end, "");
        *dump = text.replace("'3 1'", "'2 1'").into();
        for (_, contents, mode) in TOOL {
            let hex = hex::encode(Sha512::digest(contents));
            let suffix = if mode & 0o111 != 0 { "-exec" } else { "" };
            files.remove(&format!("v11/files/{}/{}{suffix}", &hex[..2], &hex[2..]));
        }
        let hex = hex::encode(Sha512::digest(PLACEHOLDER));
        files.remove(&format!("v11/files/{}/{}", &hex[..2], &hex[2..]));
    };
    for (filter, settings, all) in [
        ("", "", true),
        ("--filter=app", "", false),
        ("--filter=app...", "", true),
        ("--filter=@app/web", "", true),
        ("'--filter=!@app/web'", "", false),
        ("'--filter=!app'", "", true),
        // This one does not install the whole workspace any more.
        ("--filter=app", "nodeLinker: hoisted\n", false),
        ("", "recursiveInstall: true\n", true),
        ("", "recursiveInstall: false\n", true),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[
            (
                "package.json",
                "{\"name\":\"app\",\"dependencies\":{\"@app/web\":\"workspace:*\"}}",
            ),
            ("packages/web/package.json", "{\"name\":\"@app/web\"}"),
            ("pnpm-lock.yaml", &lock()),
            (
                "pnpm-workspace.yaml",
                &format!("packages:\n  - packages/*\n{settings}"),
            ),
        ]);
        let mut store = store_db(12, "tool@3.0.0");
        if !all {
            root_only(&mut store);
        }
        let drv = deps(&finished(4, 12, store), 4, PNPM_12, filter);
        if let Err(error) = dirs.realize(&drv, &inputs, get) {
            panic!("{filter} {settings}: {error}");
        }
    }
}

#[test]
fn refuses_what_is_not_known_of_pnpm_12() {
    let files = expected(4, 12, ALL);
    let drv = |key: &str, from: &str, to: &str| {
        let mut drv = deps(&files, 4, PNPM_12, "");
        let value = drv["env"][key].as_str().unwrap();
        assert!(value.contains(from), "{from}");
        drv["env"][key] = json!(value.replace(from, to));
        drv
    };
    let version = |version: &str| drv("nativeBuildInputs", "12.9.0", version);
    let filter = |filter: &str| deps(&files, 4, PNPM_12, filter);
    let platforms = "export pnpm_config_force_ignores_platform=true";
    for (drv, lock, reason) in [
        (version("12.3.4"), lock(), "with pnpm 12.3.4"),
        (version("12.10.0"), lock(), "with pnpm 12.10.0"),
        (version("12.9.0-rc.1"), lock(), "with pnpm 12.9.0-rc.1"),
        (
            drv("installPhase", platforms, ""),
            lock(),
            "without packages for other platforms",
        ),
        (deps(&files, 3, PNPM_12, ""), lock(), "is not reproducible"),
        (
            filter("--filter=app '--filter=!@app/web'"),
            lock(),
            "with names and exclusions",
        ),
        (
            filter("'--filter=!nothing'"),
            lock(),
            "workspace nothing is not in the lockfile",
        ),
        // One marker starts a document for pnpm itself, with no lockfile after it.
        (filter(""), format!("---\n{}", lock()), "lockfileVersion"),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[
            ("package.json", "{\"name\":\"app\"}"),
            ("packages/web/package.json", "{\"name\":\"@app/web\"}"),
            ("pnpm-lock.yaml", &lock),
        ]);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

/// The lockfile when the project gets `tool` from `url`.
fn lock_with_url(url: &str) -> String {
    lock()
        .replace("version: tool@3.0.0", &format!("version: tool@{url}"))
        .replace("  tool@3.0.0:", &format!("  tool@{url}:"))
        .replace(TOOL_URL, url)
}

/// The lockfile when the project also gets it by the name `second`, with peers.
fn lock_with_two_names(url: &str) -> String {
    let sha1 = sha1(&tarball(TOOL));
    let peer = "(@scope/right@2.0.0-rc.1)";
    let alias = "      alias:\n";
    let second =
        format!("      second:\n        specifier: {url}\n        version: {url}{peer}\n{alias}");
    let package =
        format!("\n  second@{url}:\n    resolution: {{integrity: {sha1}, tarball: {url}}}\n");
    lock_with_url(url).replace(alias, &second).replace(
        "\nsnapshots:\n",
        &format!("{package}\nsnapshots:\n\n  second@{url}{peer}: {{}}\n"),
    )
}

#[test]
fn stores_a_tarball_from_no_registry_once() {
    for name in ["tool.tgz", "x(1)/a.tgz", "a(b).tgz", "a.tgz(c)"] {
        let url = format!("https://mirror.example.invalid/{name}");
        let by_url: Vec<_> = [&ALL[..2], &[(url.as_str(), TOOL)]].concat();
        let drv = deps(&expected(4, 11, &by_url), 4, PNPM_11, "");
        let dirs = Dirs::new();
        let lock = lock_with_two_names(&url);
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock)]);
        let get = |from: &str| get(if from == url { TOOL_URL } else { from });
        dirs.realize(&drv, &inputs, get).unwrap();

        let second = |sha1| format!("second@{url}:\n    resolution: {{integrity: {sha1}");
        let pinned = second(sha1(&tarball(TOOL)));
        assert!(lock.contains(&pinned));
        let lock = lock.replace(&pinned, &second(sha1(b"other")));
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock)]);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains("has two integrities"), "{error}");
    }
}

#[test]
fn stores_tarballs_from_no_registry_with_pnpm_11() {
    let by_url: Vec<_> = [&ALL[..2], &[(TOOL_URL, TOOL)]].concat();
    let drv = deps(&expected(4, 11, &by_url), 4, PNPM_11, "");
    let dirs = Dirs::new();
    let lock = lock_with_url(TOOL_URL);
    let inputs = dirs.source(&[("pnpm-lock.yaml", &lock)]);
    dirs.realize(&drv, &inputs, get).unwrap();

    let other = lock.replace(
        &format!("tarball: {TOOL_URL}"),
        "tarball: https://other.example.invalid/tool.tgz",
    );
    let git = "https://codeload.github.com/owner/tool/tar.gz/0123";
    let named = |url| self::lock().replace(TOOL_URL, url);
    for (lock, pnpm, reason) in [
        (lock.clone(), PNPM_10, "from no registry"),
        (other, PNPM_11, "has another URL for tool@https://mirror"),
        (lock_with_url(git), PNPM_11, "from no registry"),
        // pnpm looks at the URL, not at how the package is named.
        (named(git), PNPM_11, "tarball of a Git host for tool@3.0.0"),
        (named(git), PNPM_10, "tarball of a Git host for tool@3.0.0"),
        (
            named("https://gitlab.com/api/v4/tool.tgz"),
            PNPM_11,
            "tarball of a Git host for tool@3.0.0",
        ),
        (
            named("https://bitbucket.org/owner/tool/get/0123.tgz"),
            PNPM_11,
            "tarball of a Git host for tool@3.0.0",
        ),
        (
            named("https://gitlab.com:8443/api/v4/tool.tgz"),
            PNPM_11,
            "tarball of a Git host for tool@3.0.0",
        ),
        (
            named("https://codeload.github.com./owner/tool/tar.gz/0123"),
            PNPM_11,
            "tarball of a Git host for tool@3.0.0",
        ),
        (
            lock_with_url("https://mirror.example.invalid/it's.tgz"),
            PNPM_11,
            "from no registry",
        ),
        (
            lock_with_url("http://mirror.example.invalid/tool.tgz"),
            PNPM_11,
            "from no registry",
        ),
        (
            lock.replace(&format!(", tarball: {TOOL_URL}"), ""),
            PNPM_11,
            "no tarball",
        ),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock)]);
        let version = if pnpm == PNPM_11 { 4 } else { 3 };
        let major = if pnpm == PNPM_11 { 11 } else { 10 };
        let drv = deps(&expected(version, major, ALL), version, pnpm, "");
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn packs_the_archive_of_a_git_repository_again() {
    let url = "https://codeload.github.com/owner/tool/tar.gz/0123";
    let get = |from: &str| get(if from == url { TOOL_URL } else { from });
    let lock = lock_with_url(url);
    let sha1 = sha1(&tarball(TOOL));
    let pinned = format!("integrity: {sha1}, tarball: {url}");
    assert!(lock.contains(&pinned));
    let lock = lock.replace(&pinned, &format!("gitHosted: true, {pinned}"));
    let older = PNPM_11.replace("11.27.0", "11.24.0");
    for (pnpm, tool) in [(11, PNPM_11), (11, &older), (12, PNPM_12)] {
        let mut files = store_db(pnpm, url);
        let (dump, _) = files.get_mut("v11/index.db.sql").unwrap();
        let mut text = String::from_utf8(dump.clone()).unwrap();
        let start = text
            .find(&format!("INSERT INTO package_index VALUES(unistr('{sha1}"))
            .unwrap();
        let end = start + text[start..].find('\n').unwrap() + 1;
        let row = text[start..end].to_owned();
        let index = row.split_once("X'").unwrap().1.trim_end_matches("');\n");
        let field = |name: &str| hex::encode(self::text(name));
        let index = if tool == older {
            text.replace_range(start..end, "");
            index.to_owned()
        } else if pnpm == 11 {
            // The index of the tarball, with another field at the end.
            text.replace_range(start..end, "");
            let last = field("files");
            format!("{index}c2")
                .replacen("d4724094", "d4724095", 1)
                .replacen(&last, &(last.clone() + &field("requiresPrepare")), 1)
        } else {
            // One more for the files as unpacked and packed again.
            text = text.replace("'3 1'", "'4 1'");
            let build = field("requiresBuild");
            let algo = field("files") + &field("sha512");
            assert!(index.contains(&format!("{algo}c3")));
            index
                .replacen("d4724093", "d4724094", 1)
                .replacen(&build, &(build.clone() + &field("requiresPrepare")), 1)
                .replacen(&format!("{algo}c3"), &format!("{algo}c2c2"), 1)
                .replace("cd0180", "cd01a4")
        };
        let key = format!("{url}\\u0009not-built");
        let row = format!("INSERT INTO package_index VALUES(unistr('{key}'),X'{index}');\n");
        let first = text.find("INSERT INTO package_index").unwrap();
        text.insert_str(first, &row);
        *dump = text.into();
        let drv = deps(&finished(4, pnpm, files), 4, tool, "");
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock)]);
        dirs.realize(&drv, &inputs, get).unwrap();
    }
    // Nothing would tell which archive it was.
    let unpinned = lock.replace(&format!("integrity: {sha1}, "), "");
    let path = "#path:/a";
    let below = lock.replace(url, &format!("{url}{path}")).replace(
        &format!("tarball: {url}{path}"),
        &format!("path: /a, tarball: {url}"),
    );
    let without_paths = PNPM_11.replace("11.27.0", "11.6.0");
    for (lock, pnpm, version, reason) in [
        (&lock, PNPM_10, 3, "from no registry"),
        (&unpinned, PNPM_11, 4, "no integrity"),
        (&unpinned, PNPM_12, 4, "no integrity"),
        (&below, &without_paths, 4, "unsupported before pnpm 11.7"),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", lock)]);
        let drv = deps(&expected(3, 10, ALL), version, pnpm, "");
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn fails_closed_on_unsupported_sources() {
    let lock = lock();
    let right = "'@scope/right@2.0.0-rc.1':\n    resolution: {";
    let from_git = format!("{right}type: git, ");
    let project = |name: &str| {
        (
            "packages/web/package.json",
            format!("{{\"name\":\"{name}\"}}"),
        )
    };
    for (files, filter, reason) in [
        (
            vec![("package.json", "{}".to_owned())],
            "",
            "pnpm-lock.yaml",
        ),
        (
            vec![("pnpm-lock.yaml", lock.replace("'9.0'", "'6.0'"))],
            "",
            "lockfileVersion other than 9.0",
        ),
        (
            vec![("pnpm-lock.yaml", lock.replace(right, &from_git))],
            "",
            "with type",
        ),
        (
            vec![(
                "pnpm-lock.yaml",
                lock.replace("https://mirror", "http://mirror"),
            )],
            "",
            "unsupported URL for tool@3.0.0",
        ),
        (
            vec![("pnpm-lock.yaml", lock.replace("integrity: sha1-", "x: "))],
            "",
            "tool@3.0.0",
        ),
        (
            vec![
                ("pnpm-lock.yaml", lock.clone()),
                (
                    "pnpm-workspace.yaml",
                    "configDependencies:\n  a: 1\n".into(),
                ),
            ],
            "",
            "configDependencies in pnpm-workspace.yaml",
        ),
        (
            vec![
                (
                    "package.json",
                    "{\"pnpm\":{\"configDependencies\":{\"a\":\"1\"}}}".into(),
                ),
                ("pnpm-lock.yaml", lock.clone()),
            ],
            "",
            "configDependencies in package.json",
        ),
        (
            vec![
                (".npmrc", "@x:registry=https://npm.example.invalid/".into()),
                ("pnpm-lock.yaml", lock.clone()),
            ],
            "",
            "@x:registry in .npmrc",
        ),
        (
            vec![
                (".npmrc", "production=true".into()),
                ("pnpm-lock.yaml", lock.clone()),
            ],
            "",
            "production in .npmrc",
        ),
        (
            vec![
                ("package.json", "{\"name\":\"app\"}".into()),
                project("@app/web"),
                ("pnpm-lock.yaml", lock.clone()),
            ],
            "'--filter=web'",
            "workspace web is not in the lockfile",
        ),
    ] {
        let dirs = Dirs::new();
        let files: Vec<_> = files.iter().map(|(p, text)| (*p, text.as_str())).collect();
        let inputs = dirs.source(&files);
        let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, filter);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn refuses_every_spelling_of_a_setting_that_picks_packages() {
    for (npmrc, key) in [
        ("omit=dev", "omit"),
        ("omit[]=dev", "omit[]"),
        ("omit[] = dev", "omit[]"),
        ("\"omit[]\"=dev", "omit[]"),
        ("include[]=dev", "include[]"),
        ("only[]=prod", "only[]"),
        ("dev[]=false", "dev[]"),
        ("node-linker[]=isolated", "node-linker[]"),
        ("registry[]=https://registry.npmjs.org/", "registry[]"),
        // Without a value it is true.
        ("production", "production"),
        // Every space around a key goes, also one that is not ASCII.
        ("\u{a0}production\u{a0}=true", "production"),
        ("\u{a0}\"production\"\u{a0}=\u{a0}true", "production"),
        ("a=b\rproduction=true", "production"),
        ("recursive-install=false", "recursive-install"),
        (
            "shared-workspace-lockfile=false",
            "shared-workspace-lockfile",
        ),
        ("package-lock=false", "package-lock"),
        ("lockfile=false", "lockfile"),
        ("lockfile-dir=packages", "lockfile-dir"),
        ("store-dir=/tmp/store", "store-dir"),
        // A comment ends a value, and quotes do not change it.
        ("recursive-install=false # c", "recursive-install"),
        ("production=true;c", "production"),
        ("production='true'", "production"),
        ("production=\"\\u0074rue\"", "production"),
        ("production=\"true\" # c", "production"),
        ("dev=fal\\se", "dev"),
        ("dev='", "dev"),
        ("node-linker=''hoisted''", "node-linker"),
        ("node-linker='hoisted' # c", "node-linker"),
        ("registry=https://npm.example.invalid/ # c", "registry"),
        ("filter=web", "filter"),
        ("ignore-workspace", "ignore-workspace"),
        ("ignore-workspace=true", "ignore-workspace"),
        ("git-branch-lockfile=true", "git-branch-lockfile"),
        ("use-git-branch-lockfile=true", "use-git-branch-lockfile"),
        (
            "enable-global-virtual-store=true",
            "enable-global-virtual-store",
        ),
        ("filter-prod=web", "filter-prod"),
        ("lockfile-only", "lockfile-only"),
        ("offline=true", "offline"),
        ("${KEY}=dev", "${KEY}"),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock()), (".npmrc", npmrc)]);
        let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = format!("{key} in .npmrc is unsupported");
        assert!(error.to_string().contains(&reason), "{npmrc}: {error}");
    }
    // Others may be lists or have no value, and these change nothing.
    let npmrc = "# omit\npublic-hoist-pattern[]=*types*\nshamefully-hoist\n\
        //${HOST}/:_password=x\nlockfile = \"true\"\n\
        recursive-install=true # keep the default\nignore-workspace=false\n\
        registry=https://registry.npmjs.org/ ; the default\n\
        production=false\n";
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("pnpm-lock.yaml", &lock()), (".npmrc", npmrc)]);
    let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
    dirs.realize(&drv, &inputs, get).unwrap();
}

#[test]
fn refuses_files_that_could_hide_a_setting() {
    for (file, text, reason) in [
        // The keys of the first level may be indented, or in a flow mapping.
        (
            "pnpm-workspace.yaml",
            "  packages:\n    - a\n  dev: true\n",
            "line 1 in",
        ),
        (
            "pnpm-workspace.yaml",
            "# x\n{packages: [a], dev: true}\n",
            "line 2 in",
        ),
        ("pnpm-workspace.yaml", "--- {dev: true}\n", "line 1 in"),
        ("pnpm-workspace.yaml", "a: 1\n---\ndev: true\n", "line 2 in"),
        ("pnpm-workspace.yaml", "\u{feff}dev: true\n", "line 1 in"),
        ("pnpm-workspace.yaml", "\"d\\x65v\": true\n", "line 1 in"),
        ("pnpm-workspace.yaml", "? dev\n: true\n", "line 1 in"),
        (
            "pnpm-workspace.yaml",
            "a: &a {dev: true}\n<<: *a\n",
            "line 2 in",
        ),
        ("pnpm-workspace.yaml", "!!str dev: true\n", "line 1 in"),
        ("pnpm-workspace.yaml", "a: 1\rdev: true\n", "dev in"),
        ("pnpm-workspace.yaml", "dev :\n  true\n", "dev in"),
        // Text is not a boolean.
        ("pnpm-workspace.yaml", "dev: 'false'\n", "dev in"),
        (
            "pnpm-workspace.yaml",
            "ignoreWorkspace: true\n",
            "ignoreWorkspace in",
        ),
        (
            "pnpm-workspace.yaml",
            "gitBranchLockfile: true\n",
            "gitBranchLockfile in",
        ),
        (
            "pnpm-workspace.yaml",
            "recursiveInstall: false\n",
            "recursiveInstall in",
        ),
        // Keys after a section are in it.
        (".npmrc", "a=b\n[section]\nregistry=x\n", "line 2 in"),
        (".npmrc", "\"d\\u0065v\"=true\n", "line 1 in"),
        (".npmrc", "dev;x=true\n", "line 1 in"),
        (".npmrc", "'\"dev\"'=true\n", "line 1 in"),
        (".npmrc", "\"\u{a0}dev\"=true\n", "line 1 in"),
        (".npmrc", "\u{feff}dev=true\n", "line 1 in"),
        (
            ".pnpmfile.cjs",
            "module.exports = { hooks: { updateConfig: (c) => c } }\n",
            "updateConfig in",
        ),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("pnpm-lock.yaml", &lock()), (file, text)]);
        let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = format!("{reason} {file} is unsupported");
        assert!(error.to_string().contains(&reason), "{text:?}: {error}");
    }
    // The styles that projects have.
    let workspace = "---\n# Projects\npackages:\n- web\n  # more\n  - 'lib/*'\n\n\
        \"catalog\" :\n  dev: true\nonlyBuiltDependencies: [\n  esbuild,\n]\n\
        dev: false # all\nnodeLinker: 'isolated'\n";
    let dirs = Dirs::new();
    let inputs = dirs.source(&[
        ("pnpm-lock.yaml", &lock()),
        ("pnpm-workspace.yaml", workspace),
    ]);
    let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
    dirs.realize(&drv, &inputs, get).unwrap();
}

#[test]
fn a_wrong_store_names_the_pnpmfile_that_did_not_run() {
    let hook = "module.exports = { hooks: { ['update' + 'Config']: (c) => c } }\n";
    for file in [None, Some(".pnpmfile.cjs"), Some(".pnpmfile.mjs")] {
        let dirs = Dirs::new();
        let lock = lock();
        let mut files = vec![("pnpm-lock.yaml", lock.as_str())];
        files.extend(file.map(|file| (file, hook)));
        let inputs = dirs.source(&files);
        // The hook does not matter for the store that is pinned.
        let drv = deps(&expected(3, 10, ALL), 3, PNPM_10, "");
        dirs.realize(&drv, &inputs, get).unwrap();

        let dirs = Dirs::new();
        let inputs = dirs.source(&files);
        let drv = deps(&expected(3, 10, &ALL[..2]), 3, PNPM_10, "");
        let error = dirs.realize(&drv, &inputs, get).unwrap_err().to_string();
        assert!(error.contains("hash mismatch"), "{error}");
        match file {
            Some(file) => assert!(
                error.ends_with(&format!("; {file} in src did not run")),
                "{error}"
            ),
            None => assert!(!error.contains("did not run"), "{error}"),
        }
    }
}

#[test]
fn nested_env_replaces_a_structured_attribute() {
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("pnpm-lock.yaml", &lock())]);
    let mut drv = structured(deps(&expected(3, 10, ALL), 3, PNPM_10, ""));
    drv["structuredAttrs"]["NODE_ENV"] = json!("");
    drv["structuredAttrs"]["env"] = json!({ "NODE_ENV": "production" });
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    assert!(
        error.to_string().contains("with NODE_ENV production"),
        "{error}"
    );
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_package() {
    let files = expected(3, 10, ALL);
    let good = deps(&files, 3, PNPM_10, "");
    for url in secrets::urls("npm.example.invalid/tool.tgz") {
        for lock in [
            lock().replace(TOOL_URL, &format!("'{url}'")),
            lock().replace("tool@3.0.0", &format!("tool@{url}")),
            lock()
                .replace(TOOL_URL, &format!("'{url}'"))
                .replace("tool@3.0.0", &format!("tool@{url}")),
        ] {
            let dirs = Dirs::new();
            let inputs = dirs.source(&[("pnpm-lock.yaml", lock.as_str())]);
            let error = dirs.realize(&good, &inputs, secrets::refuse).unwrap_err();
            secrets::check(&error, &url);
        }
        let mut drv = good.clone();
        drv["env"]["NIX_NPM_REGISTRY"] = json!(url);
        let dirs = Dirs::new();
        let error = dirs
            .realize(&drv, &dirs.workspace(), secrets::refuse)
            .unwrap_err();
        // The host of a malformed URL is not certain.
        let text = error.to_string();
        let malformed = ["https://user:***/***", "https://***"];
        assert!(
            text.contains("npm.example.invalid") || malformed.iter().any(|end| text.ends_with(end)),
            "{error}"
        );
        secrets::check(&error, &url);
    }
}
