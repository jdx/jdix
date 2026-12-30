//! Bazel's program, with the server and the tools that it unpacks in a ZIP
//! archive behind it.

use super::zipapp::{Member, Zip, member};
use super::{Temp, input, jq, private, qcow2, relocate, support};
use crate::binary::digests::Digests;
use crate::{Report, StoreObject, binary, paths::Paths, tree, verify_relocated};
use data_encoding::{BASE64, BASE64URL, HEXLOWER, HEXUPPER};
use md5::{Digest, Md5};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};
use std::fs;
use std::io::{ErrorKind, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const KEY: &str = "0123456789abcdef0123456789abcdef";

/// An ELF file with a loader and libraries in the store.
fn tool() -> Vec<u8> {
    let path = &jq()[0].store_path;
    support::elf(&format!("{path}/lib/ld.so"), &format!("{path}/lib"))
}

/// A class file with every kind of constant and `strings`, and `rest` behind
/// the constants.
fn class(strings: &[&str], rest: &[u8]) -> Vec<u8> {
    let mut constants = Vec::new();
    let mut count = 1_u16;
    let sizes = [
        (3, 4),
        (4, 4),
        (5, 8),
        (6, 8),
        (7, 2),
        (8, 2),
        (9, 4),
        (10, 4),
        (11, 4),
        (12, 4),
        (15, 3),
        (16, 2),
        (17, 4),
        (18, 4),
        (19, 2),
        (20, 2),
    ];
    for (tag, size) in sizes {
        constants.push(tag);
        constants.extend(vec![1; size]);
        count += 1 + u16::from(size == 8);
    }
    for string in strings {
        constants.push(1);
        constants.extend((string.len() as u16).to_be_bytes());
        constants.extend(string.as_bytes());
        count += 1;
    }
    let mut class = b"\xca\xfe\xba\xbe\0\0\0\x41".to_vec();
    class.extend(count.to_be_bytes());
    class.extend(constants);
    class.extend(rest);
    class
}

/// A script with a store path in the line that names its interpreter, and in
/// others.
fn script() -> String {
    let path = &jq()[0].store_path;
    format!("#!{path}/bin/sh\n# über\r\nPATH=$PATH:{path}/bin:{path}/sbin\n\texit 1\n")
}

/// Rules in Bazel's language.
fn rules() -> String {
    let path = &jq()[0].store_path;
    format!("STUB = \"#!{path}/bin/python3\"\n")
}

fn archive(members: Vec<Member>) -> Zip {
    Zip {
        members,
        own_offsets: true,
        ..Zip::default()
    }
}

/// A static library with one member.
fn library(contents: &[u8]) -> Vec<u8> {
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "a.o/",
        0,
        0,
        0,
        644,
        contents.len()
    );
    let mut file = [b"!<arch>\n", header.as_bytes(), contents].concat();
    file.resize(file.len().next_multiple_of(2), b'\n');
    file
}

/// The server's members. The archive in it has Bazel's built-in rules.
fn server() -> Vec<Member> {
    let path = &jq()[0].store_path;
    let rules = archive(vec![
        member("rules.bzl", "def rule(): pass", false),
        member("python.bzl", rules(), false),
    ]);
    vec![
        member("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\r\n", false),
        member(
            "Rules.class",
            class(&["PATH", &format!("{path}/bin:{path}/sbin"), "x"], b"code"),
            false,
        ),
        member("libunix_jni.so", tool(), false),
        member("libnetty.a", library(b"\x7fELF and more"), false),
        member("builtins_bzl.zip", rules.build(), false),
        member("deflated", vec![5; 9000], true),
        member("stub.txt", script(), false),
    ]
}

/// An archive with an empty disk image.
fn disk(image: Vec<u8>) -> Vec<u8> {
    archive(vec![member("snapshots.img", image, true)]).build()
}

fn program(server: Vec<Member>) -> Zip {
    Zip {
        script: tool(),
        ..archive(vec![
            member("A-server.jar", archive(server).build(), true),
            member("build-label.txt", "8.7.0", false),
            member("tools/BUILD", vec![b'#'; 5000], true),
            member("process-wrapper", tool(), true),
            member("stored-tool", tool(), false),
            member("install_base_key", KEY, false),
            member("tools/setup.sh", script(), true),
            member("tools/snapshots.img.zip", disk(qcow2::empty()), false),
        ])
    }
}

/// A closure with `file` as a program in it, before and after relocation.
struct Installed {
    source: Temp,
    prefix: Temp,
    objects: Vec<StoreObject>,
}

impl Installed {
    fn new(file: &[u8]) -> Self {
        let (source, prefix, objects) = (private(), private(), jq());
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let program = input(source.path(), &objects[5]).join("bazel");
        fs::write(&program, file).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            source,
            prefix,
            objects,
        }
    }

    fn relocate(&self) -> Result<Report> {
        let prefix = self.prefix.path();
        relocate(self.source.path(), prefix, prefix, &self.objects)
    }

    fn verify(&self) -> Result<Report> {
        verify_relocated(self.source.path(), self.prefix.path(), &self.objects)
    }

    fn paths(&self) -> Paths {
        Paths::new(self.prefix.path(), &self.objects).unwrap()
    }

    fn program(&self) -> PathBuf {
        let object = &self.paths().by_source[&self.objects[5].store_path];
        self.prefix.path().join(object).join("bazel")
    }
}

/// What Java's documentation says that `String.hashCode` returns.
fn hash_code(text: &str) -> u32 {
    text.encode_utf16().fold(0, |code: u32, unit| {
        code.wrapping_mul(31).wrapping_add(unit.into())
    })
}

/// A compiler puts the hash code of each text of a `switch` in the code.
#[test]
fn a_class_with_the_hash_code_of_a_path_is_refused() {
    let path = &jq()[0].store_path;
    let program = |text: &str, code: u32| {
        let mut server = server();
        let code = [b"\xab", &code.to_be_bytes()[..], b"x"].concat();
        server[1].contents = class(&["PATH", text], &code);
        program(server).build()
    };
    // Characters with one to three bytes.
    for text in [path.clone(), format!("\u{e9}\u{20ac}={path}/bin")] {
        let error = refused("hash code", &program(&text, hash_code(&text)));
        assert!(error.contains("hash codes"), "{error}");
        let other = program(&text, hash_code(&text) ^ 1);
        Installed::new(&other).relocate().unwrap();
    }
    // One of a text that stays.
    let file = program(path, hash_code("PATH"));
    Installed::new(&file).relocate().unwrap();
    // A `tableswitch` doesn't have those between its lowest and highest, but
    // the class calls the method.
    let with = |strings: &[&str]| {
        let mut code = vec![0xaa, 0, 0, 0, 0, 0, 0, 0];
        for value in [hash_code(path) - 1, hash_code(path) + 1] {
            code.extend(value.to_be_bytes());
        }
        let mut server = server();
        server[1].contents = class(strings, &code);
        self::program(server).build()
    };
    let error = refused("tableswitch", &with(&[path, "hashCode"]));
    assert!(error.contains("hash codes"), "{error}");
    Installed::new(&with(&[path, "hashCodes"]))
        .relocate()
        .unwrap();
}

/// The key in Bazel's program.
fn key(file: &[u8]) -> String {
    let central = memchr::memmem::rfind(file, b"install_base_key").unwrap();
    let name = memchr::memmem::rfind(&file[..central], b"install_base_key").unwrap() + 16;
    String::from_utf8(file[name..name + 32].to_vec()).unwrap()
}

/// `zip` as it must be in a prefix, with `key`.
fn expected(mut zip: Zip, mut server: Vec<Member>, paths: &Paths, key: &str) -> Zip {
    let change = |contents: &mut Vec<u8>| {
        assert!(paths.rewrite(contents).unwrap());
    };
    change(&mut zip.script);
    change(&mut server[1].contents);
    change(&mut server[2].contents);
    change(&mut zip.members[3].contents);
    change(&mut zip.members[4].contents);
    change(&mut server[6].contents);
    let mut rules = archive(vec![
        member("rules.bzl", "def rule(): pass", false),
        member("python.bzl", rules(), false),
    ]);
    change(&mut rules.members[1].contents);
    server[4].contents = rules.build();
    change(&mut zip.members[6].contents);
    zip.members[0].contents = archive(server).build();
    zip.members[5].contents = key.into();
    zip
}

#[test]
fn bazel_is_rewritten_with_all_it_unpacks() {
    let mut keys = Vec::new();
    // Offsets from the start of the archive or of the file.
    for own_offsets in [true, false, true] {
        let zip = || Zip {
            own_offsets,
            ..program(server())
        };
        let installed = Installed::new(&zip().build());
        let report = installed.relocate().unwrap();
        assert_eq!(report.elf_files_changed, 1);
        let file = fs::read(installed.program()).unwrap();
        let key = key(&file);
        assert!(key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let expected = expected(zip(), server(), &installed.paths(), &key);
        assert!(file == expected.build());
        assert_eq!(installed.verify().unwrap(), report);
        assert_ne!(key, KEY);
        keys.push(key);
    }
    // Every prefix here has another name.
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 3);
}

/// The same path is in both, but not all else.
#[test]
fn the_key_depends_on_every_member() {
    let paths = Paths::new(Path::new("/home/user/.p"), &jq()).unwrap();
    let new_key = |build: &str| {
        let mut zip = program(server());
        zip.members[2].contents = build.into();
        let file = zip.build();
        let report = &mut Report::default();
        let new = binary::bazel::rewrite(&file, &paths, report, || None).unwrap();
        key(&new.unwrap())
    };
    assert_eq!(new_key("a"), new_key("a"));
    assert_ne!(new_key("a"), new_key("b"));
}

/// Another version of the compressor writes other bytes.
#[test]
fn an_existing_bazel_can_be_compressed_otherwise() {
    let base = || {
        let mut zip = program(server());
        // The one deflated member that doesn't change is the same at any level.
        zip.members[2].contents.clear();
        zip
    };
    let installed = Installed::new(&base().build());
    installed.relocate().unwrap();
    let path = installed.program();
    let file = fs::read(&path).unwrap();
    let write = |zip: &Zip| {
        let data = zip.build();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&path, &data).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
        data
    };
    let make = |change: &dyn Fn(&mut Zip)| {
        let mut zip = expected(base(), server(), &installed.paths(), &key(&file));
        change(&mut zip);
        zip
    };
    let other = write(&make(&|zip| zip.fast = true));
    assert_ne!(other.len(), file.len());
    installed.verify().unwrap();
    // Not with other contents.
    write(&make(&|zip| {
        zip.fast = true;
        *zip.members[3].contents.last_mut().unwrap() ^= 1;
    }));
    installed.verify().unwrap_err();
    write(&make(&|zip| zip.members[5].contents = KEY.into()));
    installed.verify().unwrap_err();
}

fn refused(what: &str, file: &[u8]) -> String {
    let installed = Installed::new(file);
    let error = installed.relocate().expect_err(what);
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    error.to_string()
}

#[test]
fn bazel_with_a_reference_that_cannot_be_changed_is_refused() {
    let path = &jq()[0].store_path;
    let wide: Vec<u8> = path.bytes().flat_map(|byte| [byte, 0]).collect();
    let gzip = b"\x1f\x8b\x08\0\0\0\0\0\0\0".to_vec();
    let compressed = archive(vec![member("a", path.repeat(3), true)]).build();
    let mut unusual = archive(vec![member("a\0b", path.repeat(3), true)]).build();
    // No header that looks like one, but the end record.
    unusual[4] = 64;
    let text = |more: &[u8]| [path.as_bytes(), more].concat();
    let kinds: [(&str, Vec<u8>); 16] = [
        ("text with a zero", text(b"\0")),
        ("text with another control character", text(b"\x1b[0m")),
        ("text with one of Latin-1", text("\u{85}".as_bytes())),
        ("text in another encoding", text(b"\n\xfcber\n")),
        (
            "signed text",
            text(b"\n-----BEGIN PGP SIGNATURE-----\n\nx\n-----END PGP SIGNATURE-----\n"),
        ),
        ("disk image", disk(qcow2::with(path.as_bytes()))),
        ("UTF-16", wide.clone()),
        ("gzip", gzip.clone()),
        ("static library", library(path.as_bytes())),
        ("compressed file in a library", library(&gzip)),
        ("UTF-16 in a library", library(&wide)),
        ("cut library", library(b"abcdef")[..70].to_vec()),
        ("compressed member", compressed.clone()),
        ("archive in a file", [b"x", &compressed[..]].concat()),
        ("archive with another start", unusual),
        ("code of a class", class(&["x"], path.as_bytes())),
    ];
    for (what, contents) in kinds {
        for deflated in [false, true] {
            // Beside the server, and in it.
            let mut zip = program(server());
            let new = member("new", contents.clone(), deflated);
            zip.members.insert(1, new);
            refused(what, &zip.build());
            let mut server = server();
            server.push(member("new", contents.clone(), deflated));
            refused(what, &program(server).build());
        }
    }
    // A deflated member of the server would get another length.
    let mut compressed = server();
    compressed[2].deflated = true;
    let error = refused("deflated library", &program(compressed).build());
    assert!(error.contains("A-server.jar"), "{error}");

    let mut names = server();
    names.push(member(path, "", false));
    refused("name in the server", &program(names).build());
    let mut names = program(server());
    names.members.push(member(path, "", false));
    refused("name", &names.build());
    let mut comment = program(server());
    comment.comment = path.clone().into();
    refused("comment", &comment.build());
}

#[test]
fn a_signed_server_is_refused() {
    for (name, contents) in [
        (
            "META-INF/MANIFEST.MF",
            "Name: a\r\nSHA-256-Digest: eA==\r\n",
        ),
        ("META-INF/KEY.SF", "Signature-Version: 1.0\r\n"),
        ("meta-inf/key.rsa", "x"),
        ("META-INF/SIG-KEY", "x"),
    ] {
        let mut server = server();
        server.push(member(name, contents, true));
        let error = refused(name, &program(server).build());
        assert!(error.contains("signed"), "{error}");
    }
}

#[test]
fn a_damaged_bazel_is_refused() {
    let file = program(server()).build();
    let start = tool().len();
    let wrapper = memchr::memmem::find(&file, b"process-wrapper").unwrap();
    let stored = memchr::memmem::find(&file, b"stored-tool").unwrap();
    for (what, at) in [
        ("CRC-32", start + 14),
        ("deflated data", wrapper + 40),
        ("stored data", stored + 100),
    ] {
        let mut damaged = file.clone();
        damaged[at] ^= 1;
        refused(what, &damaged);
    }
    let central = memchr::memmem::rfind(&file, b"install_base_key").unwrap() - 46;
    let first = {
        let mut at = central;
        while let Some(before) = memchr::memmem::rfind(&file[..at], b"PK\x01\x02") {
            at = before;
            if file[at + 46..].starts_with(b"A-server.jar") {
                break;
            }
        }
        at
    };
    refused("gap", &[&file[..first], b"x", &file[first..]].concat());
    refused("data behind it", &[&file[..], b"x"].concat());
    let mut another = program(server());
    another
        .script
        .extend(archive(vec![member("a", "b", false)]).build());
    refused("another archive", &another.build());
    let path = &jq()[0].store_path;
    let hidden = archive(vec![member("a", path.repeat(3), true)]).build();
    // An extra field of an unknown kind.
    let field = [b"xx", &(hidden.len() as u16).to_le_bytes()[..], &hidden].concat();
    let mut extra = program(server());
    extra.members[2].extra = field.clone();
    let error = refused("archive in an extra field", &extra.build());
    assert!(error.contains("another ZIP"), "{error}");
    let mut inner = server();
    inner[5].extra = field;
    refused("the same in the server", &program(inner).build());
    let mut stream = program(server());
    stream.members[3].streamed = true;
    let error = refused("stream", &stream.build());
    assert!(error.contains("stream"), "{error}");
    let mut tool = program(server());
    // The size of the first segment.
    tool.members[3].contents[96..104].fill(0xff);
    refused("damaged tool", &tool.build());
    let mut two = program(server());
    two.members
        .insert(0, member("install_base_key", KEY, false));
    refused("two keys", &two.build());
    for key in ["", "0123", &KEY.to_uppercase(), &KEY.replace('0', "g")] {
        let mut zip = program(server());
        zip.members[5].contents = key.into();
        refused("another key", &zip.build());
    }
    tree::with_input_limit(file.len() as u64 + 5000, || refused("limit", &file));
}

/// The launcher of Bazel 7 has the path of its settings in constants of 16
/// bytes, and the end of the name in an instruction.
#[test]
fn a_path_that_ends_in_an_instruction_of_bazel_is_rewritten() {
    let path = &jq()[0].store_path;
    let (constants, rest) = path.split_at((path.len() - 1) / 16 * 16);
    let at = tool().len();
    assert!(at.is_multiple_of(16) && constants.len() > 45);
    let mut file = tool();
    // movabs, between the headers and the path of the loader.
    let code = [&[0x48, 0xb9], rest.as_bytes()].concat();
    file[0x100..0x100 + code.len()].copy_from_slice(&code);
    file.extend(format!("{constants}src/main.cc\0").into_bytes());

    let mut zip = program(server());
    zip.script = file.clone();
    zip.members[4].contents = file.clone();
    let installed = Installed::new(&zip.build());
    installed.relocate().unwrap();
    let new = fs::read(installed.program()).unwrap();
    let local = installed.paths().by_source[path].clone();
    let local = local.to_str().unwrap();
    assert!(local.ends_with(rest));
    let expected = [&local[..constants.len()], "src/main.cc\0"].concat();
    let found: Vec<_> = memchr::memmem::find_iter(&new, &expected).collect();
    assert_eq!((found.len(), found[0]), (2, at));
    assert_eq!(new[0x100..0x100 + code.len()], code);
    assert!(memchr::memmem::find(&new, b"/nix/store").is_none());
}

/// A digest of a file that changes would be wrong then.
#[test]
fn a_checksum_of_a_file_that_changes_is_refused() {
    let script = script();
    let base64 = |digest: &[u8]| {
        let url = BASE64URL.encode(digest);
        [BASE64.encode(digest), url.replace('=', ""), url]
    };
    let [sha256, sha256_short, _] = base64(&Sha256::digest(&script));
    let [sha384, ..] = base64(&Sha384::digest(&script));
    let [sha512, sha512_short, sha512_url] = base64(&Sha512::digest(&script));
    let digests = [
        HEXLOWER.encode(&Md5::digest(&script)),
        HEXLOWER.encode(&Sha1::digest(&script)),
        HEXUPPER.encode(&Sha256::digest(&script)),
        HEXLOWER.encode(&Sha384::digest(&script)),
        format!("sha512/{}", HEXLOWER.encode(&Sha512::digest(&script))),
        BASE64.encode(&Md5::digest(&script)),
        BASE64.encode(&Sha1::digest(&script)),
        format!("sha256-{sha256}"),
        format!("sha256/{sha256}"),
        format!("sha384-{sha384}"),
        format!("sha512-{sha512}"),
        sha512_url,
        // Behind the length of a string in a class file.
        format!("+{sha256_short}"),
        format!("X{sha512}"),
        format!("V{sha512_short}"),
    ];
    for digest in digests {
        let lock = || member("lock.json", format!("{{\"tool\": \"{digest}\"}}"), true);
        let mut zip = program(server());
        zip.members.insert(1, lock());
        let error = refused(&digest, &zip.build());
        assert!(error.contains("checksum"), "{error}");
        // The list is in the server, and before the file.
        let mut server = server();
        server.insert(0, lock());
        let error = refused(&digest, &program(server).build());
        assert!(error.contains("checksum"), "{error}");
        // A digest of something else.
        let mut zip = program(self::server());
        zip.members.insert(
            1,
            member("lock.json", digest.chars().rev().collect::<String>(), true),
        );
        Installed::new(&zip.build()).relocate().unwrap();
    }
}

#[test]
fn a_checksum_in_a_header_or_an_inner_archive_is_refused() {
    let digest = HEXLOWER.encode(&Sha256::digest(script()));
    let name = format!("cas/{digest}");
    let mut named = program(server());
    named.members.insert(1, member(&name, "x", true));
    let mut comment = program(server());
    comment.comment = digest.clone().into_bytes();
    let mut extra = program(server());
    let len = u16::try_from(digest.len()).unwrap().to_le_bytes();
    extra.members[1].extra = [b"xx", &len[..], digest.as_bytes()].concat();
    // Compressed, in a stored and in a compressed archive.
    let list = || archive(vec![member("list", digest.clone(), true)]).build();
    let [stored, deflated] = [false, true].map(|deflated| {
        let mut zip = program(server());
        zip.members.insert(1, member("lists.zip", list(), deflated));
        zip
    });
    for zip in [named, comment, extra, stored, deflated] {
        let error = refused("digest", &zip.build());
        assert!(error.contains("setup.sh"), "{error}");
        assert!(error.contains("checksum"), "{error}");
    }
}

#[test]
fn a_signature_of_a_file_that_changes_is_refused() {
    let with = |name: &str, contents: &str| {
        let mut zip = program(server());
        zip.members.insert(1, member(name, contents, true));
        zip.build()
    };
    let kinds = "asc ASC minisig p7s sig Sig sign sigstore sigstore.json";
    for kind in kinds.split(' ') {
        let error = refused(kind, &with(&format!("tools/setup.sh.{kind}"), "x"));
        assert!(error.contains("setup.sh"), "{error}");
        assert!(error.contains("signed file"), "{error}");
        // Of a file that stays.
        let file = with(&format!("tools/BUILD.{kind}"), "x");
        Installed::new(&file).relocate().unwrap();
        // The signature itself has a store path.
        let error = refused(kind, &with(&format!("tools/BUILD.{kind}"), &script()));
        assert!(error.contains("signed file"), "{error}");
        // The key changes with any other file.
        let error = refused(kind, &with(&format!("install_base_key.{kind}"), "x"));
        assert!(error.contains("install_base_key is signed"), "{error}");
    }
    let digest = HEXLOWER.encode(&Sha256::digest(KEY));
    let error = refused("key", &with("list", &digest));
    assert!(error.contains("install_base_key"), "{error}");
    assert!(error.contains("checksum"), "{error}");
    for kind in [
        "PGP SIGNATURE",
        "PGP SIGNED MESSAGE",
        "SSH SIGNATURE",
        "PKCS7",
        "PKCS #7 SIGNED DATA",
        "CMS",
    ] {
        let block = format!("-----BEGIN {kind}-----\nx\n-----END {kind}-----\n");
        let error = refused(kind, &with("a", &format!("{}{block}", script())));
        assert!(error.contains("signed text"), "{error}");
        Installed::new(&with("a", &block)).relocate().unwrap();
    }
}

/// Room for more would take much memory.
#[test]
fn only_so_many_files_can_change() {
    let mut digests = Digests::default();
    assert!((0..1 << 16).all(|n: u32| digests.change("a", &n.to_le_bytes())));
    assert!(!digests.change("b", b"b"));
    let text = |n: u32| HEXUPPER.encode(&Sha384::digest(n.to_le_bytes()));
    let search = digests.search();
    assert_eq!(search.find(text(1 << 15).as_bytes()), Some("a"));
    assert_eq!(search.find(text(1 << 16).as_bytes()), None);
}

#[test]
fn the_error_for_a_disk_image_says_why() {
    let mut zip = program(server());
    let image = qcow2::with(jq()[0].store_path.as_bytes());
    zip.members.insert(1, member("a.zip", disk(image), false));
    let error = refused("disk image", &zip.build());
    assert!(
        error.contains("snapshots.img: QCOW2 disk image in Bazel's archive has a store path"),
        "{error}"
    );
}

/// The rewrite is only for programs that would be refused.
#[test]
fn bazel_that_needs_no_new_archive_keeps_it() {
    // No path that a search finds, as in a Bazel from elsewhere.
    let mut zip = program(server());
    zip.script = support::elf("/lib64/ld.so", "/lib");
    zip.members.remove(4);
    let file = zip.build();
    let installed = Installed::new(&file);
    installed.relocate().unwrap();
    assert!(fs::read(installed.program()).unwrap() == file);

    // Only the program itself has one. The server's archives are fine too.
    let mut plain = server();
    plain.drain(1..3);
    plain.truncate(2);
    let mut zip = program(plain);
    zip.members.truncate(6);
    zip.members.drain(3..5);
    let file = zip.build();
    let installed = Installed::new(&file);
    installed.relocate().unwrap();
    assert!(installed.paths().rewrite(&mut zip.script).unwrap());
    assert!(fs::read(installed.program()).unwrap() == zip.build());
}

/// Renaming the store directory, for a build, still refuses it.
#[test]
fn a_renamed_store_refuses_bazel() {
    let paths = Paths::store(Path::new("/tmp/abcde"), &jq()).unwrap();
    let mut file = program(server()).build();
    let error = binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
}
