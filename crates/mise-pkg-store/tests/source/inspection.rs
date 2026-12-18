use super::{FLAKE, LargeSource, REGULAR, TarballLimits, pin, tree};
use mise_pkg_store::source::ReadNarError;
use std::io::{self, Read};

#[test]
fn metadata_matches_borrowed_index_and_selection_is_exact() {
    let nar = tree(false, b"payload", b"lib");
    let full = LargeSource::verify(&nar, REGULAR).unwrap();
    let limits = TarballLimits {
        nar_bytes: nar.len(),
        entries: 6,
    };
    let index = limits
        .inspect_nar(
            nar.as_slice(),
            REGULAR,
            Some(("lib/flake.nix", FLAKE.len())),
        )
        .unwrap();
    assert_eq!(index.nar_hash(), REGULAR);
    assert_eq!(index.nar_size(), nar.len());
    assert_eq!(index.entries(), full.entries().count());
    for dir in ["", "alias", "lib"] {
        assert_eq!(
            index.directory_len(dir).unwrap(),
            full.read_dir(dir).unwrap().count()
        );
    }
    assert!(!index.is_directory("alias"));
    assert!(index.is_directory("lib"));
    for file in ["run", "data", "alias/flake.nix", "lib/flake.nix"] {
        assert_eq!(
            index.file_info(file).unwrap(),
            (
                full.resolve(file).unwrap().0,
                full.file(file).unwrap().len()
            )
        );
    }
    assert_eq!(index.into_file().unwrap(), FLAKE);
    for path in [
        "lib",
        "alias",
        "alias/flake.nix",
        "run/x",
        "../lib/flake.nix",
    ] {
        assert!(
            limits
                .inspect_nar(nar.as_slice(), REGULAR, Some((path, 128)))
                .is_err()
        );
    }
    assert!(
        limits
            .inspect_nar(nar.as_slice(), REGULAR, Some(("absent", 0)))
            .unwrap()
            .into_file()
            .is_none()
    );
}

#[test]
fn complete_stream_and_limits_apply_before_returning_a_file() {
    let nar = tree(false, b"payload", b"lib");
    let select = Some(("lib/flake.nix", FLAKE.len()));
    let limits = TarballLimits {
        nar_bytes: nar.len(),
        entries: 6,
    };
    assert!(
        limits
            .inspect_nar(
                nar.as_slice(),
                REGULAR,
                Some(("lib/flake.nix", FLAKE.len() - 1))
            )
            .is_err()
    );
    assert!(
        TarballLimits {
            entries: 5,
            ..limits
        }
        .inspect_nar(nar.as_slice(), REGULAR, select)
        .is_err()
    );
    let mut extra = nar.clone();
    extra.extend([0; 123]);
    let mut input = extra.as_slice();
    assert!(limits.inspect_nar(&mut input, REGULAR, select).is_err());
    assert_eq!(input.len(), 122);
    assert!(
        TarballLimits {
            nar_bytes: nar.len() - 1,
            ..limits
        }
        .inspect_nar(nar.as_slice(), REGULAR, select)
        .is_err()
    );
    let mut pad = nar.clone();
    pad[21] = 1;
    for bad in [pad, nar[..nar.len() - 1].to_vec(), extra] {
        assert!(
            TarballLimits::default()
                .inspect_nar(bad.as_slice(), &pin(&bad), select)
                .is_err()
        );
    }
    let changed = tree(false, b"changed", b"lib");
    assert!(
        limits
            .inspect_nar(changed.as_slice(), REGULAR, select)
            .is_err()
    );

    struct Failure;
    impl Read for Failure {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::InvalidData.into())
        }
    }
    let result = limits.inspect_nar(nar.as_slice().chain(Failure), REGULAR, select);
    assert!(
        matches!(result, Err(ReadNarError::Read(err)) if err.kind() == io::ErrorKind::InvalidData)
    );
    assert!(matches!(
        limits.inspect_nar(&nar[..nar.len() - 1], REGULAR, select),
        Err(ReadNarError::Invalid(_))
    ));
}

#[test]
fn link_expansion_stays_inside_the_verified_tree() {
    for target in [
        b"/lib".as_slice(),
        b"../lib",
        b"alias",
        b"lib//x",
        b"lib\\file",
    ] {
        let nar = tree(false, b"payload", target);
        let index = TarballLimits::default()
            .inspect_nar(nar.as_slice(), &pin(&nar), None)
            .unwrap();
        assert!(index.directory_len("alias").is_err());
        assert!(index.file_info("alias/flake.nix").is_err());
    }
}
