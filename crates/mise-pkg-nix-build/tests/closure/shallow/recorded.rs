use super::{
    Dirs, FakeCache, FetchPin, Installable, LocalFlake, Location, Node, ShallowGitSources, grammar,
};
use flate2::{Compression, write::ZlibEncoder};
use mise_pkg_nix_build::{
    BuildError, FlakeClosure, LocalBuildReceipt, PlanOptions, RecordedPlan, ShallowGitCache,
    ShallowGitPolicy, ShallowGitResolution,
};
use sha1::{Digest, Sha1};
use std::{
    cell::RefCell,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

#[derive(Default)]
struct Cache(RefCell<Option<Vec<u8>>>);
impl ShallowGitCache for Cache {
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

// One self-contained synthetic Git commit. No git binary or remote.
fn fixture() -> (FetchPin, Vec<u8>) {
    pack_for(b"grammar")
}

fn pack_for(language: &[u8]) -> (FetchPin, Vec<u8>) {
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
    let (mut pin, _) = grammar("grammar");
    let nar = super::nar_from_files([("language", language, false)]).unwrap();
    pin.nar_hash = super::nar_hash(&nar);
    let Location::Git { rev, .. } = &mut pin.location else {
        unreachable!()
    };
    *rev = hex::encode(id);
    (pin, pack)
}

fn root(pin: &FetchPin, name: &str) -> LocalFlake {
    fixture_root(pin, name, "")
}

fn fixture_root(pin: &FetchPin, name: &str, attrs: &str) -> LocalFlake {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        src = builtins.fetchTree {
          type = "git";
          url = if self ? rev then "https://gitlab.com/example/grammar"
                else "https://codeberg.org/example/grammar";
          rev = "REV"; ref = "HEAD"; shallow = true;
        };
        mk = name: derivation {
          inherit name system stdenv src; ATTRS
          builder = shell;
          args = [ "-ec" ''read -r value < "$src/language" || test "$value" = grammar
                          printf '"%s"' "$value" > "$out"'' ];
        };
        producer = mk "generator";
      in { packages.SYSTEM.default = mk (NAME); };
    }"#
    .replace("REV", pin.shallow_git_tree().unwrap().1)
    .replace("SYSTEM", &system)
    .replace("NAME", name)
    .replace("ATTRS", attrs);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    LocalFlake::snapshot(dir.path(), |_| true).unwrap()
}

fn resolve(
    root: &LocalFlake,
    pins: &[FetchPin],
    cache: &Cache,
    remote: Option<&[u8]>,
) -> Result<ShallowGitResolution, BuildError> {
    with_import(root, pins, cache, remote, |_, _| {
        panic!("unexpected import")
    })
}

fn with_import(
    root: &LocalFlake,
    pins: &[FetchPin],
    cache: &Cache,
    remote: Option<&[u8]>,
    realize: impl FnMut(
        &FlakeClosure,
        &ShallowGitSources<'_>,
    ) -> Result<(String, mise_pkg_store::source::SourceSnapshot), BuildError>,
) -> Result<ShallowGitResolution, BuildError> {
    let inputs = root.fetch::<io::Empty>(|_| panic!("no locked downloads"))?;
    root.resolve_with_sources_trusted(
        &inputs,
        &format!("{}-linux", std::env::consts::ARCH),
        Installable::Package("default"),
        ShallowGitPolicy {
            root_nar_hash: root.nar_hash(),
            grants: pins,
            cache,
        },
        |request| {
            let pack = remote.expect("unexpected Git request");
            let mut bytes = b"000eversion 2\n0012fetch=shallow\n0000".to_vec();
            if request.body.is_some() {
                bytes = format!("000dpackfile\n{:04x}\x01", pack.len() + 5).into_bytes();
                bytes.extend(pack);
                bytes.extend(b"0000");
            }
            Ok(io::Cursor::new(bytes))
        },
        realize,
    )
}

fn signed(graph: &FlakeClosure, shell: Vec<u8>) -> FakeCache {
    let env = &graph.derivations[&graph.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[boot]);
    cache
}

#[test]
fn bind_exact_demand_before_any_cache_query() {
    let (pin, pack) = fixture();
    let root1 = root(&pin, r#""parser""#);
    let cache = Cache::default();
    let pins = std::slice::from_ref(&pin);
    let answer = resolve(&root1, pins, &cache, Some(&pack)).unwrap();
    let graph = &answer.resolved.closure;
    let trees = answer.sources().unwrap();
    let dirs = Dirs::new();
    let paths = dirs.build_dirs();
    let signed = signed(graph, b"unused".to_vec());
    let client = signed.client();
    let refuse = |trees: &ShallowGitSources<'_>, root: &LocalFlake, graph: &FlakeClosure| {
        assert!(
            root.plan_recorded::<io::Empty>(
                graph,
                "out",
                &client,
                paths,
                PlanOptions::new().with_shallow_git(trees),
                |_| panic!("cache before validation"),
            )
            .is_err()
        );
    };
    assert!(resolve(&root1, &[], &cache, None).is_err());
    assert!(resolve(&root1, &[pin.clone(), pin.clone()], &cache, None).is_err());
    let (unused, nar) = grammar("unused");
    let extra = resolve(&root1, &[pin.clone(), unused.clone()], &cache, None).unwrap();
    assert!(extra.sources().unwrap().selection_key().is_err());
    refuse(&extra.sources().unwrap(), &root1, graph);
    refuse(
        &ShallowGitSources::from_trusted_pins(&[(&unused, &nar)]).unwrap(),
        &root1,
        graph,
    );
    refuse(&trees, &root(&pin, r#""other""#), graph);
    let mut edited = graph.clone();
    edited.sources.clear();
    refuse(&trees, &root1, &edited);
    let mut edited = graph.clone();
    edited.derivations.get_mut(&graph.drv_path).unwrap().json["args"][1] = "exit 42".into();
    refuse(&trees, &root1, &edited);
    let mut wrong = pin.clone();
    wrong.nar_hash = unused.nar_hash;
    assert!(resolve(&root1, &[wrong], &cache, None).is_err());
    let plan = root1
        .plan_recorded(
            graph,
            "out",
            &client,
            paths,
            PlanOptions::new().with_shallow_git(&trees),
            |k| signed.fetch(k),
        )
        .unwrap();
    assert_eq!(plan.plan().builds(), [graph.drv_path.as_str()]);
    let path = graph.derivations[&graph.drv_path].json["env"]["src"]
        .as_str()
        .unwrap();
    let obj = plan
        .plan()
        .objects()
        .find(|obj| obj.store_path == path)
        .unwrap();
    assert_eq!(fs::read(obj.path.join("language")).unwrap(), b"grammar");
    assert!(!signed.requested(path));
    cache.0.borrow_mut().as_mut().unwrap()[10] ^= 1;
    assert!(resolve(&root1, pins, &cache, None).is_err());
}

#[path = "producer.rs"]
mod producer;

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn build_from_verified_git_then_replay_without_a_builder() {
    let (pin, pack) = fixture();
    let root = root(&pin, r#""parser""#);
    let cache = Cache::default();
    let pins = std::slice::from_ref(&pin);
    let cold = resolve(&root, pins, &cache, Some(&pack)).unwrap();
    let graph = &cold.resolved.closure;
    let dirs = Dirs::new();
    let paths = dirs.build_dirs();
    let dir = dirs.store.parent().unwrap();
    let file = dir.join("receipt");
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let signed = signed(graph, shell);
    let client = signed.client();
    let trees = cold.sources().unwrap();
    let plan = root
        .plan_recorded(
            graph,
            "out",
            &client,
            paths,
            PlanOptions::new().with_shallow_git(&trees),
            |k| signed.fetch(k),
        )
        .unwrap();
    assert_eq!(plan.plan().builds(), [graph.drv_path.as_str()]);
    assert!(plan.plan().fetches().is_empty());
    let src = graph.derivations[&graph.drv_path].json["env"]["src"]
        .as_str()
        .unwrap();
    let source = plan
        .plan()
        .objects()
        .find(|o| o.store_path == src)
        .unwrap()
        .path
        .join("language");
    let (first, receipt) = plan.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
    assert_eq!(
        fs::read(&first.relocation.objects[0].path).unwrap(),
        br#""grammar""#
    );
    let digest = receipt.publish(&file).unwrap();
    drop((cold, receipt, signed));

    let warm = resolve(&root, pins, &cache, None).unwrap();
    let graph = &warm.resolved.closure;
    let receipt = LocalBuildReceipt::open(&file, digest).unwrap();
    let trees = warm.sources().unwrap();
    let dest = dir.join("again");
    fs::DirBuilder::new().mode(0o700).create(&dest).unwrap();
    let package = (graph, "out");
    let to = (dest.as_path(), dest.as_path());
    assert!(
        receipt
            .replay(&root, package, &client, paths, PlanOptions::new(), to)
            .is_err()
    );
    let git_options = PlanOptions::new().with_shallow_git(&trees);
    let replay = receipt
        .replay(&root, package, &client, paths, git_options, to)
        .unwrap();
    assert_eq!(
        fs::read(&replay.relocation.objects[0].path).unwrap(),
        br#""grammar""#
    );
    assert_eq!(first.built[0].nar_hash, replay.built[0].nar_hash);

    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(source, "altered").unwrap();
    let to = dir.join("wrong");
    fs::DirBuilder::new().mode(0o700).create(&to).unwrap();
    assert!(
        receipt
            .replay(&root, package, &client, paths, git_options, (&to, &to))
            .is_err()
    );
    assert_eq!(to.read_dir().unwrap().count(), 0);
}
