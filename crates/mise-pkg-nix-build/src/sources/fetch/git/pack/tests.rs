use super::*;
use crate::sources::fetch::git::tests::{fixture, pack};
use flate2::{Compression, write::ZlibEncoder};
use std::io::Write;

const LIMITS: Limits = Limits {
    objects: 1000,
    inflated: 1 << 20,
};

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// A pack of raw entries: (type code, header size, payload before zlib, data).
fn raw_pack(entries: &[(u8, usize, Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"PACK".to_vec();
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (kind, size, prefix, data) in entries {
        assert!(*size < 16);
        out.push((kind << 4) | *size as u8);
        out.extend_from_slice(prefix);
        out.extend(zlib(data));
    }
    let checksum = Sha1::digest(&out);
    out.extend_from_slice(&checksum);
    out
}

// Entry type codes in pack order.
fn entry_types(pack: &[u8]) -> Vec<u8> {
    let mut cursor = Cursor {
        bytes: &pack[..pack.len() - 20],
        pos: 12,
    };
    let mut budget = Budget(usize::MAX);
    let mut types = Vec::new();
    while cursor.pos < cursor.bytes.len() {
        let (kind, size) = cursor.header().unwrap();
        match kind {
            6 => {
                let _ = cursor.offset().unwrap();
            }
            7 => {
                let _ = cursor.take(20).unwrap();
            }
            _ => {}
        }
        cursor.inflate(size, &mut budget).unwrap();
        types.push(kind);
    }
    types
}

#[test]
fn resolves_offset_and_reference_deltas() {
    let fixture = fixture();
    let ids = fixture.repo.snapshot(fixture.rev);
    let plain = parse(&pack(&fixture.repo, &ids, false), LIMITS).unwrap();
    let packed = pack(&fixture.repo, &ids, true);
    let types = entry_types(&packed);
    assert!(types.contains(&6) && types.contains(&7), "{types:?}");
    let deltas = parse(&packed, LIMITS).unwrap();
    for id in &ids {
        assert_eq!(plain.get(id), deltas.get(id));
        let (kind, data) = deltas.get(id).unwrap();
        assert_eq!(object_id(kind, data), *id);
    }
    assert_eq!(deltas.get(&fixture.rev).unwrap().0, Kind::Commit);
}

#[test]
fn resolves_a_reference_delta_before_its_base() {
    let base = b"hello world\n".to_vec();
    let base_id = object_id(Kind::Blob, &base);
    // Copy all twelve bytes, then insert "!".
    let delta = vec![12, 13, 0x90, 12, 1, b'!'];
    let pack = raw_pack(&[
        (7, delta.len(), base_id.to_vec(), delta),
        (3, base.len(), Vec::new(), base),
    ]);
    let objects = parse(&pack, LIMITS).unwrap();
    let target = b"hello world\n!";
    assert_eq!(
        objects.get(&object_id(Kind::Blob, target)),
        Some((Kind::Blob, &target[..]))
    );
}

#[test]
fn rejects_thin_or_damaged_packs() {
    let delta = vec![1, 1, 1, b'x'];
    let thin = raw_pack(&[(7, delta.len(), [7; 20].to_vec(), delta)]);
    assert_eq!(
        parse(&thin, LIMITS).err().unwrap().to_string(),
        "git pack delta base is missing"
    );

    let blob = raw_pack(&[(3, 5, Vec::new(), b"hello".to_vec())]);
    assert!(parse(&blob, LIMITS).is_ok());
    // The declared size must match the stream.
    let short = raw_pack(&[(3, 4, Vec::new(), b"hello".to_vec())]);
    assert!(parse(&short, LIMITS).is_err());
    let long = raw_pack(&[(3, 6, Vec::new(), b"hello".to_vec())]);
    assert!(parse(&long, LIMITS).is_err());
    // The checksum covers every byte.
    let mut flipped = blob.clone();
    flipped[13] ^= 1;
    assert!(parse(&flipped, LIMITS).is_err());
    // An offset delta must point at an earlier entry.
    let delta = vec![1, 1, 1, b'x'];
    let forward = raw_pack(&[
        (3, 1, Vec::new(), b"a".to_vec()),
        (6, delta.len(), vec![0x7f], delta),
    ]);
    assert!(parse(&forward, LIMITS).is_err());

    let mut limits = LIMITS;
    limits.inflated = 4;
    assert!(
        parse(&blob, limits)
            .err()
            .unwrap()
            .to_string()
            .contains("inflated size limit")
    );
    limits = LIMITS;
    limits.objects = 0;
    assert!(parse(&blob, limits).is_err());
}

#[test]
fn applies_deltas_strictly() {
    let mut budget = Budget(1 << 20);
    let base: Vec<u8> = (0..=255u8).cycle().take(0x10000).collect();
    // A copy with no size bytes copies 0x10000 bytes.
    let delta = [0x80, 0x80, 0x04, 0x80, 0x80, 0x04, 0x80];
    assert_eq!(apply(&base, &delta, &mut budget).unwrap(), base);
    let small = b"abcdef";
    for (delta, reason) in [
        (&[5, 1, b'x'][..], "base size mismatch"),
        (&[6, 2, 0x91, 5, 2][..], "outside its base"),
        (&[6, 1, 0][..], "reserved"),
        (&[6, 2, 1, b'x'][..], "result size mismatch"),
        (&[6, 1, 2, b'x', b'y'][..], "result size mismatch"),
        (&[6, 1, 3, b'x'][..], "truncated"),
    ] {
        let err = apply(small, delta, &mut budget).unwrap_err();
        assert!(err.to_string().contains(reason), "{reason}: {err}");
    }
    let mut budget = Budget(3);
    assert!(apply(small, &[6, 4, 0x90, 4], &mut budget).is_err());
}

#[test]
fn resolves_a_long_reference_chain_in_reverse_order() {
    // Each object appends one byte to the previous one. Write the deltas
    // newest first and their whole base last.
    let versions: Vec<Vec<u8>> = (0..20).map(|n| vec![b'a'; n + 1]).collect();
    let mut entries = Vec::new();
    for pair in versions.windows(2).rev() {
        let (base, target) = (&pair[0], &pair[1]);
        let delta = vec![
            base.len() as u8,
            target.len() as u8,
            0x90,
            base.len() as u8,
            1,
            b'a',
        ];
        entries.push((7, delta.len(), object_id(Kind::Blob, base).to_vec(), delta));
    }
    entries.push((3, 1, Vec::new(), versions[0].clone()));
    let objects = parse(&raw_pack(&entries), LIMITS).unwrap();
    for version in &versions {
        assert_eq!(
            objects.get(&object_id(Kind::Blob, version)),
            Some((Kind::Blob, version.as_slice()))
        );
    }
}
