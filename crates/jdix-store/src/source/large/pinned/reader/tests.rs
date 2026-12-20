use super::{BLOCK, PREFIX, ReadNarError, TarballLimits, read_large};
use crate::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind, Read};

fn archive(len: usize) -> Vec<u8> {
    let encode = |file: &[u8]| nar_from_files([("data", file, false)]).unwrap();
    let data = (0..len - encode(&[]).len())
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let nar = encode(&data);
    assert_eq!(nar.len(), len);
    nar
}

struct Short<'a> {
    input: &'a [u8],
    interrupt: bool,
    fail_at_eof: bool,
}

impl Read for Short<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() && self.fail_at_eof {
            return Err(ErrorKind::InvalidData.into());
        }
        self.interrupt = !self.interrupt;
        if self.interrupt {
            return Err(ErrorKind::Interrupted.into());
        }
        let len = buf.len().min(997);
        self.input.read(&mut buf[..len])
    }
}

#[test]
fn short_and_interrupted_reads_match_the_in_memory_verifier() {
    for size in [PREFIX, PREFIX + 3 * BLOCK, PREFIX + 3 * BLOCK + 8] {
        let nar = archive(size as usize);
        let pin = nar_hash(&nar);
        let limits = TarballLimits {
            nar_bytes: nar.len(),
            entries: 2,
        };
        let reader = Short {
            input: &nar,
            interrupt: false,
            fail_at_eof: false,
        };
        let verified = limits.read_nar(reader, &pin).unwrap();
        let expected = limits.verify_nar(nar, &pin).unwrap();
        assert_eq!(verified.nar().unwrap(), expected.nar().unwrap());
        assert_eq!(verified.entries(), expected.entries());
    }
}

#[test]
fn errors_after_a_full_block_and_during_the_overflow_probe_are_fatal() {
    let nar = archive((PREFIX + 2 * BLOCK) as usize);
    let pin = nar_hash(&nar);
    for max in [nar.len(), nar.len() + 1] {
        let limits = TarballLimits {
            nar_bytes: max,
            entries: 2,
        };
        let reader = Short {
            input: &nar,
            interrupt: false,
            fail_at_eof: true,
        };
        assert!(
            matches!(limits.read_nar(reader, &pin), Err(ReadNarError::Read(err)) if err.kind() == ErrorKind::InvalidData)
        );
    }
    let limits = TarballLimits {
        nar_bytes: nar.len() - 8,
        entries: 2,
    };
    let mut input = nar.as_slice();
    assert!(
        matches!(limits.read_nar(&mut input, &pin), Err(ReadNarError::Invalid(err)) if err.to_string().contains("byte budget"))
    );
    assert_eq!(input.len(), 7);
}

#[test]
fn rechecks_every_block_and_canonical_structure_even_with_a_matching_pin() {
    let mut bytes = archive((PREFIX + 3 * BLOCK + 8) as usize);
    let pin = nar_hash(&bytes);
    let limits = TarballLimits::default();
    for i in [0, PREFIX, PREFIX + BLOCK, PREFIX + 3 * BLOCK] {
        bytes[i as usize] ^= 1;
        assert!(
            matches!(limits.read_nar(&bytes[..], &pin), Err(ReadNarError::Invalid(err)) if err.to_string().contains("SHA-256 mismatch"))
        );
        bytes[i as usize] ^= 1;
    }
    let one = TarballLimits {
        entries: 1,
        ..limits
    };
    assert!(
        matches!(one.read_nar(&bytes[..], &pin), Err(ReadNarError::Invalid(err)) if err.to_string().contains("entry limit"))
    );
    bytes.push(0);
    assert!(
        matches!(limits.read_nar(&bytes[..], &nar_hash(&bytes)), Err(ReadNarError::Invalid(err)) if err.to_string().contains("trailing NAR data"))
    );
}

#[test]
fn worker_returns_only_after_hashing_the_last_partial_block() {
    // Exercise the scoped worker even on a single-CPU test runner.
    let nar = archive((PREFIX + 2 * BLOCK + 8) as usize);
    let (prefix, mut tail) = nar.split_at(PREFIX as usize);
    let mut bytes = prefix.to_vec();
    let mut hash = Sha256::new().chain_update(prefix);
    assert!(read_large(&mut tail, &mut bytes, &mut hash).unwrap());
    assert_eq!(hash.finalize(), Sha256::digest(&nar));
    assert_eq!(bytes, nar);
}
