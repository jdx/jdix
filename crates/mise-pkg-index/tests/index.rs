use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{
    Error, Flake, InstallRecord, Manifest, Resolution, generate, generate_install,
    generate_install_with_preference,
};
use sha2::{Digest, Sha256};

fn row(version: &str, output: &str) -> Resolution {
    Resolution {
        tool: "demo".into(),
        system: "aarch64-linux".into(),
        attr: "pkgs.demo".into(),
        version: version.into(),
        output: output.into(),
        flake: Flake::Github {
            owner: "example".into(),
            repo: "packages".into(),
            rev: "a".repeat(40),
        },
        store_path: format!("/nix/store/{}-demo-{output}", "0".repeat(32)),
    }
}

fn signed(bytes: &[u8]) -> Result<Manifest, Error> {
    let key = SigningKey::from_bytes(&[42; 32]);
    Manifest::verify(
        bytes,
        &key.sign(bytes).to_bytes(),
        &key.verifying_key().to_bytes(),
    )
}

fn root(version: &str) -> InstallRecord {
    InstallRecord {
        resolution: row(version, "bin"),
        narinfo_sha256: "ab".repeat(32),
        max_prefix_bytes: 48,
    }
}

#[test]
fn generation_is_independent_of_input_and_provider_order() {
    let mut other = row("edge", "bin");
    other.system = "x86_64-linux".into();
    let mut rows = vec![
        other,
        row("edge", "bin"),
        row("2024.01", "bin"),
        row("edge", "dev"),
    ];
    let bundle = generate(rows.clone()).unwrap();
    rows.reverse();
    assert_eq!(generate(rows).unwrap(), bundle);
    assert_eq!(bundle.shards.len(), 2);
    let manifest = signed(&bundle.manifest).unwrap();
    let digest = manifest.digest("demo", "aarch64-linux").unwrap();
    let bytes = &bundle.shards[digest];
    assert!(matches!(
        manifest.open("demo", "x86_64-linux", bytes),
        Err(Error::Digest)
    ));
    let shard = manifest.open("demo", "aarch64-linux", bytes).unwrap();
    let attr = "pkgs.demo";
    assert_eq!(shard.versions(attr).count(), 2);
    for order in [["edge", "2024.01"], ["2024.01", "edge"]] {
        assert_eq!(
            shard.select(attr, order, &["bin"]).unwrap()[0].version,
            order[0]
        );
        let both = shard.select(attr, order, &["dev", "bin"]).unwrap();
        assert_eq!(both, [&row("edge", "dev"), &row("edge", "bin")]);
    }
    assert!(shard.select(attr, ["2024.01"], &["dev"]).is_none());
    assert!(shard.select(attr, ["edge"], &[]).is_none());
}

#[test]
fn reject_ambiguous_or_unpinned_rows() {
    let bin = row("edge", "bin");
    let mut dev = row("edge", "dev");
    let Flake::Github { rev, .. } = &mut dev.flake;
    *rev = "b".repeat(40);
    assert!(generate(vec![bin.clone(), dev]).is_err());
    assert!(generate(vec![bin.clone(), bin.clone()]).is_err());
    let mut nested = bin.clone();
    nested.store_path.push_str("/bin");
    assert!(generate(vec![nested]).is_err());
    let mut unpinned = bin;
    let Flake::Github { rev, .. } = &mut unpinned.flake;
    *rev = "main".into();
    assert!(generate(vec![unpinned]).is_err());
}

#[test]
fn verify_before_parsing() {
    let bundle = generate(vec![row("edge", "bin")]).unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let signature = key.sign(&bundle.manifest).to_bytes();
    let wrong = SigningKey::from_bytes(&[43; 32]);
    assert!(matches!(
        Manifest::verify(
            &bundle.manifest,
            &signature,
            &wrong.verifying_key().to_bytes()
        ),
        Err(Error::Signature)
    ));
    assert!(matches!(
        Manifest::verify(b"invalid", &signature, &key.verifying_key().to_bytes()),
        Err(Error::Signature)
    ));
    let manifest = signed(&bundle.manifest).unwrap();
    assert!(matches!(
        manifest.open("demo", "aarch64-linux", b"invalid"),
        Err(Error::Digest)
    ));
    assert!(matches!(
        manifest.open("other", "aarch64-linux", b"invalid"),
        Err(Error::Missing)
    ));
}

#[test]
fn reject_signed_but_inconsistent_indexes() {
    let bundle = generate(vec![row("edge", "bin")]).unwrap();
    let mut doc: serde_json::Value = serde_json::from_slice(&bundle.manifest).unwrap();
    let entry = doc["shards"][0].clone();
    doc["shards"][0]["tool"] = "other".into();
    let manifest = signed(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let bytes = bundle.shards.values().next().unwrap();
    assert!(matches!(
        manifest.open("other", "aarch64-linux", bytes),
        Err(Error::InvalidShard { .. })
    ));
    doc["shards"] = serde_json::json!([entry, entry]);
    assert!(matches!(
        signed(&serde_json::to_vec(&doc).unwrap()),
        Err(Error::Manifest)
    ));
    doc["shards"] = serde_json::json!([entry]);
    doc["format"] = "future".into();
    assert!(matches!(
        signed(&serde_json::to_vec(&doc).unwrap()),
        Err(Error::Manifest)
    ));
}

#[test]
fn installer_requires_pins_and_uses_provider_order() {
    let bundle = generate_install(vec![root("edge"), root("2024.01")]).unwrap();
    assert_eq!(
        generate_install(vec![root("2024.01"), root("edge")]).unwrap(),
        bundle
    );
    let open = |bundle: &mise_pkg_index::Bundle| {
        signed(&bundle.manifest)
            .unwrap()
            .open(
                "demo",
                "aarch64-linux",
                bundle.shards.values().next().unwrap(),
            )
            .unwrap()
    };
    let shard = open(&bundle);
    assert_eq!(shard.preferred_install().unwrap(), None);
    let singleton = open(&generate_install(vec![root("edge")]).unwrap());
    assert_eq!(singleton.preferred_install().unwrap(), Some(&root("edge")));
    for order in [["edge", "2024.01"], ["2024.01", "edge"]] {
        assert_eq!(
            shard.select_install("pkgs.demo", order, "bin").unwrap(),
            Some(&root(order[0]))
        );
    }
    assert!(
        shard
            .select_install("pkgs.demo", ["edge"], "dev")
            .unwrap()
            .is_none()
    );
    let legacy = open(&generate(vec![row("edge", "bin")]).unwrap());
    assert_eq!(
        legacy.lookup("pkgs.demo", "edge", "bin"),
        shard.lookup("pkgs.demo", "edge", "bin")
    );
    assert!(matches!(
        legacy.select_install("pkgs.demo", ["edge"], "bin"),
        Err(Error::MissingInstallMetadata)
    ));
    assert!(matches!(
        legacy.preferred_install(),
        Err(Error::MissingInstallMetadata)
    ));

    let mut invalid = root("edge");
    invalid.max_prefix_bytes = invalid.resolution.store_path.len() - 1;
    assert!(generate_install(vec![invalid]).is_err());
    let mut invalid = root("edge");
    invalid.narinfo_sha256 = "ab".repeat(31);
    assert!(generate_install(vec![invalid]).is_err());
}

#[test]
fn a_signed_preference_selects_one_opaque_record() {
    let preferred = root("lts/edge");
    let historical = root("2024.01");
    let mut other_system = root("lts/edge");
    other_system.resolution.system = "x86_64-linux".into();
    let records = vec![preferred.clone(), other_system, historical.clone()];
    let mark_preferred = |record: &InstallRecord| record == &preferred;
    let plain = generate_install(records.clone()).unwrap();
    let signed_preference =
        generate_install_with_preference(records.clone(), mark_preferred).unwrap();
    assert_eq!(
        signed_preference,
        generate_install_with_preference(records.into_iter().rev().collect(), mark_preferred)
            .unwrap()
    );

    let plain_manifest = signed(&plain.manifest).unwrap();
    let manifest = signed(&signed_preference.manifest).unwrap();
    assert_eq!(
        plain_manifest.digest("demo", "x86_64-linux"),
        manifest.digest("demo", "x86_64-linux")
    );
    let old_digest = plain_manifest.digest("demo", "aarch64-linux").unwrap();
    let new_digest = manifest.digest("demo", "aarch64-linux").unwrap();
    assert_ne!(old_digest, new_digest);
    assert!(matches!(
        manifest.open("demo", "aarch64-linux", &plain.shards[old_digest]),
        Err(Error::Digest)
    ));
    let shard = manifest
        .open(
            "demo",
            "aarch64-linux",
            &signed_preference.shards[new_digest],
        )
        .unwrap();
    assert_eq!(shard.preferred_install().unwrap(), Some(&preferred));
    assert_eq!(
        shard
            .select_install("pkgs.demo", ["2024.01", "lts/edge"], "bin")
            .unwrap(),
        Some(&historical)
    );
}

#[test]
fn reject_invalid_signed_preferences() {
    let records = vec![root("2024.01"), root("lts/edge")];
    assert!(matches!(
        generate_install_with_preference(records.clone(), |_| true),
        Err(Error::InvalidShard { .. })
    ));

    let bundle = generate_install(records.clone()).unwrap();
    let open = |rows: serde_json::Value| {
        let bytes = serde_json::to_vec(&rows).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&bundle.manifest).unwrap();
        doc["shards"][0]["sha256"] = hex::encode(Sha256::digest(&bytes)).into();
        signed(&serde_json::to_vec(&doc).unwrap())
            .unwrap()
            .open("demo", "aarch64-linux", &bytes)
    };
    assert!(matches!(
        open(serde_json::json!([
            {"preferred": records[0]},
            {"preferred": records[1]}
        ])),
        Err(Error::InvalidShard { .. })
    ));
    assert!(matches!(
        open(serde_json::json!([
            {"preferred": records[0], "unexpected": true}
        ])),
        Err(Error::Json(_))
    ));
}
