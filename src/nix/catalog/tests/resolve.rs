use super::*;
use crate::nix::gc::{Entry, Inventory, Root, RootKind, plan};
use std::collections::BTreeSet;

const CACHE: &str = "tests/fixtures/jq-1.8.2/cache";
const LIBIDN2: &str = "q0lbdx5yv93a3md74kjhm0v2kljjii89.narinfo";

// stage-install over the jq fixture with the same synthetic key as PUBLIC.
const JQ_SIGNATURE: [u8; 64] = [
    43, 59, 34, 85, 54, 192, 221, 23, 131, 165, 138, 136, 232, 61, 64, 160, 58, 212, 174, 150, 248,
    71, 171, 148, 250, 39, 116, 151, 119, 15, 137, 172, 146, 0, 65, 96, 253, 208, 155, 120, 170, 9,
    147, 4, 134, 108, 158, 199, 106, 108, 216, 198, 201, 5, 5, 56, 1, 18, 56, 133, 156, 199, 17,
    11,
];

fn jq_shard() -> Shard {
    let resolution = fs::read("tests/fixtures/jq-1.8.2/resolution.json").unwrap();
    let bundle = generate_install(vec![InstallRecord {
        resolution: serde_json::from_slice(&resolution).unwrap(),
        narinfo_sha256: "a5eb58bdb04e11ea5282252fa870c658e968b069d8ba739f8f12af201499f292".into(),
        max_prefix_bytes: 50,
    }])
    .unwrap();
    let manifest = Manifest::verify(&bundle.manifest, &JQ_SIGNATURE, &PUBLIC).unwrap();
    manifest
        .open("jq", "x86_64-linux", bundle.shards.values().next().unwrap())
        .unwrap()
}

fn jq(shard: &Shard) -> Output<'_> {
    select(shard, "jq", "x86_64-linux", "jq", ["1.8.2"], "bin").unwrap()
}

#[test]
fn offline_jq_closure_supplies_signed_planner_inputs() {
    let shard = jq_shard();
    let output = jq(&shard);
    let mut seen = BTreeSet::new();
    let objects = output
        .resolve(&Client::default(), |key| {
            assert!(key.ends_with(".narinfo") && seen.insert(key.to_owned()));
            fs::File::open(Path::new(CACHE).join(key))
        })
        .unwrap();
    assert_eq!(seen.len(), 7);
    assert_eq!(objects.len(), 7);
    let root = &output.record().resolution.store_path;
    assert_eq!(&objects[0].store_path, root);
    let entries: Vec<_> = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: Some(0),
        })
        .collect();
    let inventory = Inventory {
        complete: true,
        entries: &entries,
        roots: &[Root {
            kind: RootKind::Pin,
            store_path: root,
            nar_hash: &objects[0].nar_hash,
        }],
    };
    let result = plan(&inventory, 100, 10).unwrap();
    assert_eq!(result.retained_nar_bytes, 39_444_008);
    assert_eq!(result.candidate_nar_bytes, 0);
}

#[test]
fn valid_cache_signature_cannot_replace_the_exact_root_pin() {
    let shard = jq_shard();
    let output = jq(&shard);
    let root = &output.record().resolution.store_path;
    let key = crate::narinfo_path(root).unwrap();
    let mut bytes = fs::read(Path::new(CACHE).join(&key)).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    let error = output
        .resolve(&Client::default(), |requested| {
            assert_eq!(requested, key);
            Ok(bytes.as_slice())
        })
        .unwrap_err();
    assert!(error.to_string().contains("root narinfo does not match"));
}

#[test]
fn transitive_metadata_must_be_present_and_authentic() {
    let shard = jq_shard();
    for missing in [true, false] {
        let error = jq(&shard)
            .resolve(&Client::default(), |key| {
                let mut text = fs::read_to_string(Path::new(CACHE).join(key))?;
                if key == LIBIDN2 {
                    if missing {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    text = text.replace("NarSize: 372320", "NarSize: 372321");
                }
                Ok(io::Cursor::new(text))
            })
            .unwrap_err();
        match error {
            InstallError::Cache(mise_pkg_store::Error::Fetch { key, source }) if missing => {
                assert_eq!(key, LIBIDN2);
                assert_eq!(source.kind(), io::ErrorKind::NotFound);
            }
            InstallError::Cache(mise_pkg_store::Error::Metadata { path, .. }) if !missing => {
                assert_eq!(crate::narinfo_path(&path).unwrap(), LIBIDN2);
            }
            other => panic!("unexpected error: {other}"),
        }
    }
}

#[test]
fn oversized_root_stops_after_one_excess_byte() {
    let shard = jq_shard();
    let mut stream = io::repeat(0).take(128 * 1024);
    let mut reader = Some(&mut stream);
    let error = jq(&shard)
        .resolve(&Client::default(), |_| Ok(reader.take().unwrap()))
        .unwrap_err();
    assert!(error.to_string().contains("root narinfo does not match"));
    assert_eq!(stream.limit(), 64 * 1024 - 1);
}
