use super::*;
use crate::SubstitutionReceipt;

impl Fixture {
    pub(super) fn record(&self) -> Result<Option<(Report, SubstitutionReceipt)>, BuildError> {
        ClosurePlan::substitute_recorded(
            &self.closure,
            "bin",
            &self.client,
            &self.store,
            &self.prefix,
            &self.prefix,
            |key| self.fetch(key),
        )
    }

    pub(super) fn supports_reuse(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

            let id = StatxFlags::MNT_ID;
            if !statx(CWD, &self.prefix, AtFlags::SYMLINK_NOFOLLOW, id)
                .is_ok_and(|info| info.stx_mask & id.bits() != 0)
            {
                return false;
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return rustix::fs::llistxattr(&self.prefix, &mut [0; 1][..]) == Ok(0);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    fn replay(&self, receipt: &mut SubstitutionReceipt) -> Result<Report, BuildError> {
        receipt.replay(
            &self.closure,
            "bin",
            &self.client,
            &self.store,
            &self.prefix,
            &self.prefix,
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn verify(&self, receipt: &SubstitutionReceipt) -> Result<Report, BuildError> {
        receipt.verify_relocated(
            &self.closure,
            "bin",
            &self.client,
            &self.store,
            &self.prefix,
        )
    }

    fn cold_install(&mut self) -> (Report, SubstitutionReceipt) {
        self.add_root(RUNTIME.as_bytes(), false);
        self.add(RUNTIME, "", b"42", false);
        let (report, receipt) = self.record().unwrap().unwrap();
        self.files.clear();
        self.prefix.set_file_name("offline");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&self.prefix)
            .unwrap();
        (report, receipt)
    }
}

#[test]
fn rechecks_the_verbatim_store_and_relocates_for_a_second_prefix() {
    let mut fixture = Fixture::new();
    assert!(fixture.record().unwrap().is_none());
    let (cold, receipt) = fixture.cold_install();
    let encoded = serde_json::to_vec(&receipt).unwrap();
    drop(receipt);
    let warm = fixture
        .replay(&mut serde_json::from_slice(&encoded).unwrap())
        .unwrap();
    assert_eq!(warm.objects.len(), 2);
    for (a, b) in cold.objects.iter().zip(&warm.objects) {
        assert_eq!(a.source, b.source);
        assert_ne!(a.path, b.path);
    }
    assert_ne!(cold.objects[0].tree_sha256, warm.objects[0].tree_sha256);
    for report in [cold, warm] {
        assert_eq!(
            fs::read_to_string(report.objects[0].path.join("file")).unwrap(),
            report.objects[1].path.to_str().unwrap()
        );
    }
}

#[test]
fn offline_replay_rejects_wrong_selection_missing_metadata_and_invalid_signatures() {
    let mut fixture = Fixture::new();
    let (_, mut receipt) = fixture.cold_install();
    let wrong = receipt.replay(
        &fixture.closure,
        "out",
        &fixture.client,
        &fixture.store,
        &fixture.prefix,
        &fixture.prefix,
    );
    assert!(matches!(wrong, Err(Invalid(_))));
    let mut raw = serde_json::to_value(&receipt).unwrap();
    let key = format!("{}.narinfo", &RUNTIME[STORE.len()..][..32]);
    let info = raw["narinfos"]
        .as_object_mut()
        .unwrap()
        .remove(&key)
        .unwrap();
    assert!(matches!(
        fixture.replay(&mut serde_json::from_value(raw.clone()).unwrap()),
        Err(BuildError::Cache(_))
    ));
    raw["narinfos"][key] = info
        .as_str()
        .unwrap()
        .replace("Sig: test:", "Sig: other:")
        .into();
    assert!(matches!(
        fixture.replay(&mut serde_json::from_value(raw).unwrap()),
        Err(BuildError::Cache(_))
    ));
    assert!(fixture.prefix.read_dir().unwrap().next().is_none());
}

#[test]
fn missing_or_corrupt_tree_cannot_be_replaced_by_a_receipt() {
    let mut fixture = Fixture::new();
    let (_, mut receipt) = fixture.cold_install();
    let runtime = fixture.store.join(RUNTIME.trim_start_matches(STORE));
    let file = runtime.join("file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, "43").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        fixture.replay(&mut receipt),
        Err(BuildError::Cache(_))
    ));
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&runtime).unwrap();
    assert!(matches!(
        fixture.replay(&mut receipt),
        Err(BuildError::Cache(_))
    ));
    assert!(fixture.prefix.read_dir().unwrap().next().is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn existing_substitution_requires_the_selection_signed_metadata_and_original_trees() {
    let mut fixture = Fixture::new();
    fixture.add_root(RUNTIME.as_bytes(), false);
    fixture.add(RUNTIME, "", b"42", false);
    let (report, receipt) = fixture.record().unwrap().unwrap();
    fixture.files.clear();
    let encoded = serde_json::to_vec(&receipt).unwrap();
    let mut receipt: SubstitutionReceipt = serde_json::from_slice(&encoded).unwrap();
    let verified = fixture.verify(&receipt);
    if fixture.supports_reuse() {
        assert_eq!(verified.unwrap(), report);
    } else {
        assert!(verified.is_err());
    }
    assert!(fixture.replay(&mut receipt).is_err());
    let verify = |name, client: &Client, prefix: &Path| {
        receipt.verify_relocated(&fixture.closure, name, client, &fixture.store, prefix)
    };
    assert!(matches!(
        verify("out", &fixture.client, &fixture.prefix),
        Err(Invalid(_))
    ));
    assert!(verify("bin", &Client::default(), &fixture.prefix).is_err());
    assert!(verify("bin", &fixture.client, &fixture.store).is_err());
    let mut raw = serde_json::to_value(&receipt).unwrap();
    let key = format!("{}.narinfo", &RUNTIME[STORE.len()..][..32]);
    raw["narinfos"][&key] = raw["narinfos"][&key]
        .as_str()
        .unwrap()
        .replace("Sig: test:", "Sig: other:")
        .into();
    assert!(matches!(
        fixture.verify(&serde_json::from_value(raw).unwrap()),
        Err(BuildError::Cache(_))
    ));

    let runtime = fixture.store.join(RUNTIME.trim_start_matches(STORE));
    let file = runtime.join("file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, "43").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        fixture.verify(&receipt),
        Err(BuildError::Cache(_))
    ));
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&runtime).unwrap();
    assert!(matches!(
        fixture.verify(&receipt),
        Err(BuildError::Cache(_))
    ));
    assert!(!runtime.exists());
    report.verify_at(&fixture.prefix).unwrap();
}

// Another mise-pkg version writes other bytes. Its prefix is replayed, not
// reported as damaged, and the replay records this version.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_prefix_from_another_transform_version_is_replayed() {
    use mise_pkg_relocate::TRANSFORM_VERSION;

    let mut fixture = Fixture::new();
    fixture.add_root(RUNTIME.as_bytes(), false);
    fixture.add(RUNTIME, "", b"42", false);
    let (report, receipt) = fixture.record().unwrap().unwrap();
    fixture.files.clear();
    let raw = serde_json::to_value(&receipt).unwrap();
    assert_eq!(raw["transform_version"], TRANSFORM_VERSION);
    let unsupported = |raw: serde_json::Value| {
        let receipt: SubstitutionReceipt = serde_json::from_value(raw).unwrap();
        matches!(
            fixture.verify(&receipt),
            Err(BuildError::Io(error)) if error.kind() == io::ErrorKind::Unsupported
        )
    };
    let mut older = raw.clone();
    older["transform_version"] = (TRANSFORM_VERSION - 1).into();
    assert!(unsupported(older.clone()));
    let mut unrecorded = raw.clone();
    unrecorded
        .as_object_mut()
        .unwrap()
        .remove("transform_version");
    assert!(unsupported(unrecorded));
    if !fixture.supports_reuse() {
        return;
    }
    assert_eq!(fixture.verify(&receipt).unwrap(), report);

    // A replay into a fresh prefix records this version.
    fixture.prefix.set_file_name("again");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.prefix)
        .unwrap();
    let mut receipt: SubstitutionReceipt = serde_json::from_value(older).unwrap();
    let replayed = fixture.replay(&mut receipt).unwrap();
    let raw = serde_json::to_value(&receipt).unwrap();
    assert_eq!(raw["transform_version"], TRANSFORM_VERSION);
    assert_eq!(fixture.verify(&receipt).unwrap(), replayed);

    // Other bytes at the same version are still damage.
    let file = replayed.objects[1].path.join("file");
    let directory = file.parent().unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, "43").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(matches!(
        fixture.verify(&receipt),
        Err(BuildError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
    ));
}
