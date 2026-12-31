use super::store::{LIB, OUT, TOOL, relocate_file, store_dir};
use super::{Paths, Report, binary, jq};
use crate::restore_store;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

const GZIP: u32 = 0x1000;

/// One file of a synthetic archive: its name, contents and flags.
type File<'a> = (&'a str, &'a [u8], u32);

/// A file's contents as the archive stores them.
fn stored(contents: &[u8], flags: u32) -> Vec<u8> {
    if flags & GZIP == 0 {
        return contents.to_vec();
    }
    let mut deflate = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    deflate.write_all(contents).unwrap();
    deflate.finish().unwrap()
}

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
        word(&mut manifest, contents.len());
        word(&mut manifest, 0);
        word(&mut manifest, stored(contents, *flags).len());
        manifest.extend(crc32fast::hash(contents).to_le_bytes());
        manifest.extend((0o644 | flags).to_le_bytes());
        word(&mut manifest, 0);
    }
    let mut out = format!("{stub}__HALT_COMPILER(); ?>\n").into_bytes();
    chunk(&mut out, &manifest);
    for (_, contents, flags) in files {
        out.extend(stored(contents, *flags));
    }
    out
}

/// Sign an archive again after a change, or for the first time.
fn sign(kind: u32, mut out: Vec<u8>) -> Vec<u8> {
    let digest = digest(kind, &out);
    out.extend(digest);
    out.extend(kind.to_le_bytes());
    out.extend(b"GBMB");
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
    sign(kind, unsigned(stub, metadata, files, 0x1_0000))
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
            ("packed.php", b"<?php echo '/nix/store', 2;\n", GZIP),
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

/// Its stub can start like a checked cache of Python 3.8 or 3.9 with the hash
/// of the source beside it. That hash is under the signature.
#[test]
fn a_php_archive_that_starts_like_a_python_cache_keeps_its_stub() {
    let (path, local, paths) = paths();
    let source = format!("P = '{path}'\n");
    for magic in [3413, 3425] {
        let key = magic | 0x0a0d << 16;
        let archive = |path: &str| {
            let text = format!("{path}\n");
            let files: &[File<'_>] = &[("a", text.as_bytes(), 0)];
            let mut data = unsigned("0123456789abcdefc<?php ", "", files, 0x1_0000);
            data[..4].copy_from_slice(&u32::to_le_bytes(key));
            data[4..8].copy_from_slice(&[3, 0, 0, 0]);
            data[8..16].copy_from_slice(&binary::python::source_hash(key, source.as_bytes()));
            sign(3, data)
        };
        let mut data = archive(&path);
        let mut report = Report::default();
        let read = || Ok(Some(source.clone().into_bytes()));
        binary::rewrite_file(&mut data, &paths, &mut report, read).unwrap();
        assert!(data == archive(&local));
        assert_eq!(report.phar_files_changed, 1);
        assert_eq!(report.python_source_hashes_changed, 0);
    }
}

/// A reference can end with its file when another file's bytes follow, which
/// a rewrite does not change up to the next reference.
#[test]
fn references_at_the_end_of_a_file_inside_php_archives_are_rewritten() {
    let (path, local, paths) = paths();
    let archive = |path: &str| {
        let next = format!("{path}\n");
        let files: &[File<'_>] = &[
            ("a", path.as_bytes(), 0),
            ("b", b"\n", 0),
            ("c", path.as_bytes(), 0),
            ("d", next.as_bytes(), 0),
        ];
        phar(3, "", "", files)
    };
    let mut data = archive(&path);
    binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
    assert!(data == archive(&local));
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
    let refused = |data: Vec<u8>, expected: &str| refused(data, &paths, expected);
    let text = format!("<?php return '{path}/etc';\n");
    let plain: &[File<'_>] = &[("a", b"x", 0)];
    // MD5, and OpenSSL with SHA-1.
    refused(phar(1, &stub(&path), "", plain), "signature type 0x1");
    refused(phar(0x10, &stub(&path), "", plain), "signature type 0x10");
    refused(phar(2, "", &text, plain), "outside its stub and files");
    refused(phar(2, "", "", &[(&path, b"", 0)]), "outside its stub");
    refused(
        phar(2, "", "", &[("a", text.as_bytes(), GZIP)]),
        "compressed file",
    );
    let binary = format!("\0{path}/lib\0");
    refused(phar(2, "", "", &[("a", binary.as_bytes(), 0)]), "its text");
    // A reference that starts in one file and ends in the next, or in the
    // signature, also where the first part is a shorter reference.
    let (head, tail) = path.as_bytes().split_at(20);
    let (short, rest) = path.as_bytes().split_at(path.len() - 2);
    for files in [
        &[("a", head, 0), ("b", tail, 0)][..],
        &[("a", short, 0), ("b", rest, 0)],
        &[("a", short, 0), ("b", b"", 0)],
        &[("b", b"\n", 0), ("a", short, 0)],
    ] {
        refused(phar(2, "", "", files), "outside its stub and files");
    }
    // Without a signature the last file ends the archive.
    let split = &[("a", short, 0), ("b", rest, 0)];
    refused(unsigned("", "", split, 0), "outside its stub and files");

    // A wrong CRC-32 below a valid signature.
    let mut data = unsigned("", "", &[("a", text.as_bytes(), 0)], 0x1_0000);
    let crc = crc32fast::hash(text.as_bytes()).to_le_bytes();
    let at = memchr::memmem::find(&data, &crc).unwrap();
    data[at] ^= 1;
    refused(sign(2, data), "checksum");

    // A file stored as is whose two sizes differ, with a valid signature or
    // without one.
    for flags in [0x1_0000, 0] {
        let mut data = unsigned("", "", &[("a", text.as_bytes(), 0)], flags);
        let crc = crc32fast::hash(text.as_bytes()).to_le_bytes();
        let size = memchr::memmem::find(&data, &crc).unwrap() - 12;
        data[size] += 1;
        if flags != 0 {
            data = sign(2, data);
        }
        refused(data, "malformed PHP archive");
    }
}

fn refused(mut data: Vec<u8>, paths: &Paths, expected: &str) {
    let Err(error) = binary::rewrite(&mut data, paths, &mut Report::default()) else {
        panic!("{expected}: rewrote the archive");
    };
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains(expected), "{expected}: {error}");
}

/// A compressed file is inflated and searched. Rewriting the rest and signing
/// the archive again would vouch for a path that is still the store's.
#[test]
fn references_in_compressed_files_of_php_archives_are_refused() {
    let (path, local, paths) = paths();
    let script =
        |path: &str, pad: usize| format!("{}{path}/etc\n{}", "x".repeat(pad), "y".repeat(300));
    let archive =
        |path: &str, packed: &str| phar(3, &stub(path), "", &[("a", packed.as_bytes(), GZIP)]);
    let chunk = crate::tree::CHUNK;
    for pad in [0, chunk - 20, chunk - 1, chunk, 2 * chunk] {
        let hidden = archive(&path, &script(&path, pad));
        let found = memchr::memmem::find_iter(&hidden, path.as_bytes()).count();
        assert_eq!(found, 1, "only in the stub");
        refused(hidden, &paths, "compressed file");
        let mut data = archive(&path, &script("/usr", pad));
        binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
        assert!(data == archive(&local, &script("/usr", pad)), "{pad}");
    }

    // Contents that are not what the manifest records: another size or
    // CRC-32, bytes after the compressed ones, and no compressed bytes.
    let files: &[File<'_>] = &[("a", b"xxxxxxxxxxxxxxxxxxxx", GZIP)];
    let start = unsigned(&stub(&path), "", files, 0x1_0000);
    let crc = crc32fast::hash(files[0].1).to_le_bytes();
    let at = memchr::memmem::find(&start, &crc).unwrap();
    let contents = start.len() - stored(files[0].1, GZIP).len();
    for change in 0..4 {
        let mut data = start.clone();
        match change {
            0 => data[at - 12] += 1,
            1 => data[at] ^= 1,
            2 => {
                data[at - 4] += 1;
                data.push(0);
            }
            _ => data[contents..].fill(0xff),
        }
        refused(sign(3, data), &paths, "damaged compressed file");
    }
    // bzip2, and no method PHP defines.
    for method in [0x2000, 0x3000, 0x4000, 0x8000] {
        let data = phar(3, &stub(&path), "", &[("a", b"x", method)]);
        refused(data, &paths, "compression type");
    }
    // More than relocation reads.
    crate::tree::with_input_limit(1 << 20, || {
        let large = vec![b'x'; (1 << 20) + 1];
        let data = phar(3, &stub(&path), "", &[("a", &large, GZIP)]);
        refused(data, &paths, "exceed 1 MiB");
    });
}

/// PHP 8.4 finds the marker in any case.
#[test]
fn php_archives_may_spell_the_marker_in_any_case() {
    let (path, local, paths) = paths();
    let spelled = |path: &str, marker: &str| {
        let config = format!("<?php return '{path}/etc';\n");
        let files: &[File<'_>] = &[("a", config.as_bytes(), 0)];
        let mut data = unsigned(&stub(path), "", files, 0x1_0000);
        let at = memchr::memmem::find(&data, b"__HALT_COMPILER();").unwrap();
        data[at..at + marker.len()].copy_from_slice(marker.as_bytes());
        sign(3, data)
    };
    for marker in ["__halt_compiler", "__Halt_Compiler"] {
        let mut data = spelled(&path, marker);
        let mut report = Report::default();
        binary::rewrite(&mut data, &paths, &mut report).unwrap();
        assert!(data == spelled(&local, marker), "{marker}");
        assert_eq!(report.phar_files_changed, 1);
    }
    // Older versions would open the archive in the first one's file.
    let inner = unsigned("", "", &[("b", b"x", 0)], 0);
    let mut data = unsigned(&stub(&path), "", &[("a", &inner, 0)], 0x1_0000);
    let at = memchr::memmem::find(&data, b"__HALT").unwrap();
    data[at..at + 15].make_ascii_lowercase();
    refused(sign(3, data), &paths, "read differently");
}

/// Every byte must be accounted for, whatever PHP itself lets pass.
#[test]
fn php_archives_with_anything_unread_are_refused() {
    let (path, local, paths) = paths();
    let files: &[File<'_>] = &[("a", b"xyz", 0)];
    let marker = b"__HALT_COMPILER();";
    // The archive with a changed end of its stub, manifest and contents.
    let archive = |path: &str, end: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let data = unsigned(&stub(path), "", files, 0x1_0000);
        let at = memchr::memmem::find(&data, marker).unwrap() + marker.len();
        let mut rest = data[at + 4..].to_vec();
        change(&mut rest);
        sign(3, [&data[..at], end.as_bytes(), &rest].concat())
    };
    for end in [" ?>\n", " ?>\r\n", " ?>", "\n?>\n", ""] {
        let mut data = archive(&path, end, &|_| {});
        binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
        assert!(data == archive(&local, end, &|_| {}), "{end:?}");
    }
    for end in [" ?>\r", "\n", "\r\n", "?>\n", " ?>\n\n"] {
        let data = archive(&path, end, &|_| {});
        refused(data, &paths, "malformed PHP archive");
    }
    type Change<'a> = &'a dyn Fn(&mut Vec<u8>);
    // In the manifest: its length at 0, the count at 4, the version at 8, the
    // flags at 10, and after the 9-byte alias the file's name at 31.
    let changes: &[(&str, Change<'_>)] = &[
        ("longer manifest", &|rest| rest[0] += 1),
        ("shorter manifest", &|rest| rest[0] -= 1),
        ("no files", &|rest| rest[4] = 0),
        ("another file", &|rest| rest[4] = 2),
        ("version 0.0.0", &|rest| rest[8..10].fill(0)),
        ("version 1.2.0", &|rest| rest[8] = 0x12),
        ("version 2.0.0", &|rest| rest[8] = 0x20),
        ("version nibble", &|rest| rest[9] = 1),
        ("no signature flag", &|rest| rest[12] = 0),
        ("an unnamed file", &|rest| {
            assert_eq!(rest[31..36], *b"\x01\0\0\0a");
            rest[31] = 0;
            rest.remove(35);
            rest[0] -= 1;
        }),
        ("a byte after the contents", &|rest| rest.push(0)),
        ("a byte after the manifest", &|rest| {
            rest.insert(rest.len() - 3, 0)
        }),
    ];
    for (what, change) in changes {
        let mut data = archive(&path, " ?>\n", change);
        let Err(error) = binary::rewrite(&mut data, &paths, &mut Report::default()) else {
            panic!("{what}: rewrote the archive");
        };
        assert!(error.to_string().contains("malformed"), "{what}: {error}");
    }
    // A signed end without a manifest, and an unknown signature type.
    let end = [stub(&path).as_bytes(), marker].concat();
    refused(sign(3, end), &paths, "malformed PHP archive");
    refused(phar(5, &stub(&path), "", files), &paths, "malformed");
    // A Mach-O image has a signature of its own.
    let mut data = b"\xcf\xfa\xed\xfe".to_vec();
    data.extend(phar(3, &stub(&path), "", files));
    refused(data, &paths, "Mach-O");
}

/// A builder that copies a PHP archive gets the relocated one. Restoring the
/// output gives the store's own archive, or fails, never one PHP refuses.
#[test]
fn restoring_an_output_signs_php_archives_again() {
    let archive = |path: &str, packed: &[u8]| {
        let config = format!("<?php return '{path}/etc';\n");
        let files: &[File<'_>] = &[
            ("config.php", config.as_bytes(), 0),
            ("packed.php", packed, GZIP),
        ];
        (0..5)
            .map(|kind| match kind {
                0 => unsigned(&stub(path), "", files, 0),
                // Patched after signing.
                1 => {
                    let mut data = phar(3, &stub(path), "", files);
                    data[0] ^= 1;
                    data
                }
                _ => phar(kind, &stub(path), "", files),
            })
            .collect::<Vec<_>>()
    };
    let output = |data: &[u8], store: &Path| {
        let built = store.join(&OUT["/nix/store/".len()..]);
        let _ = fs::remove_dir_all(&built);
        fs::create_dir(&built).unwrap();
        fs::write(built.join("app.phar"), data).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("restored");
        let object = &LIB["/nix/store/".len()..];
        let restored = restore_store(&built, &target, store, &[object])?;
        assert_eq!(restored.files_changed, 1);
        fs::read(target.join("app.phar"))
    };
    let refused = |data: &[u8], store: &Path, expected: &str| {
        let Err(error) = output(data, store) else {
            panic!("{expected}: restored the archive");
        };
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    };
    for original in archive(LIB, b"<?php echo 1;\n") {
        let store = store_dir();
        let (copy, report) = relocate_file(&store, &original).unwrap();
        assert_eq!(report.phar_files_changed, 1);
        assert!(copy != original);
        assert!(output(&copy, store.path()).unwrap() == original);
    }
    let store = store_dir();
    let dir = store.path();
    let local = LIB.replace("/nix/store", dir.to_str().unwrap());
    // One the builder wrote, with its own path.
    let built = |packed: &[u8]| archive(&local, packed).pop().unwrap();
    assert!(output(&built(b"x"), dir).unwrap() == archive(LIB, b"x").pop().unwrap());
    let hidden = format!("<?php return '{local}';\n");
    refused(&built(hidden.as_bytes()), dir, "compressed file");
    let name = dir.to_str().unwrap();
    refused(
        &phar(3, "", name, &[("a", b"x", 0)]),
        dir,
        "outside its stub",
    );
    let (head, tail) = name.as_bytes().split_at(5);
    let split = phar(3, &stub(&local), "", &[("a", head, 0), ("b", tail, 0)]);
    refused(&split, dir, "outside its stub");
    crate::tree::with_input_limit(1 << 20, || {
        let large = vec![b'x'; 1 << 20];
        let data = phar(3, &stub(&local), "", &[("a", &large, 0)]);
        refused(&data, dir, "PHP archive with store");
    });

    // macOS resolves /tmp, and a program can record that spelling.
    #[cfg(target_os = "macos")]
    {
        let physical = dir.canonicalize().unwrap();
        let alias = LIB.replace("/nix/store", physical.to_str().unwrap());
        let extra = "/".repeat(alias.len() - LIB.len());
        let expected = archive(&format!("{extra}{LIB}"), b"x");
        for (kind, (data, mut expected)) in archive(&alias, b"x").iter().zip(expected).enumerate() {
            if kind == 1 {
                // The signature that did not match is kept as it was.
                let at = data.len() - 40;
                expected[at..].copy_from_slice(&data[at..]);
            }
            assert!(output(data, dir).unwrap() == expected);
        }
        let hidden = format!("<?php return '{alias}';\n");
        let data = archive(&local, hidden.as_bytes()).pop().unwrap();
        refused(&data, dir, "compressed file");
    }
}

/// PHP reads a script that only ends its code with `__halt_compiler` as a
/// script, and so does relocation.
#[test]
fn php_scripts_with_data_stay_text() {
    let (path, local, paths) = paths();
    let long = "data".repeat(1000);
    for end in [
        "__HALT_COMPILER();data",
        "__halt_compiler(); ?>\ndata",
        &format!("__HALT_COMPILER(); ?>\n{long}GBMB"),
    ] {
        let script = |path: &str| format!("{}{end}", stub(path)).into_bytes();
        let mut data = script(&path);
        let mut report = Report::default();
        binary::rewrite(&mut data, &paths, &mut report).unwrap();
        assert!(data == script(&local));
        assert_eq!(
            (report.text_files_changed, report.phar_files_changed),
            (1, 0)
        );
    }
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
