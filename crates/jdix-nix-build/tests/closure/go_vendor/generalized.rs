use super::*;
use flate2::{Compression, write::ZlibEncoder};
use jdix_nix_build::{
    FetchLocation, FetchPin, GoVendorInput, Installable, LocalBuildReceipt, PlanOptions,
    PublicGoProxy, ShallowGitCache, ShallowGitPolicy,
};
use jdix_store::source::nar_from_files;
use serde_json::json;
use sha1::Sha1;
use std::cell::RefCell;
use std::io::{Read, Write};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const GOMOD2NIX_MODULE: &str = "github.com/Example/Lib";
const GOMOD2NIX_VERSION: &str = "v1.2.3";
const GOMOD2NIX_URL: &str = "https://proxy.golang.org/github.com/!example/!lib/@v/v1.2.3.zip";
const GOMOD2NIX_FETCH: &str = "q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh";
const GOMOD2NIX_WRAPPER: &str = "44444444444444444444444444444444-source-stdenv.sh";

fn sum_for(module: &str, version: &str) -> String {
    let mod_text = format!("module {module}\n");
    let digest = hex::encode(Sha256::digest(mod_text.as_bytes()));
    let pin = BASE64_STANDARD.encode(Sha256::digest(format!("{digest}  go.mod\n")));
    format!("{module} {version}/go.mod h1:{pin}\n")
}

fn gomod2nix_zip(name: &str, data: &[u8]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o755);
    zip.start_file(
        format!("{GOMOD2NIX_MODULE}@{GOMOD2NIX_VERSION}/{name}"),
        options,
    )
    .unwrap();
    zip.write_all(data).unwrap();
    zip.finish().unwrap().into_inner()
}

struct DevShellVendorFixture {
    root: LocalFlake,
    shell: FlakeClosure,
    package: FlakeClosure,
    go: String,
    version_vendor_drv: String,
    tool_vendor_drv: String,
    version_vendor_nar: Vec<u8>,
    tool_vendor_nar: Vec<u8>,
    version_pkg_drv: String,
    tool_pkg_drv: String,
}

fn dev_shell_multi_vendor_fixture() -> DevShellVendorFixture {
    let version_vendor_nar =
        nar_from_files([("modules.txt", b"example.org/ver\n".as_slice(), false)]).unwrap();
    let tool_vendor_nar =
        nar_from_files([("modules.txt", b"example.org/tool\n".as_slice(), false)]).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let arch = if std::env::consts::ARCH == "aarch64" {
        "arm64"
    } else {
        "amd64"
    };
    let flake = r#"{
      outputs = { self }: let
          go = derivation { name = "go-fixture"; system = "SYSTEM"; builder = "/unused"; };
          boot = derivation { name = "boot"; system = "SYSTEM"; builder = "/unused"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; system = "SYSTEM"; inherit shell; builder = shell; };
          mkVendor = name: src: hash: derivation {
            name = "${name}-go-modules";
            system = "SYSTEM";
            builder = "/unused";
            inherit src;
            outputHash = hash;
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
            nativeBuildInputs = [ go ];
            modRoot = "./";
            CGO_ENABLED = "0";
            GOOS = "linux";
            GOARCH = "__ARCH__";
            buildPhase = "go mod vendor";
          };
          versionModules = mkVendor "version" ./cmd/version "VER_HASH";
          toolModules = mkVendor "tool" ./cmd/tool "TOOL_HASH";
          version = derivation {
            name = "version";
            system = "SYSTEM";
            inherit stdenv;
            goModules = versionModules;
            src = ./cmd/version;
            builder = shell;
            args = [ "-ec" ''
              IFS= read -r module < "$goModules/modules.txt"
              echo "$module" > "$out"
            '' ];
          };
          tool = derivation {
            name = "tool";
            system = "SYSTEM";
            inherit stdenv;
            goModules = toolModules;
            src = ./cmd/tool;
            builder = shell;
            args = [ "-ec" ''
              IFS= read -r module < "$goModules/modules.txt"
              echo "$module" > "$out"
            '' ];
          };
        in {
          devShells.SYSTEM.default = derivation {
            name = "dev-shell";
            system = "SYSTEM";
            inherit stdenv;
            builder = shell;
            args = [ "-c" "exit 0" ];
            buildInputs = [ version tool ];
          };
          packages.SYSTEM.combined = derivation {
            name = "combined";
            system = "SYSTEM";
            inherit stdenv version tool;
            builder = shell;
            args = [ "-ec" ''
              cat "$version" "$tool" > "$out"
            '' ];
          };
        };
    }"#
    .replace("SYSTEM", &system)
    .replace("__ARCH__", arch)
    .replace("VER_HASH", &nar_hash(&version_vendor_nar))
    .replace("TOOL_HASH", &nar_hash(&tool_vendor_nar));

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    fs::create_dir_all(dir.path().join("cmd/version")).unwrap();
    fs::write(
        dir.path().join("cmd/version/go.mod"),
        "module example.org/cmd/version\n\ngo 1.24\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("cmd/version/go.sum"),
        sum_for("example.org/ver", "v1.0.0"),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("cmd/tool")).unwrap();
    fs::write(
        dir.path().join("cmd/tool/go.mod"),
        "module example.org/cmd/tool\n\ngo 1.24\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("cmd/tool/go.sum"),
        sum_for("example.org/tool", "v2.0.0"),
    )
    .unwrap();

    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let sources = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();
    let shell = root
        .installable_closure(&sources, &system, Installable::DevShell(None))
        .unwrap();
    let package = root.closure(&sources, &system, "combined").unwrap();
    let go = shell
        .derivations
        .values()
        .find(|node| node.json["name"] == "go-fixture")
        .unwrap()
        .outputs["out"]
        .clone();
    let find_drv = |suffix: &str| {
        shell
            .derivations
            .keys()
            .find(|drv| drv.ends_with(suffix))
            .unwrap()
            .clone()
    };
    DevShellVendorFixture {
        root,
        version_vendor_drv: find_drv("-version-go-modules.drv"),
        tool_vendor_drv: find_drv("-tool-go-modules.drv"),
        version_pkg_drv: find_drv("-version.drv"),
        tool_pkg_drv: find_drv("-tool.drv"),
        shell,
        package,
        go,
        version_vendor_nar,
        tool_vendor_nar,
    }
}

fn attach_gomod2nix_dep(closure: &mut FlakeClosure) -> String {
    let nar = nar_from_files([("go.mod", SRC_TEXT, false)]).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let name = "Lib_v1.2.3";
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    let drv_json = json!({
        "version": 4,
        "name": name,
        "system": format!("{}-linux", std::env::consts::ARCH),
        "builder": format!("{BUSYBOX}/bin/bash"),
        "args": [
            "-e",
            format!("/nix/store/{GOMOD2NIX_WRAPPER}"),
            format!("/nix/store/{GOMOD2NIX_FETCH}")
        ],
        "env": {
            "out": path,
            "goPackagePath": GOMOD2NIX_MODULE,
            "version": GOMOD2NIX_VERSION,
        },
        "inputs": {
            "drvs": {},
            "srcs": [GOMOD2NIX_FETCH, GOMOD2NIX_WRAPPER],
        },
        "outputs": {
            "out": {
                "hash": hash.sri(),
                "method": hash.method(),
            }
        }
    });
    let mut node = closure.derivations.values().next().unwrap().clone();
    node.json = drv_json;
    node.outputs = BTreeMap::from([("out".into(), path.clone())]);
    closure.derivations.insert(SRC_DRV.into(), node);
    let root_drv = closure.drv_path.clone();
    let root_node = closure.derivations.get_mut(&root_drv).unwrap();
    root_node.json["inputs"]["drvs"][base(SRC_DRV)] = json!({
        "dynamicOutputs": {},
        "outputs": ["out"],
    });
    let current = root_node.json["env"]["buildInputs"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    root_node.json["env"]["buildInputs"] = json!(format!("{current} {path}"));
    path
}

fn base_cache(closure: &FlakeClosure, shell: &[u8]) -> FakeCache {
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    cache.add(
        boot,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(shell.to_vec(), true))]),
        )]),
        &[],
    );
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[boot]);
    cache
}

#[test]
fn go_vendor_input_validates_transitive_dev_shell_and_rejects_unapproved_or_unreachable() {
    let f = dev_shell_multi_vendor_fixture();
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();

    let v1 =
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap();
    let v2 = GoVendorInput::new(&f.root, &f.shell, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap();
    assert_eq!(v1.drv(), f.version_vendor_drv);
    assert_eq!(v1.toolchain(), f.go);
    assert_eq!(v2.drv(), f.tool_vendor_drv);

    // Unapproved module, wrong module version, wrong toolchain, non-vendor drv all fail closed.
    assert!(
        GoVendorInput::new(
            &f.root,
            &f.shell,
            &f.version_vendor_drv,
            &f.go,
            &PublicGoProxy::default()
        )
        .is_err()
    );
    assert!(
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &tool_proxy).is_err()
    );
    assert!(
        GoVendorInput::new(
            &f.root,
            &f.shell,
            &f.version_vendor_drv,
            BUSYBOX,
            &ver_proxy
        )
        .is_err()
    );
    assert!(GoVendorInput::new(&f.root, &f.shell, &f.version_pkg_drv, &f.go, &ver_proxy).is_err());
    assert!(GoVendorInput::new(&f.root, &f.shell, &f.shell.drv_path, &f.go, &ver_proxy).is_err());

    // Unreachable vendor derivation stuffed into closure.derivations is rejected.
    let mut unreachable = f.shell.clone();
    let detached_drv = "/nix/store/00000000000000000000000000000000-detached-go-modules.drv";
    let node = unreachable.derivations[&f.version_vendor_drv].clone();
    unreachable.derivations.insert(detached_drv.into(), node);
    assert!(matches!(
        GoVendorInput::new(&f.root, &unreachable, detached_drv, &f.go, &ver_proxy),
        Err(BuildError::Unsupported(_))
    ));

    // Tampered source NAR failing store-path identity check is rejected.
    let mut tampered = f.shell.clone();
    let src_path = tampered.derivations[&f.version_vendor_drv].json["env"]["src"]
        .as_str()
        .unwrap()
        .to_owned();
    tampered.generated_sources.insert(
        src_path,
        nar_from_files([(
            "go.sum",
            sum_for("example.org/ver", "v1.0.0").as_bytes(),
            false,
        )])
        .unwrap(),
    );
    assert!(matches!(
        GoVendorInput::new(&f.root, &tampered, &f.version_vendor_drv, &f.go, &ver_proxy),
        Err(BuildError::Invalid(_))
    ));

    // Plain plan_dev_shell_recorded / plan_recorded reject non-empty go_vendors.
    let cache = base_cache(&f.shell, b"not run");
    let client = cache.client();
    let dirs = Dirs::new();
    let vendors = [v1, v2];
    assert!(matches!(
        f.root.plan_dev_shell_recorded(
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
            |key| cache.fetch(key),
        ),
        Err(BuildError::Unsupported(_))
    ));
    assert!(matches!(
        f.root.plan_recorded(
            &f.package,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
            |key| cache.fetch(key),
        ),
        Err(BuildError::Unsupported(_))
    ));

    // Duplicate vendor drvs in options.go_vendors fail closed.
    let dup1 =
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap();
    let dup2 =
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap();
    let dups = [dup1, dup2];
    assert!(matches!(
        f.root.plan_dev_shell_recorded_with_go_vendors(
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&dups),
            Default::default(),
            (
                |key| cache.fetch(key),
                |_| -> io::Result<io::Empty> { panic!("duplicate vendor must fail before proxy") }
            ),
        ),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
fn dev_shell_vendor_cache_hits_skip_proxy_and_toolchain_and_restore_offline() {
    let f = dev_shell_multi_vendor_fixture();
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();
    let vendors = [
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap(),
        GoVendorInput::new(&f.root, &f.shell, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap(),
    ];

    let mut cache = base_cache(&f.shell, b"not run");
    let ver_out = &f.shell.derivations[&f.version_vendor_drv].outputs["out"];
    let tool_out = &f.shell.derivations[&f.tool_vendor_drv].outputs["out"];
    let ver_pkg_out = &f.shell.derivations[&f.version_pkg_drv].outputs["out"];
    let tool_pkg_out = &f.shell.derivations[&f.tool_pkg_drv].outputs["out"];
    cache.add_nar(ver_out, f.version_vendor_nar.clone(), &[]);
    cache.add_nar(tool_out, f.tool_vendor_nar.clone(), &[]);
    cache.add(ver_pkg_out, Node::File(b"ver\n".to_vec(), false), &[]);
    cache.add(tool_pkg_out, Node::File(b"tool\n".to_vec(), false), &[]);

    let client = cache.client();
    let dirs = Dirs::new();
    let recorded = f
        .root
        .plan_dev_shell_recorded_with_go_vendors(
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
            Default::default(),
            (
                |key| cache.fetch(key),
                |_| -> io::Result<io::Empty> { panic!("signed cache hits must not contact proxy") },
            ),
        )
        .unwrap();
    assert!(!cache.requested(&f.go));
    assert!(recorded.plan().builds().is_empty());
    assert!(recorded.plan().fetches().is_empty());

    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&f.shell, |_| -> io::Result<io::Empty> {
            panic!("no upstream downloads")
        })
        .unwrap();
    let path = dirs.tmp.path().join("shell-receipt.json");
    let pin = receipt.publish(&path).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], 9);
    assert_eq!(json["inputs"]["target"], "DevShell");
    assert_eq!(json["inputs"]["go_vendors"], json!([]));

    let loaded = LocalBuildReceipt::open(&path, pin).unwrap();
    loaded
        .restore_dev_shell(
            &f.root,
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
        .unwrap();
    loaded
        .restore_dev_shell(
            &f.root,
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
        )
        .unwrap();
}

#[test]
fn receipt_go_vendors_tampering_fails_closed() {
    let f = dev_shell_multi_vendor_fixture();
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();
    let vendors = [
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap(),
        GoVendorInput::new(&f.root, &f.shell, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap(),
    ];

    let mut cache = base_cache(&f.shell, b"not run");
    let ver_pkg_out = &f.shell.derivations[&f.version_pkg_drv].outputs["out"];
    let tool_pkg_out = &f.shell.derivations[&f.tool_pkg_drv].outputs["out"];
    cache.add(ver_pkg_out, Node::File(b"ver\n".to_vec(), false), &[]);
    cache.add(tool_pkg_out, Node::File(b"tool\n".to_vec(), false), &[]);
    let client = cache.client();
    let dirs = Dirs::new();

    let recorded = f
        .root
        .plan_dev_shell_recorded(
            &f.shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&f.shell, |_| -> io::Result<io::Empty> {
            panic!("no downloads")
        })
        .unwrap();
    let path = dirs.tmp.path().join("receipt.json");
    receipt.publish(&path).unwrap();
    let base_json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

    let open_tampered = |json: &serde_json::Value| {
        let bytes = serde_json::to_vec(json).unwrap();
        let file = dirs.tmp.path().join("tampered.json");
        fs::write(&file, &bytes).unwrap();
        LocalBuildReceipt::open(&file, Sha256::digest(&bytes).into())
    };

    // Injecting an unapproved vendor entry into a receipt fails closed.
    let mut with_entry = base_json.clone();
    with_entry["inputs"]["go_vendors"] = json!([
        { "drv": f.version_vendor_drv, "toolchain": f.go }
    ]);
    let forged = open_tampered(&with_entry).unwrap();
    assert!(
        forged
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new()
            )
            .is_err()
    );

    // Wrong toolchain fails closed even when drv is approved.
    let mut wrong_toolchain = base_json.clone();
    wrong_toolchain["inputs"]["go_vendors"] = json!([
        { "drv": f.version_vendor_drv, "toolchain": BUSYBOX }
    ]);
    let forged = open_tampered(&wrong_toolchain).unwrap();
    assert!(
        forged
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors),
            )
            .is_err()
    );

    // Duplicate or unsorted entries in receipt.inputs.go_vendors fail closed.
    let mut duplicate_entries = base_json.clone();
    duplicate_entries["inputs"]["go_vendors"] = json!([
        { "drv": f.version_vendor_drv, "toolchain": f.go },
        { "drv": f.version_vendor_drv, "toolchain": f.go },
    ]);
    let forged = open_tampered(&duplicate_entries).unwrap();
    assert!(
        forged
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors),
            )
            .is_err()
    );
}

#[derive(Default)]
struct MemoryGitCache(RefCell<Option<Vec<u8>>>);
impl ShallowGitCache for MemoryGitCache {
    fn open(&self, _: &FetchPin) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(self
            .0
            .borrow()
            .clone()
            .map(|data| Box::new(io::Cursor::new(data)) as _))
    }
    fn store(&self, _: &FetchPin, data: &[u8]) -> io::Result<()> {
        assert!(self.0.replace(Some(data.to_vec())).is_none());
        Ok(())
    }
}

fn synthetic_git_pack() -> (FetchPin, Vec<u8>) {
    let language = b"grammar";
    let mut pack = b"PACK\0\0\0\x02\0\0\0\x03".to_vec();
    let mut object = |kind: &str, tag: u8, data: &[u8]| {
        let mut byte = tag | (data.len() as u8 & 15);
        let mut remaining = data.len() >> 4;
        while remaining != 0 {
            pack.push(byte | 0x80);
            byte = (remaining & 127) as u8;
            remaining >>= 7;
        }
        pack.push(byte);
        let mut z = ZlibEncoder::new(&mut pack, Compression::fast());
        z.write_all(data).unwrap();
        z.finish().unwrap();
        Sha1::new()
            .chain_update(format!("{kind} {}\0", data.len()))
            .chain_update(data)
            .finalize()
    };
    let blob = object("blob", 0x30, language);
    let tree = object(
        "tree",
        0x20,
        &[b"100644 language\0".as_slice(), &blob].concat(),
    );
    let who = "Fixture <test@example.invalid> 1700000000 +0000";
    let commit = format!(
        "tree {}\nauthor {who}\ncommitter {who}\n\nfixture\n",
        hex::encode(tree)
    );
    let id = object("commit", 0x10, commit.as_bytes());
    pack.extend_from_slice(&Sha1::digest(&pack));
    let nar = nar_from_files([("language", language.as_slice(), false)]).unwrap();
    let pin = FetchPin {
        location: FetchLocation::Git {
            url: "https://codeberg.org/example/grammar".into(),
            rev: hex::encode(id),
            shallow: true,
            submodules: false,
            last_modified: Some(1700000000),
            rev_count: None,
        },
        nar_hash: nar_hash(&nar),
    };
    (pin, pack)
}

#[test]
fn go_vendor_combines_with_public_go_proxy_in_dev_shell() {
    let mut f = dev_shell_multi_vendor_fixture();
    let gomod_path = attach_gomod2nix_dep(&mut f.shell);

    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();
    let gomod_proxy = PublicGoProxy::new([(GOMOD2NIX_MODULE, GOMOD2NIX_VERSION)]).unwrap();
    let vendors = [
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap(),
        GoVendorInput::new(&f.root, &f.shell, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap(),
    ];

    let mut cache = base_cache(&f.shell, b"not run");
    let ver_out = &f.shell.derivations[&f.version_vendor_drv].outputs["out"];
    let tool_out = &f.shell.derivations[&f.tool_vendor_drv].outputs["out"];
    let ver_pkg_out = &f.shell.derivations[&f.version_pkg_drv].outputs["out"];
    let tool_pkg_out = &f.shell.derivations[&f.tool_pkg_drv].outputs["out"];
    cache.add_nar(ver_out, f.version_vendor_nar.clone(), &[]);
    cache.add_nar(tool_out, f.tool_vendor_nar.clone(), &[]);
    cache.add(ver_pkg_out, Node::File(b"ver\n".to_vec(), false), &[]);
    cache.add(tool_pkg_out, Node::File(b"tool\n".to_vec(), false), &[]);

    let client = cache.client();
    let dirs = Dirs::new();
    let combined_options = PlanOptions::new()
        .with_go_vendors(&vendors)
        .with_public_go_proxy(&gomod_proxy);

    let recorded = f
        .root
        .plan_dev_shell_recorded_with_go_vendors(
            &f.shell,
            &client,
            dirs.build_dirs(),
            combined_options,
            Default::default(),
            (
                |key| cache.fetch(key),
                |_| -> io::Result<io::Empty> { panic!("vendor outputs are cached") },
            ),
        )
        .unwrap();
    assert_eq!(recorded.plan().fetches(), [SRC_DRV]);
    assert!(recorded.plan().builds().is_empty());

    let upstream = Upstream::new(GOMOD2NIX_URL, &gomod2nix_zip("go.mod", SRC_TEXT));
    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&f.shell, |url| upstream.get(url))
        .unwrap();
    assert_eq!(receipt.fetched().len(), 1);
    assert_eq!(receipt.fetched()[0].store_path, gomod_path);

    let path = dirs.tmp.path().join("combined-proxy-receipt.json");
    let pin = receipt.publish(&path).unwrap();
    let loaded = LocalBuildReceipt::open(&path, pin).unwrap();

    // Missing public_go_proxy fails closed on restore.
    assert!(
        loaded
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors),
            )
            .is_err()
    );
    // Restoring with both approvals succeeds offline.
    loaded
        .restore_dev_shell(
            &f.root,
            &f.shell,
            &client,
            dirs.build_dirs(),
            combined_options,
        )
        .unwrap();
}

#[test]
fn go_vendor_combines_with_shallow_git_in_dev_shell() {
    let (git_pin, pack) = synthetic_git_pack();
    let FetchLocation::Git { url, rev, .. } = &git_pin.location else {
        unreachable!()
    };
    let version_vendor_nar =
        nar_from_files([("modules.txt", b"example.org/ver\n".as_slice(), false)]).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let arch = if std::env::consts::ARCH == "aarch64" {
        "arm64"
    } else {
        "amd64"
    };
    let flake = r#"{
      outputs = { self }: let
          go = derivation { name = "go-fixture"; system = "SYSTEM"; builder = "/unused"; };
          boot = derivation { name = "boot"; system = "SYSTEM"; builder = "/unused"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; system = "SYSTEM"; inherit shell; builder = shell; };
          versionModules = derivation {
            name = "version-go-modules";
            system = "SYSTEM";
            builder = "/unused";
            src = ./cmd/version;
            outputHash = "VER_HASH";
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
            nativeBuildInputs = [ go ];
            modRoot = "./";
            CGO_ENABLED = "0";
            GOOS = "linux";
            GOARCH = "__ARCH__";
            buildPhase = "go mod vendor";
          };
          version = derivation {
            name = "version";
            system = "SYSTEM";
            inherit stdenv;
            goModules = versionModules;
            src = ./cmd/version;
            builder = shell;
            args = [ "-ec" "cp $goModules/modules.txt $out" ];
          };
          grammar = builtins.fetchTree {
            type = "git";
            url = "GIT_URL";
            rev = "GIT_REV";
            ref = "HEAD";
            shallow = true;
          };
        in {
          devShells.SYSTEM.default = derivation {
            name = "dev-shell";
            system = "SYSTEM";
            inherit stdenv;
            src = grammar;
            builder = shell;
            args = [ "-c" "exit 0" ];
            buildInputs = [ version ];
          };
        };
    }"#
    .replace("SYSTEM", &system)
    .replace("__ARCH__", arch)
    .replace("VER_HASH", &nar_hash(&version_vendor_nar))
    .replace("GIT_URL", url)
    .replace("GIT_REV", rev);

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    fs::create_dir_all(dir.path().join("cmd/version")).unwrap();
    fs::write(
        dir.path().join("cmd/version/go.mod"),
        "module example.org/cmd/version\n\ngo 1.24\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("cmd/version/go.sum"),
        sum_for("example.org/ver", "v1.0.0"),
    )
    .unwrap();

    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let inputs = root
        .fetch::<io::Empty>(|_| panic!("no locked inputs"))
        .unwrap();
    let git_cache = MemoryGitCache::default();
    let pins = std::slice::from_ref(&git_pin);
    let git_resolution = root
        .resolve_with_sources_trusted(
            &inputs,
            &system,
            Installable::DevShell(Some("default")),
            ShallowGitPolicy {
                root_nar_hash: root.nar_hash(),
                grants: pins,
                cache: &git_cache,
            },
            |request| {
                let mut bytes = b"000eversion 2\n0012fetch=shallow\n0000".to_vec();
                if request.body.is_some() {
                    bytes = format!("000dpackfile\n{:04x}\x01", pack.len() + 5).into_bytes();
                    bytes.extend(&pack);
                    bytes.extend(b"0000");
                }
                Ok(io::Cursor::new(bytes))
            },
            |_, _| panic!("no imports"),
        )
        .unwrap();
    let shell = &git_resolution.resolved.closure;
    let git_sources = git_resolution.sources().unwrap();
    let go = shell
        .derivations
        .values()
        .find(|node| node.json["name"] == "go-fixture")
        .unwrap()
        .outputs["out"]
        .clone();
    let vendor_drv = shell
        .derivations
        .keys()
        .find(|drv| drv.ends_with("-version-go-modules.drv"))
        .unwrap()
        .clone();
    let version_pkg_drv = shell
        .derivations
        .keys()
        .find(|drv| drv.ends_with("-version.drv"))
        .unwrap()
        .clone();
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let vendors = [GoVendorInput::new(&root, shell, &vendor_drv, &go, &ver_proxy).unwrap()];

    let mut cache = base_cache(shell, b"not run");
    cache.add_nar(
        &shell.derivations[&vendor_drv].outputs["out"],
        version_vendor_nar,
        &[],
    );
    cache.add(
        &shell.derivations[&version_pkg_drv].outputs["out"],
        Node::File(b"ver\n".to_vec(), false),
        &[],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let combined_options = PlanOptions::new()
        .with_go_vendors(&vendors)
        .with_shallow_git(&git_sources);

    let recorded = root
        .plan_dev_shell_recorded_with_go_vendors(
            shell,
            &client,
            dirs.build_dirs(),
            combined_options,
            Default::default(),
            (
                |key| cache.fetch(key),
                |_| -> io::Result<io::Empty> { panic!("vendor output is cached") },
            ),
        )
        .unwrap();
    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(shell, |_| -> io::Result<io::Empty> {
            panic!("no downloads")
        })
        .unwrap();

    let path = dirs.tmp.path().join("combined-git-receipt.json");
    let pin = receipt.publish(&path).unwrap();
    let loaded = LocalBuildReceipt::open(&path, pin).unwrap();

    // Missing shallow_git fails closed on restore.
    assert!(
        loaded
            .restore_dev_shell(
                &root,
                shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors),
            )
            .is_err()
    );
    // Restoring with both approvals succeeds offline.
    loaded
        .restore_dev_shell(&root, shell, &client, dirs.build_dirs(), combined_options)
        .unwrap();
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn dev_shell_with_multiple_transitive_go_vendors_and_public_go_proxy_restores_offline() {
    let mut f = dev_shell_multi_vendor_fixture();
    let gomod_path = attach_gomod2nix_dep(&mut f.shell);
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();
    let gomod_proxy = PublicGoProxy::new([(GOMOD2NIX_MODULE, GOMOD2NIX_VERSION)]).unwrap();
    let vendors = [
        GoVendorInput::new(&f.root, &f.shell, &f.version_vendor_drv, &f.go, &ver_proxy).unwrap(),
        GoVendorInput::new(&f.root, &f.shell, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap(),
    ];

    let shell_bin = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = base_cache(&f.shell, &shell_bin);
    populate(&mut cache, &shell_bin, &[BUSYBOX]);
    let go_script = format!(
        r#"#!{BUSYBOX}/bin/sh
set -eu
{BUSYBOX}/bin/mkdir "$4"
if [ -f /proxy/example.org/ver/@v/v1.0.0.mod ]; then
  printf 'example.org/ver\n' > "$4/modules.txt"
elif [ -f /proxy/example.org/tool/@v/v2.0.0.mod ]; then
  printf 'example.org/tool\n' > "$4/modules.txt"
else
  exit 1
fi
"#
    );
    cache.add(
        &f.go,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("go", Node::File(go_script.into_bytes(), true))]),
        )]),
        &[BUSYBOX],
    );

    let client = cache.client();
    let dirs = Dirs::new();
    let options = PlanOptions::new()
        .with_go_vendors(&vendors)
        .with_public_go_proxy(&gomod_proxy);
    let mut requested_urls = Vec::new();
    let recorded = f
        .root
        .plan_dev_shell_recorded_with_go_vendors(
            &f.shell,
            &client,
            dirs.build_dirs(),
            options,
            Default::default(),
            (
                |key| cache.fetch(key),
                |url| {
                    requested_urls.push(url.to_owned());
                    if url == "https://proxy.golang.org/example.org/ver/@v/v1.0.0.mod" {
                        Ok(&b"module example.org/ver\n"[..])
                    } else if url == "https://proxy.golang.org/example.org/tool/@v/v2.0.0.mod" {
                        Ok(&b"module example.org/tool\n"[..])
                    } else {
                        Err(io::Error::other(format!("unexpected module url {url}")))
                    }
                },
            ),
        )
        .unwrap();
    assert_eq!(requested_urls.len(), 2);
    assert_eq!(recorded.plan().fetches(), [SRC_DRV]);
    assert_eq!(recorded.plan().builds().len(), 2);

    let upstream = Upstream::new(GOMOD2NIX_URL, &gomod2nix_zip("go.mod", SRC_TEXT));
    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&f.shell, |url| upstream.get(url))
        .unwrap();
    assert_eq!(receipt.fetched().len(), 1);
    assert_eq!(receipt.fetched()[0].store_path, gomod_path);

    let receipt_path = dirs.tmp.path().join("dev-shell-multi-vendor.json");
    let pin = receipt.publish(&receipt_path).unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(record["version"], 9);
    assert_eq!(record["inputs"]["target"], "DevShell");
    let mut expected_drvs = [f.version_vendor_drv.clone(), f.tool_vendor_drv.clone()];
    expected_drvs.sort();
    assert_eq!(
        record["inputs"]["go_vendors"],
        json!([
            { "drv": expected_drvs[0], "toolchain": f.go },
            { "drv": expected_drvs[1], "toolchain": f.go },
        ])
    );

    // Offline restore needs neither the cache nor the Go toolchain.
    drop(cache);
    fs::rename(dirs.store.join(base(&f.go)), dirs.store.join("no-go")).unwrap();
    let loaded = LocalBuildReceipt::open(&receipt_path, pin).unwrap();

    // Missing all vendors, partial vendor list, or missing public_go_proxy all fail closed.
    assert!(
        loaded
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_public_go_proxy(&gomod_proxy),
            )
            .is_err()
    );
    assert!(
        loaded
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new()
                    .with_go_vendors(&vendors[..1])
                    .with_public_go_proxy(&gomod_proxy),
            )
            .is_err()
    );
    assert!(
        loaded
            .restore_dev_shell(
                &f.root,
                &f.shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors),
            )
            .is_err()
    );

    // Restoring with both reviewed Go vendors and public_go_proxy succeeds offline.
    loaded
        .restore_dev_shell(&f.root, &f.shell, &client, dirs.build_dirs(), options)
        .unwrap();

    // Tampering with one retained vendor tree on disk fails closed.
    let vendor_dir = dirs.store.join(base(
        &f.shell.derivations[&f.version_vendor_drv].outputs["out"],
    ));
    fs::rename(&vendor_dir, dirs.store.join("orig-vendor")).unwrap();
    fs::create_dir(&vendor_dir).unwrap();
    fs::write(vendor_dir.join("modules.txt"), b"tampered\n").unwrap();
    assert!(
        loaded
            .restore_dev_shell(&f.root, &f.shell, &client, dirs.build_dirs(), options)
            .is_err()
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn package_with_partial_vendor_cache_hit_and_miss_replays_offline() {
    let f = dev_shell_multi_vendor_fixture();
    let ver_proxy = PublicGoProxy::new([("example.org/ver", "v1.0.0")]).unwrap();
    let tool_proxy = PublicGoProxy::new([("example.org/tool", "v2.0.0")]).unwrap();
    let vendors = [
        GoVendorInput::new(
            &f.root,
            &f.package,
            &f.version_vendor_drv,
            &f.go,
            &ver_proxy,
        )
        .unwrap(),
        GoVendorInput::new(&f.root, &f.package, &f.tool_vendor_drv, &f.go, &tool_proxy).unwrap(),
    ];

    let shell_bin = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = base_cache(&f.package, &shell_bin);
    populate(&mut cache, &shell_bin, &[BUSYBOX]);
    // version-go-modules is a signed cache hit; tool-go-modules misses the cache.
    let ver_out = &f.package.derivations[&f.version_vendor_drv].outputs["out"];
    cache.add_nar(ver_out, f.version_vendor_nar.clone(), &[]);
    let go_script = format!(
        r#"#!{BUSYBOX}/bin/sh
set -eu
test -f /proxy/example.org/tool/@v/v2.0.0.mod
{BUSYBOX}/bin/mkdir "$4"
printf 'example.org/tool\n' > "$4/modules.txt"
"#
    );
    cache.add(
        &f.go,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("go", Node::File(go_script.into_bytes(), true))]),
        )]),
        &[BUSYBOX],
    );

    let client = cache.client();
    let dirs = Dirs::new();
    let mut requested = Vec::new();
    let recorded = f
        .root
        .plan_recorded_with_go_vendors(
            (&f.package, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
            Default::default(),
            (
                |key| cache.fetch(key),
                |url| {
                    requested.push(url.to_owned());
                    assert_eq!(
                        url,
                        "https://proxy.golang.org/example.org/tool/@v/v2.0.0.mod"
                    );
                    Ok(&b"module example.org/tool\n"[..])
                },
            ),
        )
        .unwrap();
    assert_eq!(requested.len(), 1);

    let (_, receipt) = recorded
        .execute_trusted(&dirs.prefix, &dirs.prefix)
        .unwrap();
    let receipt_path = dirs.tmp.path().join("pkg-partial-vendor.json");
    let pin = receipt.publish(&receipt_path).unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(record["version"], 9);
    assert_eq!(record["inputs"]["target"], json!({ "Package": "out" }));
    // Only the cache-miss vendor derivation is recorded in inputs.go_vendors.
    assert_eq!(
        record["inputs"]["go_vendors"],
        json!([{ "drv": f.tool_vendor_drv, "toolchain": f.go }])
    );

    drop(cache);
    fs::rename(dirs.store.join(base(&f.go)), dirs.store.join("no-go")).unwrap();
    let loaded = LocalBuildReceipt::open(&receipt_path, pin).unwrap();

    // Passing only the cached vendor (omitting the vendored one) fails closed.
    let next = Dirs::new();
    assert!(
        loaded
            .replay(
                &f.root,
                (&f.package, "out"),
                &client,
                dirs.build_dirs(),
                PlanOptions::new().with_go_vendors(&vendors[..1]),
                (&next.prefix, &next.prefix),
            )
            .is_err()
    );

    // Passing all current approvals (including the cached vendor) replays cleanly.
    let report = loaded
        .replay(
            &f.root,
            (&f.package, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_go_vendors(&vendors),
            (&next.prefix, &next.prefix),
        )
        .unwrap();
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        b"example.org/ver\nexample.org/tool\n"
    );
}
