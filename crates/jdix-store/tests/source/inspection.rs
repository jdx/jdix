use super::{EXEC, FLAKE, LargeSource, REGULAR, TarballLimits, pin, tree};
use jdix_store::source::ReadNarError;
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

fn invalid_kind(result: Result<jdix_store::source::SourceIndex, ReadNarError>) -> io::ErrorKind {
    match result.err().expect("the archive must be refused") {
        ReadNarError::Invalid(err) => err.kind(),
        ReadNarError::Read(err) => panic!("not the reader: {err}"),
    }
}

struct Failure;
impl Read for Failure {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

#[test]
fn an_archive_over_the_byte_budget_is_too_large_by_any_amount() {
    let inspect = |nar: &[u8], nar_bytes, select| {
        let limits = TarballLimits {
            nar_bytes,
            ..TarballLimits::default()
        };
        invalid_kind(limits.inspect_nar(nar, &pin(nar), select))
    };
    let nar = tree(false, b"payload", b"lib");
    for budget in 0..nar.len() {
        for select in [None, Some(("lib/flake.nix", 128))] {
            assert_eq!(
                inspect(&nar, budget, select),
                io::ErrorKind::FileTooLarge,
                "{budget}"
            );
        }
    }
    // One file is longer than the budget and than the read buffer.
    let large = tree(false, &[b'x'; 200_000], b"lib");
    for budget in [1000, 65_535, 65_536, 131_071, large.len() - 2] {
        assert_eq!(
            inspect(&large, budget, None),
            io::ErrorKind::FileTooLarge,
            "{budget}"
        );
    }

    // Malformed data ahead of the limit is what stops the pass. The bytes
    // that the limit cuts off are already buffered here, but not decoded.
    let mut bad = nar.clone();
    bad[21] = 1;
    for budget in 23..bad.len() {
        assert_eq!(
            inspect(&bad, budget, None),
            io::ErrorKind::InvalidData,
            "{budget}"
        );
    }
    // A file that claims more than the budget and then ends early is not
    // over it.
    let mut short = tree(false, b"", b"lib");
    let at = short.len() - 56;
    assert_eq!(short[at..at + 8], [0; 8]);
    short[at..at + 8].copy_from_slice(&(1u64 << 40).to_le_bytes());
    assert_eq!(
        inspect(&short, short.len(), None),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        inspect(&short, short.len() - 1, None),
        io::ErrorKind::FileTooLarge
    );

    // A reader that fails before the limit keeps its own error.
    let limits = TarballLimits {
        nar_bytes: 200,
        ..TarballLimits::default()
    };
    assert!(matches!(
        limits.inspect_nar(nar[..200].chain(Failure), REGULAR, None),
        Err(ReadNarError::Read(_))
    ));
}

#[test]
fn an_archive_over_the_entry_budget_still_has_to_match() {
    let nar = tree(false, b"payload", b"lib");
    let limits = TarballLimits {
        nar_bytes: nar.len(),
        entries: 5,
    };
    let inspect = |limits: TarballLimits, nar: &[u8], pin: &str| {
        invalid_kind(limits.inspect_nar(nar, pin, None))
    };
    for entries in 0..6 {
        let limits = TarballLimits { entries, ..limits };
        assert_eq!(
            inspect(limits, &nar, REGULAR),
            io::ErrorKind::FileTooLarge,
            "{entries}"
        );
        assert_eq!(
            inspect(limits, &nar, EXEC),
            io::ErrorKind::InvalidData,
            "{entries}"
        );
    }
    let smaller = TarballLimits {
        nar_bytes: nar.len() - 9,
        ..limits
    };
    assert_eq!(inspect(smaller, &nar, REGULAR), io::ErrorKind::FileTooLarge);
    assert!(matches!(
        limits.inspect_nar(nar.as_slice().chain(Failure), REGULAR, None),
        Err(ReadNarError::Read(_))
    ));
}
