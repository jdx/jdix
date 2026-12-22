//! A dynamic string table that starts in one loadable segment and goes on in
//! the next, as `patchelf` leaves it when the first segment is full.

use super::{jq, support};
use crate::{Report, binary, paths::Paths};
use std::io::{ErrorKind, Result};
use std::path::Path;

/// Where the synthetic files keep their strings. The run path crosses `CUT`.
const STRTAB: u64 = 0x300;
const CUT: u64 = 0x320;
const FILE_SIZE: u64 = 0x400;

/// A program header: type, file offset, address, file size and memory size.
type Segment = (u32, u64, u64, u64, u64);

const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;

/// Replace the segment that maps the whole file with `loads`, whose
/// addresses count from the segment's.
fn file(wide: bool, path: &str, loads: &[Segment]) -> Vec<u8> {
    let (mut bytes, headers, size, count) = if wide {
        (support::elf(path, path), 64, 56, 56)
    } else {
        (support::elf32(path, path), 52, 32, 44)
    };
    let base = if wide {
        u64::from_le_bytes(bytes[headers + 16..headers + 24].try_into().unwrap())
    } else {
        u32::from_le_bytes(bytes[headers + 8..headers + 12].try_into().unwrap()).into()
    };
    let last = headers + 3 * size;
    for (i, &(kind, offset, addr, len, memory)) in loads.iter().enumerate() {
        let at = if i == 0 {
            headers
        } else {
            last + (i - 1) * size
        };
        let addr = base + addr;
        let header: Vec<u8> = if wide {
            let words = [offset, addr, addr, len, memory, 1];
            let flags = [kind.to_le_bytes(), 4_u32.to_le_bytes()].concat();
            let words = words.into_iter().flat_map(u64::to_le_bytes);
            flags.into_iter().chain(words).collect()
        } else {
            let words = [offset, addr, addr, len, memory, 4, 1];
            let words = words.map(|word| u32::try_from(word).unwrap());
            let words = words.into_iter().flat_map(u32::to_le_bytes);
            kind.to_le_bytes().into_iter().chain(words).collect()
        };
        bytes[at..at + size].copy_from_slice(&header);
    }
    bytes[count] = u8::try_from(2 + loads.len()).unwrap();
    bytes
}

fn rewrite(bytes: &mut [u8]) -> Result<Report> {
    let paths = Paths::new(Path::new("/home/user/.p"), &jq()).unwrap();
    let mut report = Report::default();
    assert!(!binary::rewrite(bytes, &paths, &mut report)?);
    Ok(report)
}

const FIRST: Segment = (PT_LOAD, 0, 0, CUT, CUT);
const REST: u64 = FILE_SIZE - CUT;
const SECOND: Segment = (PT_LOAD, CUT, CUT, REST, REST);

#[test]
fn a_string_table_may_go_on_in_the_next_segment() {
    let objects = jq();
    let source = &objects[0].store_path;
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let local = paths.by_source[source].display().to_string();
    assert!(STRTAB + 1 < CUT && STRTAB + 1 + source.len() as u64 > CUT);
    let three = [
        FIRST,
        (PT_LOAD, CUT, CUT, 8, 8),
        (PT_LOAD, CUT + 8, CUT + 8, REST - 8, REST - 8),
    ];
    // Memory after the last piece's file bytes does not matter.
    let zeroed = [FIRST, (PT_LOAD, CUT, CUT, REST, REST + 0x1000)];
    for wide in [true, false] {
        for loads in [&[FIRST, SECOND][..], &three, &zeroed] {
            let mut bytes = file(wide, source, loads);
            assert_eq!(rewrite(&mut bytes).unwrap().elf_files_changed, 1);
            assert_eq!(bytes, file(wide, &local, loads));
        }
    }
}

#[test]
fn a_string_table_must_be_one_range_in_the_file_and_in_memory() {
    let source = &jq()[0].store_path;
    let cases: [(&str, &[Segment]); 11] = [
        ("no next segment", &[FIRST]),
        ("not loadable", &[FIRST, (PT_NOTE, CUT, CUT, REST, REST)]),
        (
            "a hole in memory",
            &[FIRST, (PT_LOAD, CUT, CUT + 0x1000, REST, REST)],
        ),
        (
            "a hole in the file",
            &[FIRST, (PT_LOAD, CUT + 8, CUT, REST - 8, REST - 8)],
        ),
        (
            "an overlap in the file",
            &[FIRST, (PT_LOAD, CUT - 8, CUT, REST, REST)],
        ),
        (
            "zeroed memory after the first piece",
            &[(PT_LOAD, 0, 0, CUT, CUT + 8), SECOND],
        ),
        (
            "zeroed memory after the second piece",
            &[
                FIRST,
                (PT_LOAD, CUT, CUT, 8, 16),
                (PT_LOAD, CUT + 8, CUT + 8, REST - 8, REST - 8),
            ],
        ),
        (
            "the next segment is short",
            &[FIRST, (PT_LOAD, CUT, CUT, 8, 8)],
        ),
        ("the wrong order", &[SECOND, FIRST]),
        ("less memory than file", &[(PT_LOAD, 0, 0, FILE_SIZE, CUT)]),
        (
            "less memory than file in the next segment",
            &[FIRST, (PT_LOAD, CUT, CUT, REST, 8)],
        ),
    ];
    for wide in [true, false] {
        for (what, loads) in cases {
            let error = rewrite(&mut file(wide, source, loads)).expect_err(what);
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{what}");
            assert!(error.to_string().contains("string table range"), "{what}");
        }
    }
}
