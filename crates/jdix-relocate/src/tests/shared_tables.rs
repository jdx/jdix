//! Headers that share a table, which must not make the work grow faster than
//! the file.
use super::archive::{ROOT, source};
use super::gnu_archive::{self, gnu, put};
use super::{Paths, Report, binary, ocaml_archive, private, support};

/// Check that a file with one header for a table is accepted, and that one
/// with `many` of them is not.
#[track_caller]
fn limited(many: usize, file: impl Fn(usize) -> Vec<u8>) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let rewrite = |count| {
        let mut bytes = file(count);
        binary::rewrite(&mut bytes, &paths, &mut Report::default())
    };
    rewrite(1).unwrap();
    assert!(rewrite(many).is_err());
}

fn word(bytes: &[u8], at: usize) -> usize {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

#[test]
fn relocations_of_ocaml_data_are_limited() {
    limited(40, |count| {
        let mut object = ocaml_archive::addresses(ROOT, 100);
        // The section headers are last, and the third is of the relocations.
        let header = word(&object, 40) + 2 * 64;
        let header = object[header..header + 64].to_vec();
        for _ in 1..count {
            object.extend_from_slice(&header);
        }
        let sections = object[60] as usize + count - 1;
        put(&mut object, 60, sections as u64, 2);
        gnu(&[("config.o", object)])
    });
}

#[test]
fn long_names_of_archive_members_are_limited() {
    limited(40, |count| {
        let mut names = "n".repeat(4000);
        names.push_str(".o/\n");
        let mut bytes = b"!<arch>\n".to_vec();
        gnu_archive::header(&mut bytes, "//", names.len());
        bytes.extend_from_slice(names.as_bytes());
        for _ in 0..count {
            let mut object = gnu_archive::elf(ROOT, &[]);
            object.resize(object.len().next_multiple_of(2), 0);
            gnu_archive::header(&mut bytes, "/0", object.len());
            bytes.extend_from_slice(&object);
        }
        bytes
    });
}

#[test]
fn dynamic_tables_of_elf_files_are_limited() {
    limited(200, |count| {
        let path = format!("{ROOT}/lib");
        let mut bytes = support::elf(&path, &path);
        let headers = word(&bytes, 32);
        let mut table = bytes[headers..headers + 56 * bytes[56] as usize].to_vec();
        let dynamic = table.chunks(56).find(|header| header[0] == 2).unwrap();
        let dynamic = dynamic.repeat(count - 1);
        table.extend_from_slice(&dynamic);
        let at = bytes.len() as u64;
        put(&mut bytes, 32, at, 8);
        put(&mut bytes, 56, table.len() as u64 / 56, 2);
        bytes.extend_from_slice(&table);
        bytes
    });
}

#[test]
fn signatures_of_macho_files_are_limited() {
    use object::macho;
    limited(40, |count| {
        let path = format!("{ROOT}/lib/liba.dylib");
        let mut bytes = support::macho(&path, ROOT);
        let at = bytes.len() + 16 * count;
        let slots = 500;
        let size = 12 + 8 * slots + 8;
        let commands = bytes[16] as usize + count;
        put(&mut bytes, 16, commands as u64, 4);
        put(&mut bytes, 20, at as u64 - 32, 4);
        for _ in 0..count {
            for word in [macho::LC_CODE_SIGNATURE.0, 16, at as u32, size as u32] {
                bytes.extend(word.to_le_bytes());
            }
        }
        let mut signature = vec![macho::CSMAGIC_EMBEDDED_SIGNATURE, size as u32, slots as u32];
        for _ in 0..slots {
            signature.extend([0x10000, size as u32 - 8]);
        }
        signature.extend([macho::CSMAGIC_BLOBWRAPPER, 8]);
        bytes.extend(signature.into_iter().flat_map(u32::to_be_bytes));
        bytes
    });
}

/// An image whose `count` entries read one location of 4 KB, each from
/// `step` bytes after the one before.
fn jimage(count: usize, step: usize) -> Vec<u8> {
    let resource = format!("{ROOT}/lib");
    // Attributes of one byte that change nothing, then the resource's size.
    let mut locations = vec![0];
    locations.extend([8 << 3, 0].repeat(2000));
    locations.extend([7 << 3, resource.len() as u8, 0]);
    let count = count as u32;
    let mut words = vec![0xCAFE_DADA, 1 << 16, 0, count, count];
    words.extend([locations.len() as u32, 0]);
    words.extend((0..count).map(|_| 0));
    words.extend((0..count).map(|entry| 1 + entry * step as u32));
    let mut bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    bytes.extend(locations);
    bytes.extend(resource.as_bytes());
    bytes
}

#[test]
fn locations_of_jimage_entries_are_limited() {
    // The same location, and ends of it that all differ.
    limited(40, |count| jimage(count, 0));
    limited(40, |count| jimage(count, 2));
}
