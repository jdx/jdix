use super::{Paths, Report, binary, jq, support};
use object::macho::{CPU_TYPE_ARM64, CPU_TYPE_X86_64, FAT_MAGIC, FAT_MAGIC_64};
use std::path::Path;

const HEADER_SIZE: usize = 8;
const FAT32_ENTRY_SIZE: usize = 20;
const FAT64_ENTRY_SIZE: usize = 32;
const SLICE_ALIGN: u32 = 14;
const ARM_OFFSET: usize = 1 << SLICE_ALIGN;
const X86_OFFSET: usize = 2 * ARM_OFFSET;
const X86_SUBTYPE_ALL: u32 = 3;

fn slices(base: &str) -> [Vec<u8>; 2] {
    let arm = support::macho(&format!("{base}/lib/libjq.dylib"), &format!("{base}/lib"));
    let mut x86 = support::macho(
        &format!("{base}/lib/libjq.dylib"),
        &format!("{base}/lib/x86_64"),
    );
    x86[4..8].copy_from_slice(&CPU_TYPE_X86_64.0.to_le_bytes());
    x86[8..12].copy_from_slice(&X86_SUBTYPE_ALL.to_le_bytes());
    [arm, x86]
}

fn universal(fat64: bool, [arm, x86]: [Vec<u8>; 2]) -> Vec<u8> {
    container(fat64, &[(ARM_OFFSET, arm), (X86_OFFSET, x86)])
}

/// A universal file of `slices` at their offsets. Its directory repeats the
/// CPU type and subtype of each.
fn container(fat64: bool, slices: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let (magic, entry_size) = if fat64 {
        (FAT_MAGIC_64, FAT64_ENTRY_SIZE)
    } else {
        (FAT_MAGIC, FAT32_ENTRY_SIZE)
    };
    let end = slices.iter().map(|(offset, slice)| offset + slice.len());
    let mut bytes = vec![0; end.max().unwrap_or(HEADER_SIZE)];
    bytes[..4].copy_from_slice(&magic.to_be_bytes());
    bytes[4..8].copy_from_slice(&(slices.len() as u32).to_be_bytes());

    for (index, (offset, slice)) in slices.iter().enumerate() {
        let start = HEADER_SIZE + index * entry_size;
        let entry = &mut bytes[start..start + entry_size];
        for at in [0, 4] {
            // Little-endian in the slice, big-endian in the directory.
            entry[at..at + 4].copy_from_slice(&slice[at + 4..at + 8]);
            entry[at..at + 4].reverse();
        }
        if fat64 {
            entry[8..16].copy_from_slice(&(*offset as u64).to_be_bytes());
            entry[16..24].copy_from_slice(&(slice.len() as u64).to_be_bytes());
            entry[24..28].copy_from_slice(&SLICE_ALIGN.to_be_bytes());
        } else {
            entry[8..12].copy_from_slice(&(*offset as u32).to_be_bytes());
            entry[12..16].copy_from_slice(&(slice.len() as u32).to_be_bytes());
            entry[16..20].copy_from_slice(&SLICE_ALIGN.to_be_bytes());
        }
        bytes[*offset..offset + slice.len()].copy_from_slice(slice);
    }
    bytes
}

#[test]
fn rewrites_both_universal_macho_slices_in_place() {
    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let source = &objects[0].store_path;
    let local = paths.by_source[source].to_str().unwrap();
    for fat64 in [false, true] {
        let mut bytes = universal(fat64, slices(source));
        assert!(binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
        assert_eq!(bytes, universal(fat64, slices(local)));
    }
}

// Add a third load command pointing at a one-slot signature superblob.
// Mach-O load commands are little-endian, the signature is big-endian.
fn with_entitlements(mut slice: Vec<u8>, xml: &[u8]) -> Vec<u8> {
    use object::macho;
    let offset = slice.len() as u32 + 16;
    let length = 28 + xml.len() as u32;
    slice[16..20].copy_from_slice(&3_u32.to_le_bytes());
    slice[20..24].copy_from_slice(&(offset - 32).to_le_bytes());
    for word in [macho::LC_CODE_SIGNATURE.0, 16, offset, length] {
        slice.extend(word.to_le_bytes());
    }
    for word in [
        macho::CSMAGIC_EMBEDDED_SIGNATURE,
        length,
        1,
        macho::CSSLOT_ENTITLEMENTS.0,
        20,
        macho::CSMAGIC_EMBEDDED_ENTITLEMENTS,
        length - 20,
    ] {
        slice.extend(word.to_be_bytes());
    }
    slice.extend(xml);
    slice
}

#[test]
fn rejects_different_universal_macho_entitlements_before_signing() {
    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let [arm, x86] = slices(&objects[0].store_path);
    let sandbox = b"<dict><key>com.apple.security.app-sandbox</key><true/></dict>";
    let empty = b"<dict/>";
    let arm = with_entitlements(arm, sandbox);
    let mut matched = universal(
        false,
        [arm.clone(), with_entitlements(x86.clone(), sandbox)],
    );
    assert!(binary::rewrite(&mut matched, &paths, &mut Report::default()).unwrap());
    for other in [with_entitlements(x86.clone(), empty), x86] {
        let mut bytes = universal(false, [arm.clone(), other]);
        let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}

#[test]
fn rejects_malformed_universal_macho() {
    const SECOND_ENTRY: usize = HEADER_SIZE + FAT32_ENTRY_SIZE;

    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let valid = universal(false, slices(&objects[0].store_path));
    let assert_rejected = |case: &str, mut bytes: Vec<u8>| {
        assert!(
            binary::rewrite(&mut bytes, &paths, &mut Report::default()).is_err(),
            "{case} was accepted"
        );
    };

    let mut out_of_bounds = valid.clone();
    out_of_bounds.pop();
    assert_rejected("out-of-bounds slice", out_of_bounds);

    let mut overlapping = valid.clone();
    let first_slice_size = (X86_OFFSET - ARM_OFFSET + 1) as u32;
    overlapping[HEADER_SIZE + 12..HEADER_SIZE + 16]
        .copy_from_slice(&first_slice_size.to_be_bytes());
    assert_rejected("overlapping slices", overlapping);

    let mut wrong_subtype = valid.clone();
    wrong_subtype[SECOND_ENTRY + 4..SECOND_ENTRY + 8].copy_from_slice(&8_u32.to_be_bytes());
    assert_rejected("CPU subtype mismatch", wrong_subtype);

    let mut malformed_command = valid.clone();
    malformed_command[X86_OFFSET + 36..X86_OFFSET + 40].fill(0);
    assert_rejected("malformed second slice load command", malformed_command);

    for (case, offset) in [("arm64", ARM_OFFSET), ("x86_64", X86_OFFSET)] {
        let mut other_order = valid.clone();
        other_order[offset..offset + 4].reverse();
        assert_rejected(
            &format!("{case} magic in the other byte order"),
            other_order,
        );
    }

    let mut bad_alignment = valid.clone();
    bad_alignment[HEADER_SIZE + 16..HEADER_SIZE + 20].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_rejected("invalid alignment", bad_alignment);

    let mut overflow = universal(true, slices(&objects[0].store_path));
    overflow[HEADER_SIZE + 16..HEADER_SIZE + 24].copy_from_slice(&u64::MAX.to_be_bytes());
    assert_rejected("overflowing fat64 size", overflow);

    let mut mixed = valid.clone();
    mixed[X86_OFFSET + 12..X86_OFFSET + 16].copy_from_slice(&6_u32.to_le_bytes());
    assert_rejected("mixed executable and library slices", mixed);

    let mut object_files = valid.clone();
    for offset in [ARM_OFFSET, X86_OFFSET] {
        object_files[offset + 12..offset + 16].copy_from_slice(&1_u32.to_le_bytes());
    }
    assert_rejected("unlinked Mach-O objects", object_files);

    let mut duplicate = valid;
    duplicate[SECOND_ENTRY..SECOND_ENTRY + 4].copy_from_slice(&CPU_TYPE_ARM64.0.to_be_bytes());
    duplicate[SECOND_ENTRY + 4..SECOND_ENTRY + 8].fill(0);
    duplicate[X86_OFFSET + 4..X86_OFFSET + 8].copy_from_slice(&CPU_TYPE_ARM64.0.to_le_bytes());
    duplicate[X86_OFFSET + 8..X86_OFFSET + 12].fill(0);
    assert_rejected("duplicate architecture", duplicate);
}

/// As lipo writes it for one architecture, like the libgcc_s of nixpkgs' gcc.
fn single(fat64: bool, slice: Vec<u8>) -> Vec<u8> {
    container(fat64, &[(ARM_OFFSET, slice)])
}

#[test]
fn rewrites_the_only_slice_of_a_universal_macho() {
    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let source = &objects[0].store_path;
    let local = paths.by_source[source].to_str().unwrap();
    for fat64 in [false, true] {
        for (before, after) in slices(source).into_iter().zip(slices(local)) {
            let mut bytes = single(fat64, before);
            assert!(binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
            assert_eq!(bytes, single(fat64, after));
        }
    }
}

#[test]
fn rejects_a_malformed_universal_macho_with_one_slice() {
    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let [arm, x86] = slices(&objects[0].store_path);
    let reference = objects[0].store_path.as_bytes();
    for fat64 in [false, true] {
        let entry_size = if fat64 {
            FAT64_ENTRY_SIZE
        } else {
            FAT32_ENTRY_SIZE
        };
        // The low half of each 64-bit field.
        let (offset, size, align) = if fat64 { (20, 28, 32) } else { (16, 20, 24) };
        let valid = single(fat64, arm.clone());
        let put = |at: usize, value: u32| {
            let mut bytes = valid.clone();
            bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
            bytes
        };
        let in_slice = |at: usize, value: u32| {
            let mut bytes = valid.clone();
            bytes[ARM_OFFSET + at..][..4].copy_from_slice(&value.to_le_bytes());
            bytes
        };
        let with = |at: usize, data: &[u8]| {
            let mut bytes = valid.clone();
            bytes.resize(bytes.len().max(at + data.len()), 0);
            bytes[at..at + data.len()].copy_from_slice(data);
            bytes
        };
        // Two slices and entries, one counted.
        let mut hidden = container(
            fat64,
            &[(ARM_OFFSET, x86.clone()), (X86_OFFSET, arm.clone())],
        );
        hidden[4..8].copy_from_slice(&1_u32.to_be_bytes());
        let mut three = container(
            fat64,
            &[
                (ARM_OFFSET, arm.clone()),
                (X86_OFFSET, x86.clone()),
                (3 * ARM_OFFSET, arm.clone()),
            ],
        );
        three.extend(reference);
        let length = arm.len() as u32;
        let cases = [
            ("no slices", put(4, 0)),
            ("a count of two for one slice", put(4, 2)),
            ("three slices", three),
            ("a hidden second slice", hidden),
            (
                "data before the slice",
                with(HEADER_SIZE + entry_size, reference),
            ),
            ("data after the slice", with(valid.len(), reference)),
            ("zeros after the slice", with(valid.len(), &[0])),
            ("a slice past the end", put(size, length + 1)),
            ("a slice that ends early", put(size, length - 1)),
            ("an empty slice", put(size, 0)),
            ("a slice over the directory", put(offset, 0)),
            ("an offset past the end", put(offset, 4 * ARM_OFFSET as u32)),
            ("a misaligned slice", put(align, SLICE_ALIGN + 1)),
            ("an invalid alignment", put(align, u32::MAX)),
            ("another CPU type", put(HEADER_SIZE, CPU_TYPE_X86_64.0)),
            ("another CPU subtype", put(HEADER_SIZE + 4, 2)),
            ("an unlinked object", in_slice(12, 1)),
            ("a 32-bit slice", in_slice(0, 0xfeed_face)),
            ("a magic in the other byte order", in_slice(0, 0xcffa_edfe)),
            ("a malformed load command", in_slice(36, 0)),
        ];
        for (case, mut bytes) in cases {
            assert!(
                binary::rewrite(&mut bytes, &paths, &mut Report::default()).is_err(),
                "{case} was accepted"
            );
        }
    }
    // 32-bit ARM, both in the directory and in the slice.
    let mut arm32 = arm;
    arm32[4..8].copy_from_slice(&12_u32.to_le_bytes());
    let mut bytes = single(false, arm32);
    let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[cfg(target_os = "macos")]
#[test]
fn runs_a_relocated_universal_macho_with_a_private_dylib() {
    let host = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    run_a_relocated_universal_macho(&["arm64", "x86_64"]);
    run_a_relocated_universal_macho(&[host]);
    // codesign can change the size of the only slice.
    let _codesign = binary::force_codesign();
    run_a_relocated_universal_macho(&[host]);
}

#[cfg(target_os = "macos")]
fn run_a_relocated_universal_macho(archs: &[&str]) {
    use super::{input, private, relocate};
    use std::{fs, process::Command};

    let objects = jq();
    let source = private();
    let output = private();
    let library = input(source.path(), &objects[0]);
    let program = input(source.path(), &objects[1]);
    let library_c = source.path().join("answer.c");
    let program_c = source.path().join("main.c");
    fs::write(&library_c, "int answer(void) { return 42; }").unwrap();
    fs::write(
        &program_c,
        "int answer(void); int main(void) { return answer(); }",
    )
    .unwrap();
    let compiler = || {
        let mut cc = Command::new("/usr/bin/cc");
        cc.args(archs.iter().flat_map(|arch| ["-arch", arch]));
        cc.arg("-mmacosx-version-min=11.0");
        cc
    };
    // The compiler writes a thin file for one architecture. lipo puts that in
    // a universal file, and copies one that is universal already.
    let lipo = |path: &Path| {
        let mut lipo = Command::new("/usr/bin/lipo");
        lipo.arg("-create").arg(path).arg("-output").arg(path);
        assert!(lipo.status().unwrap().success());
        let count = archs.len() as u32;
        assert_eq!(fs::read(path).unwrap()[4..8], count.to_be_bytes());
    };
    assert!(
        compiler()
            .arg("-dynamiclib")
            .arg(&library_c)
            .arg(format!("-Wl,-install_name,{}", objects[0].store_path))
            .arg("-o")
            .arg(&library)
            .status()
            .unwrap()
            .success()
    );
    lipo(&library);
    assert!(
        compiler()
            .arg(&program_c)
            .arg(&library)
            .arg("-o")
            .arg(&program)
            .status()
            .unwrap()
            .success()
    );

    lipo(&program);
    let report = relocate(source.path(), output.path(), output.path(), &objects[..2]).unwrap();
    assert_eq!(report.macho_files_signed, 2);
    // Only the two relocated files are needed by this synthetic executable.
    drop(source);
    let status = Command::new(&report.objects[1].path)
        .env_clear()
        .env("HOME", output.path())
        .current_dir(output.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
}
