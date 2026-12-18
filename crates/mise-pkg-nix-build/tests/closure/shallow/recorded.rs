use super::{
    Dirs, FakeCache, FetchPin, Installable, LocalFlake, Location, Node, ShallowGitSources, grammar,
};
use flate2::{Compression, write::ZlibEncoder};
use mise_pkg_nix_build::{
    BuildError, FlakeClosure, LocalBuildReceipt, ShallowGitCache, ShallowGitPolicy,
    ShallowGitResolution,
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
    let mut pack = b"PACK\0\0\0\x02\0\0\0\x03".to_vec();
    let mut object = |kind: &str, tag: u8, data: &[u8]| {
        let len = data.len();
        assert!(len < 2048);
        if len < 16 {
            pack.push(tag | len as u8);
        } else {
            pack.extend([0x80 | tag | (len as u8 & 15), (len >> 4) as u8]);
        }
        let mut z = ZlibEncoder::new(&mut pack, Compression::fast());
        z.write_all(data).unwrap();
        z.finish().unwrap();
        Sha1::new()
            .chain_update(format!("{kind} {len}\0"))
            .chain_update(data)
            .finalize()
    };
    let blob = object("blob", 0x30, b"grammar");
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
    let Location::Git { rev, .. } = &mut pin.location else {
        unreachable!()
    };
    *rev = hex::encode(id);
    (pin, pack)
}

fn root(pin: &FetchPin, name: &str) -> LocalFlake {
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
          inherit name system stdenv src;
          builder = shell;
          args = [ "-ec" ''read -r value < "$src/language" || test "$value" = grammar
                          printf '"%s"' "$value" > "$out"'' ];
        };
        producer = mk "generator";
      in { packages.SYSTEM.default = mk (NAME); };
    }"#
    .replace("REV", pin.shallow_git_tree().unwrap().1)
    .replace("SYSTEM", &system)
    .replace("NAME", name);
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
    let paths = (dirs.store.as_path(), dirs.builds.as_path());
    let signed = signed(graph, b"unused".to_vec());
    let client = signed.client();
    let refuse = |trees: &ShallowGitSources<'_>, root: &LocalFlake, graph: &FlakeClosure| {
        assert!(
            trees
                .plan_recorded::<io::Empty>(root, (graph, "out"), &client, paths, |_| panic!(
                    "cache before validation"
                ))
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
    let plan = trees
        .plan_recorded(&root1, (graph, "out"), &client, paths, |k| signed.fetch(k))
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

#[test]
fn signed_generated_output_needs_its_git_binding_again_offline() {
    let (pin, pack) = fixture();
    let plain = root(&pin, "import producer");
    let cache = Cache::default();
    let pins = std::slice::from_ref(&pin);
    let dirs = Dirs::new();
    let paths = (dirs.store.as_path(), dirs.builds.as_path());
    let file = dirs.store.parent().unwrap().join("producer");
    let mut digest = None;
    let mut original = None;
    let mut key = None;
    for cold in [true, false] {
        let answer = with_import(
            &plain,
            pins,
            &cache,
            cold.then_some(&pack),
            |producer, trees| {
                let output = &producer.outputs()["out"];
                let mut signed = FakeCache::new();
                let client = signed.client();
                let captured = if cold {
                    original = Some(producer.clone());
                    key = Some(trees.selection_key()?);
                    signed.add(output, Node::File(br#""grammar""#.to_vec(), false), &[]);
                    let plan =
                        trees.plan_source(&plain, producer, &client, paths, |k| signed.fetch(k))?;
                    assert!(plan.plan().builds().is_empty() && plan.plan().fetches().is_empty());
                    let (snapshot, receipt) = plan.execute_source_trusted()?;
                    digest = Some(receipt.publish(&file)?);
                    snapshot
                } else {
                    assert_eq!(key, Some(trees.selection_key()?));
                    let receipt = LocalBuildReceipt::open(&file, digest.unwrap())?;
                    assert!(
                        receipt
                            .replay_source(&plain, producer, &client, &dirs.store, &dirs.builds)
                            .is_err()
                    );
                    trees.replay_source(&receipt, &plain, producer, &client, paths)?
                };
                Ok((output.clone(), captured))
            },
        )
        .unwrap();
        assert!(answer.resolved.closure.drv_path.ends_with("-grammar.drv"));
    }
    // Same snapshot bytes and same producer, even the same commit. A
    // different exact URL selected via self.rev is a different read grant.
    let other = root(&pin, "import producer")
        .with_git_revision(&"a".repeat(40), 42, None)
        .unwrap();
    assert_eq!(other.nar_hash(), plain.nar_hash());
    let mut alias = pin.clone();
    let Location::Git { url, .. } = &mut alias.location else {
        unreachable!()
    };
    *url = "https://gitlab.com/example/grammar".into();
    let mut refused = false;
    let result = with_import(&other, &[alias], &cache, None, |producer, trees| {
        assert_eq!(Some(producer), original.as_ref());
        assert_ne!(key, Some(trees.selection_key()?));
        let receipt = LocalBuildReceipt::open(&file, digest.unwrap())?;
        let result = trees.replay_source(
            &receipt,
            &other,
            producer,
            &FakeCache::new().client(),
            paths,
        );
        refused = matches!(&result,Err(BuildError::Invalid(reason)) if reason.contains("selection mismatch"));
        Ok((producer.outputs()["out"].clone(), result?))
    });
    assert!(result.is_err() && refused);
    assert!(LocalBuildReceipt::open(&file, [0; 32]).is_err());
}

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
    let paths = (dirs.store.as_path(), dirs.builds.as_path());
    let dir = dirs.store.parent().unwrap();
    let file = dir.join("receipt");
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let signed = signed(graph, shell);
    let client = signed.client();
    let plan = cold
        .sources()
        .unwrap()
        .plan_recorded(&root, (graph, "out"), &client, paths, |k| signed.fetch(k))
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
            .replay(&root, package, &client, &dirs.store, &dirs.builds, to)
            .is_err()
    );
    let replay = trees
        .replay(&receipt, &root, package, &client, paths, to)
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
        trees
            .replay(&receipt, &root, package, &client, paths, (&to, &to))
            .is_err()
    );
    assert_eq!(to.read_dir().unwrap().count(), 0);
}
