use super::store::{LIB, TOOL, relocate_file, store_dir};
use super::{Paths, Report, binary, jq};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::io::ErrorKind;
use std::path::Path;

const GZIP: u32 = 0x1000;

/// One file of a synthetic archive: its name, stored contents and flags.
type File<'a> = (&'a str, &'a [u8], u32);

fn word(out: &mut Vec<u8>, value: usize) {
    out.extend((value as u32).to_le_bytes());
}

fn chunk(out: &mut Vec<u8>, bytes: &[u8]) {
    word(out, bytes.len());
    out.extend(bytes);
}

/// A PHP archive as the PHP manual describes it, unsigned.
fn unsigned(stub: &str, metadata: &str, files: &[File<'_>], flags: u32) -> Vec<u8> {
    let mut manifest = Vec::new();
    word(&mut manifest, files.len());
    manifest.extend([0x11, 0]);
    manifest.extend(flags.to_le_bytes());
    chunk(&mut manifest, b"demo.phar");
    chunk(&mut manifest, metadata.as_bytes());
    for (name, contents, flags) in files {
        chunk(&mut manifest, name.as_bytes());
        // Only a compressed file's stored size may differ.
        word(
            &mut manifest,
            contents.len() + usize::from(flags & GZIP != 0),
        );
        word(&mut manifest, 0);
        word(&mut manifest, contents.len());
        manifest.extend(crc32fast::hash(contents).to_le_bytes());
        manifest.extend((0o644 | flags).to_le_bytes());
        word(&mut manifest, 0);
    }
    let mut out = format!("{stub}__HALT_COMPILER(); ?>\n").into_bytes();
    chunk(&mut out, &manifest);
    for (_, contents, _) in files {
        out.extend(*contents);
    }
    out
}

fn digest(kind: u32, bytes: &[u8]) -> Vec<u8> {
    match kind {
        2 => Sha1::digest(bytes).to_vec(),
        3 => Sha256::digest(bytes).to_vec(),
        4 => Sha512::digest(bytes).to_vec(),
        // MD5, or a private key's signature with its length.
        1 => vec![7; 16],
        _ => [&[4, 0, 0, 0], [7; 4].as_slice()].concat(),
    }
}

fn phar(kind: u32, stub: &str, metadata: &str, files: &[File<'_>]) -> Vec<u8> {
    let mut out = unsigned(stub, metadata, files, 0x1_0000);
    let digest = digest(kind, &out);
    out.extend(digest);
    out.extend(kind.to_le_bytes());
    out.extend(b"GBMB");
    out
}

fn stub(path: &str) -> String {
    format!("#!{path}/bin/php\n<?php\nPhar::mapPhar('demo.phar');\n")
}

fn paths() -> (String, String, Paths) {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let path = objects[0].store_path.clone();
    let local = paths.by_source[&path].display().to_string();
    (path, local, paths)
}

/// Rewriting gives the archive PHP would have written with the new paths,
/// down to the changed file's CRC-32 and the signature.
#[test]
fn php_archives_are_signed_again() {
    let (path, local, paths) = paths();
    let archive = |kind, path: &str| {
        let config = format!("<?php return '{path}/etc';\n");
        let files: &[File<'_>] = &[
            ("plain.php", b"<?php echo 1;\n", 0),
            ("config.php", config.as_bytes(), 0),
            ("packed.bin", b"\x78\x9c\0\xff", GZIP),
        ];
        match kind {
            0 => unsigned(&stub(path), "a:0:{}", files, 0),
            _ => phar(kind, &stub(path), "a:0:{}", files),
        }
    };
    for kind in [0, 2, 3, 4] {
        let mut data = archive(kind, &path);
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
        assert!(data == archive(kind, &local), "{kind}");
        assert_eq!(report.phar_files_changed, 1);
        assert_eq!(report.text_files_changed, 0);
    }
}

/// nixpkgs' `patchShebangs` rewrites a stub without signing the archive
/// again. PHP refuses that archive, and must still refuse the relocated one.
#[test]
fn a_php_archive_with_a_broken_signature_keeps_it() {
    let (path, local, paths) = paths();
    for kind in [2, 3, 4] {
        let upstream = phar(kind, &stub("/usr"), "", &[("a", b"\0\xff", GZIP)]);
        let patched = |path: &str| {
            let rest = &upstream[stub("/usr").len()..];
            [stub(path).as_bytes(), rest].concat()
        };
        let mut data = patched(&path);
        let mut report = Report::default();
        binary::rewrite(&mut data, &paths, &mut report).unwrap();
        assert!(data == patched(&local), "{kind}");
        assert_eq!(report.phar_files_changed, 1);
        let at = data.len() - 8 - digest(kind, b"").len();
        assert!(data[at..data.len() - 8] != digest(kind, &data[..at]));
    }
}

#[test]
fn php_archives_that_cannot_be_checked_again_are_refused() {
    let (path, _, paths) = paths();
    let refused = |mut data: Vec<u8>, expected: &str| {
        let error = binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    };
    let text = format!("<?php return '{path}/etc';\n");
    // MD5, and OpenSSL with SHA-1.
    refused(phar(1, &stub(&path), "", &[]), "signature type 0x1");
    refused(phar(0x10, &stub(&path), "", &[]), "signature type 0x10");
    refused(phar(2, "", &text, &[]), "outside its stub and files");
    refused(phar(2, "", "", &[(&path, b"", 0)]), "outside its stub");
    refused(
        phar(2, "", "", &[("a", text.as_bytes(), GZIP)]),
        "compressed file",
    );
    let binary = format!("\0{path}/lib\0");
    refused(phar(2, "", "", &[("a", binary.as_bytes(), 0)]), "its text");
    // A reference that starts in one file and ends in the next.
    let (head, tail) = path.as_bytes().split_at(20);
    refused(
        phar(2, "", "", &[("a", head, 0), ("b", tail, 0)]),
        "outside its stub and files",
    );

    // A wrong CRC-32 below a valid signature.
    let mut data = unsigned("", "", &[("a", text.as_bytes(), 0)], 0x1_0000);
    let crc = crc32fast::hash(text.as_bytes()).to_le_bytes();
    let at = memchr::memmem::find(&data, &crc).unwrap();
    data[at] ^= 1;
    let signature = digest(2, &data);
    data.extend(signature);
    data.extend(*b"\x02\0\0\0GBMB");
    refused(data, "checksum");

    // A file stored as is whose two sizes differ, with a valid signature or
    // without one.
    for (flags, expected) in [
        (0x1_0000, "malformed PHP archive"),
        (0, "unsupported binary format"),
    ] {
        let mut data = unsigned("", "", &[("a", text.as_bytes(), 0)], flags);
        let crc = crc32fast::hash(text.as_bytes()).to_le_bytes();
        let size = memchr::memmem::find(&data, &crc).unwrap() - 12;
        data[size] += 1;
        if flags != 0 {
            let signature = digest(2, &data);
            data.extend(signature);
            data.extend(*b"\x02\0\0\0GBMB");
        }
        refused(data, expected);
    }

    // A manifest whose length is wrong, with a valid signature.
    let mut data = unsigned(&stub(&path), "", &[], 0x1_0000);
    let at = memchr::memmem::find(&data, b" ?>\n").unwrap() + 4;
    data[at] += 1;
    data.push(0);
    let signature = digest(2, &data);
    data.extend(signature);
    data.extend(*b"\x02\0\0\0GBMB");
    refused(data, "malformed PHP archive");
}

/// PHP reads a script that only ends its code with `__halt_compiler` as a
/// script, and so does relocation.
#[test]
fn php_scripts_with_data_stay_text() {
    let (path, local, paths) = paths();
    let script = |path: &str| format!("{}__HALT_COMPILER();data", stub(path)).into_bytes();
    let mut data = script(&path);
    let mut report = Report::default();
    binary::rewrite(&mut data, &paths, &mut report).unwrap();
    assert!(data == script(&local));
    assert_eq!(
        (report.text_files_changed, report.phar_files_changed),
        (1, 0)
    );
}

/// A renamed store directory changes the signed bytes too. A file too large
/// to read whole cannot be signed again.
#[test]
fn store_relocation_signs_php_archives_again() {
    let archive = |path: &str, contents: &[u8]| phar(3, &stub(path), "", &[("a", contents, 0)]);
    let store = store_dir();
    let (copy, report) = relocate_file(&store, &archive(TOOL, b"x")).unwrap();
    let local = TOOL.replace("/nix/store", store.path().to_str().unwrap());
    assert!(copy == archive(&local, b"x"));
    assert_eq!(report.phar_files_changed, 1);

    const LIMIT: u64 = 2 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let large = vec![b'x'; LIMIT as usize];
        let error = relocate_file(&store_dir(), &archive(LIB, &large)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(
            error.to_string().contains("PHP archive with store"),
            "{error}"
        );
        let plain = archive("/usr", &large);
        assert!(relocate_file(&store_dir(), &plain).unwrap().0 == plain);
    });
}

const LIMIT: u64 = 2 << 20;
const SIGNED_TAIL: &[u8] = b"\x03\0\0\0GBMB";

fn refused_streaming(data: &[u8]) {
    let Err(error) = relocate_file(&store_dir(), data) else {
        panic!("streamed a PHP archive");
    };
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(
        error.to_string().contains("PHP archive with store"),
        "{error}"
    );
}

/// An unsigned archive still records each file's CRC-32, which streaming
/// cannot update.
#[test]
fn large_unsigned_php_archives_with_references_are_refused() {
    crate::tree::with_input_limit(LIMIT, || {
        let large = vec![b'x'; LIMIT as usize];
        // The stub's end lies in the first read chunk, across it and the
        // second, and in the second.
        let chunk = 1 << 20;
        for pad in [0, chunk - 30, chunk] {
            let archive = |path: &str| {
                let stub = format!("<?php /*{}*/ ", " ".repeat(pad));
                let config = format!("<?php return '{path}/etc';\n");
                let files: &[File<'_>] = &[("a", &large, 0), ("b", config.as_bytes(), 0)];
                unsigned(&stub, "", files, 0)
            };
            refused_streaming(&archive(LIB));
            let plain = archive("/usr");
            assert!(relocate_file(&store_dir(), &plain).unwrap().0 == plain);
        }
    });
}

/// A file too large to read whole is a PHP archive by the same rules as a
/// smaller one, not by its last bytes or a mention of `__HALT_COMPILER();`.
#[test]
fn large_files_that_only_resemble_php_archives_are_renamed() {
    crate::tree::with_input_limit(LIMIT, || {
        let large = vec![b'x'; LIMIT as usize];
        let halt: &[u8] = b"\0__HALT_COMPILER();";
        for (head, tail) in [
            (&b"\0"[..], SIGNED_TAIL),
            (halt, b""),
            (b"\0__HALT_COMPILER(); ?>\n\x20\0\0\0", b""),
            (halt, b"__HALT_COMPILER();"),
        ] {
            let file = |path: &str| [path.as_bytes(), head, &large, tail].concat();
            let store = store_dir();
            let local = LIB.replace("/nix/store", store.path().to_str().unwrap());
            assert!(relocate_file(&store, &file(LIB)).unwrap().0 == file(&local));
        }
        // Read whole, this one is refused as malformed.
        refused_streaming(&[LIB.as_bytes(), halt, &large, SIGNED_TAIL].concat());
    });
}
