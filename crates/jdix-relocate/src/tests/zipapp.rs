//! A script before a ZIP archive and an ELF image around one are outside the
//! archive's checksums, so they are rewritten if nothing in the archive names a
//! store path.

use super::store::{TOOL, sources, store_dir};
use super::{input, jq, private, relocate, support};
use crate::{Report, binary, paths::Paths, relocate_store, restore_store};
use flate2::{Compression, Crc, write::DeflateEncoder};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// A ZIP, with the parts a test may damage.
#[derive(Default)]
pub(super) struct Zip {
    pub(super) script: Vec<u8>,
    pub(super) members: Vec<Member>,
    pub(super) comment: Vec<u8>,
    /// Count offsets from the start of the archive, as Erlang does, not of
    /// the file, as Python's zipapp does.
    pub(super) own_offsets: bool,
    /// Compress less.
    pub(super) fast: bool,
}

pub(super) struct Member {
    pub(super) name: Vec<u8>,
    pub(super) contents: Vec<u8>,
    pub(super) deflated: bool,
    /// Extra fields of the local header.
    pub(super) extra: Vec<u8>,
    /// Written as a stream: the checksum and sizes follow the data.
    pub(super) streamed: bool,
}

pub(super) fn member(name: &str, contents: impl Into<Vec<u8>>, deflated: bool) -> Member {
    Member {
        name: name.into(),
        contents: contents.into(),
        deflated,
        extra: Vec::new(),
        streamed: false,
    }
}

impl Zip {
    fn new(script: String) -> Self {
        Self {
            script: script.into_bytes(),
            members: vec![
                member("app/ebin/app.beam", vec![7; 3000], true),
                member("app/README", "stored text", false),
                member("app/empty", "", false),
            ],
            comment: b"a comment".to_vec(),
            own_offsets: true,
            fast: false,
        }
    }

    pub(super) fn build(&self) -> Vec<u8> {
        let mut zip = self.script.clone();
        let base = if self.own_offsets { zip.len() } else { 0 };
        let mut central = Vec::new();
        for member in &self.members {
            let mut crc = Crc::new();
            crc.update(&member.contents);
            let data = if member.deflated {
                let level = if self.fast {
                    Compression::fast()
                } else {
                    Compression::default()
                };
                let mut encoder = DeflateEncoder::new(Vec::new(), level);
                encoder.write_all(&member.contents).unwrap();
                encoder.finish().unwrap()
            } else {
                member.contents.clone()
            };
            let mut shared = vec![
                20,
                0,
                if member.streamed { 8 } else { 0 },
                0,
                if member.deflated { 8 } else { 0 },
                0,
            ];
            shared.extend([1, 2, 3, 4]); // Time and date.
            shared.extend(crc.sum().to_le_bytes());
            shared.extend((data.len() as u32).to_le_bytes());
            shared.extend((member.contents.len() as u32).to_le_bytes());
            shared.extend((member.name.len() as u16).to_le_bytes());
            central.extend(b"PK\x01\x02\x14\x03");
            central.extend(&shared);
            central.extend([0; 12]);
            central.extend(((zip.len() - base) as u32).to_le_bytes());
            central.extend(&member.name);
            zip.extend(b"PK\x03\x04");
            let recorded = shared[10..22].to_vec();
            if member.streamed {
                shared[10..22].fill(0);
            }
            zip.extend(&shared);
            zip.extend((member.extra.len() as u16).to_le_bytes());
            zip.extend(&member.name);
            zip.extend(&member.extra);
            zip.extend(data);
            if member.streamed {
                zip.extend(b"PK\x07\x08");
                zip.extend(recorded);
            }
        }
        let start = zip.len() - base;
        zip.extend(&central);
        zip.extend(b"PK\x05\x06\0\0\0\0");
        zip.extend((self.members.len() as u16).to_le_bytes());
        zip.extend((self.members.len() as u16).to_le_bytes());
        zip.extend((central.len() as u32).to_le_bytes());
        zip.extend((start as u32).to_le_bytes());
        zip.extend((self.comment.len() as u16).to_le_bytes());
        zip.extend(&self.comment);
        zip
    }
}

fn script(path: &str) -> String {
    format!("#!{path}/bin/escript\n%% \n%%! -escript main app\n")
}

/// Relocating into a prefix and renaming the store directory.
fn both() -> [Paths; 2] {
    [
        Paths::new(Path::new("/home/user/.p"), &jq()).unwrap(),
        Paths::store(Path::new("/tmp/abcde"), &jq()).unwrap(),
    ]
}

fn refused(what: &str, file: &[u8]) {
    for paths in both() {
        let error =
            binary::rewrite(&mut file.to_vec(), &paths, &mut Report::default()).expect_err(what);
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    }
}

#[test]
fn a_script_before_a_zip_is_rewritten() {
    let path = &jq()[0].store_path;
    for own_offsets in [true, false] {
        let zip = Zip {
            own_offsets,
            ..Zip::new(script(path))
        };
        let file = zip.build();
        for paths in both() {
            let mut expected = zip.script.clone();
            assert!(paths.rewrite(&mut expected).unwrap());
            assert_eq!(expected.len(), zip.script.len());
            expected.extend(&file[zip.script.len()..]);
            let mut data = file.clone();
            let mut report = Report::default();
            assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
            assert_eq!(data, expected);
            assert_eq!(report.text_files_changed, 1);
        }
    }
}

#[test]
fn a_relocated_script_before_a_zip_stays_executable() {
    let objects = jq();
    let (source, output) = (private(), private());
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let zip = Zip::new(script(&objects[0].store_path));
    let file = input(source.path(), &objects[5]).join("app");
    fs::write(&file, zip.build()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let report = relocate(source.path(), output.path(), output.path(), &objects).unwrap();
    let app = report.objects[5].path.join("app");
    let mode = fs::metadata(&app).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
    let interpreter = report.objects[0].path.to_str().unwrap();
    let mut expected = script(interpreter).into_bytes();
    assert_eq!(expected.len(), zip.script.len());
    expected.extend(&zip.build()[zip.script.len()..]);
    assert_eq!(fs::read(app).unwrap(), expected);
}

/// In a renamed store, a shell script before a ZIP has its words renamed as
/// one alone in a file does, whether or not it also names a store path. The
/// archive's own mentions of the directory stay.
#[test]
fn words_of_a_shell_script_before_a_zip_are_renamed() {
    let store = store_dir();
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let bin = trees[0].1.join("bin");
    let zips = [TOOL, ""].map(|tool| {
        let mut zip = Zip::new(format!(
            "#!{tool}/bin/sh\nls /nix/store\nexec unzip -p \"$0\"\n"
        ));
        zip.members
            .push(member("run.sh", "#!/bin/sh\nls /nix/store\n", false));
        zip
    });
    for (n, zip) in zips.iter().enumerate() {
        fs::write(bin.join(format!("app{n}")), zip.build()).unwrap();
    }
    let report = relocate_store(&trees, store.path()).unwrap();
    let copied = report.objects[0].path.join("bin");
    let target = source.path().join("restored");
    restore_store(&copied, &target, store.path(), &[]).unwrap();
    let directory = store.path().to_str().unwrap();
    for (n, zip) in zips.iter().enumerate() {
        let name = format!("app{n}");
        let original = zip.build();
        let mut expected = String::from_utf8(zip.script.clone())
            .unwrap()
            .replace("/nix/store", directory)
            .into_bytes();
        expected.extend(&original[zip.script.len()..]);
        assert_eq!(fs::read(copied.join(&name)).unwrap(), expected, "{name}");
        let time = fs::metadata(copied.join(&name)).unwrap().modified();
        let age = time.unwrap().duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(age.as_secs(), u64::from(binary::RENAMED_MTIME), "{name}");
        assert_eq!(fs::read(target.join(&name)).unwrap(), original, "{name}");
    }
}

/// Restoring a build's store directory also changes stored members, which the
/// ZIP's checksums cover. Relocation then refuses the file.
#[test]
fn a_zip_that_a_restore_changed_is_refused() {
    let store = store_dir();
    let directory = store.path().to_str().unwrap();
    let mut zip = Zip::new(script(&jq()[0].store_path));
    zip.members.push(member("app/data", directory, false));
    let built = tempfile::tempdir().unwrap();
    let target = built.path().join("restored");
    let source = built.path().join("app");
    fs::write(&source, zip.build()).unwrap();
    restore_store(&source, &target, store.path(), &[]).unwrap();
    let restored = fs::read(&target).unwrap();
    assert_ne!(restored, zip.build());
    let error = binary::rewrite(&mut restored.clone(), &both()[0], &mut Report::default());
    assert_eq!(error.unwrap_err().kind(), ErrorKind::Unsupported);
}

#[test]
fn a_reference_in_the_zip_is_refused() {
    let path = &jq()[0].store_path;
    let zip = || Zip::new(script(path));
    for deflated in [false, true] {
        // Also where the inflated contents are read in two pieces.
        for before in [0, 10, 65_500, 65_536, 131_050] {
            let mut contents = vec![b' '; before];
            contents.extend(path.as_bytes());
            // Twice, so that deflating does not leave it as it is.
            contents.extend(path.as_bytes());
            let mut zip = zip();
            zip.members.push(member("app/data", contents, deflated));
            let file = zip.build();
            let visible = crate::paths::next_reference(&file[zip.script.len()..], 0);
            assert_eq!(visible.is_none(), deflated, "{before}");
            refused(&format!("member {deflated} {before}"), &file);
        }
    }
    let mut comment = zip();
    comment.comment = path.clone().into_bytes();
    refused("comment", &comment.build());
    let mut name = zip();
    name.members.push(member(&path[1..], "", false));
    name.members.push(member(path, "", false));
    refused("name", &name.build());
    let mut extra = zip();
    extra.members[1].extra = path.clone().into_bytes();
    refused("extra field", &extra.build());
}

/// Each change leaves a file that still has the script's reference, and that
/// some ZIP readers would accept. Renaming the store directory does not take
/// all of them for a ZIP, and accepts any other format.
#[test]
fn a_damaged_zip_after_a_script_is_refused() {
    let refused = |what: &str, file: &[u8]| {
        let error = binary::rewrite(&mut file.to_vec(), &both()[0], &mut Report::default())
            .expect_err(what);
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    };
    let zip = Zip::new(script(&jq()[0].store_path));
    let file = zip.build();
    let script = zip.script.len();
    let find = |signature: &[u8]| memchr::memmem::rfind(&file, signature).unwrap();
    let end = find(b"PK\x05\x06");
    let central = memchr::memmem::find(&file, b"PK\x01\x02").unwrap();

    refused("trailing byte", &[&file[..], b"x"].concat());
    refused("missing byte", &file[..file.len() - 1]);
    let gap = |at: usize| [&file[..at], b"x", &file[at..]].concat();
    refused("before the first member", &gap(script));
    refused("before the directory", &gap(central));
    refused("before the end record", &gap(end));

    // Every byte of the directory and end record that is not free to vary:
    // the maker's version, attributes and the comment's text.
    for at in central..end + 22 {
        let record = zip.members.iter().scan(central, |start, member| {
            let this = *start;
            *start += 46 + member.name.len();
            Some(this)
        });
        let field = at - record.filter(|&start| start <= at).last().unwrap();
        if at < end && matches!(field, 4 | 5 | 36..=41) {
            continue;
        }
        let mut damaged = file.clone();
        damaged[at] ^= 0x11;
        refused(&format!("directory byte {at}"), &damaged);
    }
    // A local header's fields, its member's data and its extra length.
    for at in (script..script + 60).chain(central - 60..central) {
        let mut damaged = file.clone();
        damaged[at] ^= 0x11;
        refused(&format!("member byte {at}"), &damaged);
    }

    let mut hidden = Zip::new(String::from_utf8(zip.script.clone()).unwrap());
    hidden.comment = file[end..].to_vec();
    refused("end record in a comment", &hidden.build());
    let mut empty = Zip::new(String::from_utf8(zip.script.clone()).unwrap());
    empty.members.clear();
    refused("no member", &empty.build());
}

#[test]
fn only_a_text_script_that_ends_its_line_may_come_before_a_zip() {
    let path = &jq()[0].store_path;
    for before in [
        format!("#!{path}/bin/escript"),
        format!("#!{path}/bin/escript\n\0\n"),
        format!("{path}/bin/escript\n"),
    ] {
        refused(&before.clone(), &Zip::new(before).build());
    }
    let mut zip = Zip::new(script(path));
    zip.script.extend(b"\xff\n");
    refused("not UTF-8", &zip.build());
}

/// The launcher of coursier: a shell script and a JAR whose members were all
/// written as streams, as Java does.
fn streamed(path: &str) -> Zip {
    let mut zip = Zip::new(script(path));
    zip.members = vec![
        member("META-INF/MANIFEST.MF", "Main-Class: a.B\n", true),
        member("a/B.class", vec![7; 3000], true),
        member("a/empty", "", true),
    ];
    for member in &mut zip.members {
        member.streamed = true;
    }
    zip
}

#[test]
fn a_script_before_a_zip_with_data_descriptors_is_rewritten() {
    let path = &jq()[0].store_path;
    for (own_offsets, mixed) in [(true, false), (false, false), (true, true)] {
        let mut zip = streamed(path);
        zip.own_offsets = own_offsets;
        // Java marks a JAR with an empty field.
        zip.members[0].extra = vec![0xfe, 0xca, 0, 0];
        if mixed {
            zip.members.push(member("stored", "text", false));
            zip.members.push(member("sized", "text", true));
        }
        let file = zip.build();
        for paths in both() {
            let mut expected = zip.script.clone();
            assert!(paths.rewrite(&mut expected).unwrap());
            assert_eq!(expected.len(), zip.script.len());
            expected.extend(&file[zip.script.len()..]);
            let mut data = file.clone();
            binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
            assert!(data == expected);
        }
        // Also as the data of a program.
        let mut inner = Zip::new(String::new());
        inner.members = zip.members;
        let mut image = elf_around(&mut inner, 9);
        binary::rewrite(&mut image, &both()[0], &mut Report::default()).unwrap();
    }
}

/// A data descriptor counts as much as a header.
#[test]
fn a_zip_with_other_data_descriptors_is_refused() {
    let path = jq()[0].store_path.clone();
    let refused = |what: &str, file: &[u8]| {
        let error = binary::rewrite(&mut file.to_vec(), &both()[0], &mut Report::default())
            .expect_err(what);
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    };
    let zip = streamed(&path);
    let file = zip.build();
    let find =
        |signature: &[u8]| -> Vec<usize> { memchr::memmem::find_iter(&file, signature).collect() };
    let (locals, descriptors) = (find(b"PK\x03\x04"), find(b"PK\x07\x08"));
    let central = find(b"PK\x01\x02")[0];
    assert_eq!((locals.len(), descriptors.len()), (3, 3));
    // Every byte of the headers, data and descriptors. The last bits of
    // deflated data are padding.
    for at in locals[0]..central {
        for flip in [0x01, 0x80] {
            if flip == 0x80 && descriptors.contains(&(at + 1)) {
                continue;
            }
            let mut damaged = file.clone();
            damaged[at] ^= flip;
            refused(&format!("byte {at} by {flip}"), &damaged);
        }
    }
    // The numbers of the directory in the local header as well.
    let mut both_places = file.clone();
    both_places.copy_within(descriptors[0] + 4..descriptors[0] + 16, locals[0] + 14);
    refused("sizes in both places", &both_places);

    // These move what follows, so the archive is written again.
    let rebuild = |change: &dyn Fn(&mut Vec<u8>)| {
        let members = &file[locals[0]..central];
        let first = locals[1] - locals[0];
        let mut one = members[..first].to_vec();
        change(&mut one);
        let moved = one.len() as i64 - first as i64;
        let mut out = file[..locals[0]].to_vec();
        out.extend(one);
        out.extend(&file[locals[1]..]);
        // Offsets of the second and third member and of the directory.
        let shift = |out: &mut Vec<u8>, at: usize| {
            let at = (at as i64 + moved) as usize;
            let value = u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
            let value = (i64::from(value) + moved) as u32;
            out[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        for record in &find(b"PK\x01\x02")[1..] {
            shift(&mut out, record + 42);
        }
        shift(&mut out, find(b"PK\x05\x06")[0] + 16);
        out
    };
    let accepted = rebuild(&|_| {});
    assert!(accepted == file);
    refused(
        "no descriptor",
        &rebuild(&|one| one.truncate(one.len() - 16)),
    );
    refused(
        "no signature",
        &rebuild(&|one| {
            let at = one.len() - 16;
            one.drain(at..at + 4);
        }),
    );
    refused(
        "sizes of ZIP64",
        &rebuild(&|one| {
            let at = one.len() - 8;
            one.splice(at + 4..at + 4, [0; 4]);
            one.extend([0; 4]);
        }),
    );
    refused(
        "two descriptors",
        &rebuild(&|one| {
            let at = one.len() - 16;
            one.extend_from_within(at..);
        }),
    );
    refused(
        "a gap before it",
        &rebuild(&|one| {
            let at = one.len() - 16;
            one.insert(at, 0);
        }),
    );
    refused("a gap after it", &rebuild(&|one| one.push(0)));

    let case = |what: &str, change: &dyn Fn(&mut Zip)| {
        let mut zip = streamed(&path);
        change(&mut zip);
        refused(what, &zip.build());
    };
    // Its end can't be told from the contents.
    case("a stored stream", &|zip| zip.members[1].deflated = false);
    // Some readers expect longer sizes after a field of ZIP64.
    let zip64 = [&[1, 0, 16, 0][..], &[0; 16]].concat();
    for (what, extra) in [
        ("a field of ZIP64", zip64.clone()),
        ("a later one", [&[0xfe, 0xca, 0, 0][..], &zip64].concat()),
        ("a cut field", vec![0xfe, 0xca, 1, 0]),
        ("a cut header", vec![0xfe, 0xca, 0]),
    ] {
        case(what, &|zip| zip.members[1].extra = extra.clone());
    }
    case("a path in a stream", &|zip| {
        zip.members[1].contents = path.repeat(2).into_bytes();
    });
    // A descriptor where neither header announces one.
    let mut unannounced = file.clone();
    unannounced[locals[0] + 6] = 0;
    unannounced[central + 8] = 0;
    unannounced.copy_within(descriptors[0] + 4..descriptors[0] + 16, locals[0] + 14);
    refused("an unannounced descriptor", &unannounced);
    crate::tree::with_input_limit(3000, || refused("limit", &file));
}

/// Members too large to read in bounded time are refused.
#[test]
fn a_zip_that_inflates_past_the_limit_is_refused() {
    let zip = Zip::new(script(&jq()[0].store_path)).build();
    crate::tree::with_input_limit(3000, || refused("limit", &zip));
}

/// Without a reference in the script, the file is copied as it is.
#[test]
fn a_zip_whose_script_names_no_store_path_is_unchanged() {
    let mut zip = Zip::new("#!/usr/bin/env escript\n".to_owned());
    let path = &jq()[0].store_path;
    zip.members.push(member("data", path.repeat(20), true));
    for paths in both() {
        let file = zip.build();
        let mut data = file.clone();
        assert!(!binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap());
        assert_eq!(data, file);
    }
}

/// An ELF image with a ZIP in its data, and `after` behind it.
fn elf_around(zip: &mut Zip, after: usize) -> Vec<u8> {
    let path = &jq()[0].store_path;
    zip.script = support::elf(&format!("{path}/lib/ld.so"), &format!("{path}/lib"));
    let mut file = zip.build();
    file.extend(vec![0; after]);
    file
}

/// As in MuPDF's library, whose hyphenation patterns end 15 KB before the file.
#[test]
fn an_elf_image_around_a_zip_is_rewritten() {
    for (own_offsets, after) in [(true, 0), (true, 1), (true, 15_510), (false, 0), (false, 9)] {
        let mut zip = Zip {
            own_offsets,
            ..Zip::new(String::new())
        };
        let file = elf_around(&mut zip, after);
        assert!(binary::archive_in(&file).unwrap() == Some("ZIP"));
        for paths in both() {
            let mut expected = zip.script.clone();
            assert!(!binary::rewrite(&mut expected, &paths, &mut Report::default()).unwrap());
            assert_ne!(expected, zip.script);
            expected.extend(&file[zip.script.len()..]);
            let mut data = file.clone();
            let mut report = Report::default();
            assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
            assert!(data == expected, "{own_offsets} {after}");
            assert_eq!(report.elf_files_changed, 1);
        }
    }
}

#[test]
fn an_elf_image_around_a_zip_with_a_reference_or_damage_is_refused() {
    let path = &jq()[0].store_path;
    let zip = || Zip::new(String::new());
    for deflated in [false, true] {
        let mut zip = zip();
        zip.members
            .push(member("data", path.repeat(2).into_bytes(), deflated));
        refused("member", &elf_around(&mut zip, 9));
    }
    let mut name = zip();
    name.members.push(member(path, "", false));
    refused("name", &elf_around(&mut name, 9));
    let mut comment = zip();
    comment.comment = path.clone().into_bytes();
    refused("comment", &elf_around(&mut comment, 9));

    let mut zip = zip();
    let file = elf_around(&mut zip, 9);
    let start = zip.script.len();
    let central = memchr::memmem::find(&file, b"PK\x01\x02").unwrap();
    // The CRC-32 in either header, a stored member's text and a gap.
    let text = memchr::memmem::find(&file, b"stored text").unwrap();
    for at in [start + 14, central + 16, text] {
        let mut damaged = file.clone();
        damaged[at] ^= 1;
        refused(&format!("byte {at}"), &damaged);
    }
    refused("gap", &[&file[..central], b"x", &file[central..]].concat());
    refused("cut comment", &file[..file.len() - 10]);
}

/// The ELF image, `between`, and a clean archive at the end.
fn elf_with(between: &[u8]) -> Vec<u8> {
    let clean = Zip::new(String::new()).build();
    elf_with_only(&[between, &clean].concat())
}

/// The ELF image and `archive`.
fn elf_with_only(archive: &[u8]) -> Vec<u8> {
    let path = &jq()[0].store_path;
    let image = support::elf(&format!("{path}/lib/ld.so"), &format!("{path}/lib"));
    [&*image, archive].concat()
}

/// A ZIP whose only member names a store path.
fn dirty(deflated: bool) -> Vec<u8> {
    let path = &jq()[0].store_path;
    let mut zip = Zip::new(String::new());
    zip.members = vec![member("data", path.repeat(2).into_bytes(), deflated)];
    zip.build()
}

#[test]
fn an_elf_image_with_another_zip_is_refused() {
    for deflated in [false, true] {
        let other = dirty(deflated);
        refused("before", &elf_with(&other));
        refused("far before", &elf_with(&[&*other, &[0; 70 << 10]].concat()));
        let clean = Zip::new(String::new()).build();
        for [members, comment] in [[&other, &clean], [&clean, &other]] {
            // The comment is the last thing, after its length.
            let end = members.len() - "a comment".len();
            let len = (comment.len() as u16).to_le_bytes();
            let outer = [&members[..end - 2], &len, comment].concat();
            refused("comment", &elf_with_only(&outer));
        }
        // A part of one: only its members, or only its central directory.
        let central = memchr::memmem::find(&other, b"PK\x01\x02").unwrap();
        refused("members", &elf_with(&other[..central]));
        refused("directory", &elf_with(&other[central..]));
        let after = [&*elf_with(b""), &other[..central]].concat();
        refused("after", &after);
    }
    // Clean as well: only one of them is checked.
    refused("clean", &elf_with(&Zip::new(String::new()).build()));
}

/// ZIP readers accept some headers that don't look like any here. The end
/// record gives such an archive away.
#[test]
fn an_elf_image_with_another_zip_of_unusual_headers_is_refused() {
    let path = &jq()[0].store_path;
    for deflated in [false, true] {
        for (what, name, version) in [
            ("empty name", "", 20),
            ("NUL", "a\0b", 20),
            ("version", "a", 64),
        ] {
            let mut zip = Zip::new(String::new());
            zip.members = vec![member(name, path.repeat(20).into_bytes(), deflated)];
            let mut other = zip.build();
            other[4] = version;
            let central = memchr::memmem::rfind(&other, b"PK\x01\x02").unwrap();
            other[central + 6] = version;
            refused(what, &elf_with(&other));
            refused(what, &elf_with(&[&*other, &[0; 70 << 10]].concat()));
            // With the ordinary one as its comment.
            let clean = Zip::new(String::new()).build();
            let cut = other.len() - "a comment".len();
            let len = (clean.len() as u16).to_le_bytes();
            let outer = [&other[..cut - 2], &len, &clean].concat();
            refused(what, &elf_with_only(&outer));
            // With a signature record between the directory and the end.
            let end = memchr::memmem::rfind(&other, b"PK\x05\x06").unwrap();
            let signed = [&other[..end], b"PK\x05\x05\x03\0abc", &other[end..]].concat();
            refused(what, &elf_with(&signed));
            // In a member, also with its directory in an earlier piece.
            for before in [0, (64 << 10) - 40] {
                let mut outer = Zip::new(String::new());
                let jar = [&vec![7; before], &*other].concat();
                outer.members.push(member("jar", jar, true));
                refused(what, &elf_around(&mut outer, 9));
            }
        }
    }
}

/// A zlib stream with the header byte `method`, for data that was deflated
/// after the preset `dictionary`.
fn zlib(method: u8, level: u32, dictionary: &[u8], contents: &[u8]) -> Vec<u8> {
    let adler = |bytes: &[u8]| {
        let (mut a, mut b) = (1, 0);
        for byte in bytes {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16 | a).to_be_bytes()
    };
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(level));
    encoder.write_all(dictionary).unwrap();
    let mut start = 0;
    if !dictionary.is_empty() {
        // Ends at a whole byte.
        encoder.flush().unwrap();
        start = encoder.get_ref().len();
    }
    encoder.write_all(contents).unwrap();
    let deflated = encoder.finish().unwrap().split_off(start);
    let flags = (level.min(3) as u8) << 6 | u8::from(!dictionary.is_empty()) << 5;
    let check = 31 - u16::from_be_bytes([method, flags]) % 31;
    let mut stream = vec![method, flags + check as u8];
    if !dictionary.is_empty() {
        stream.extend(adler(dictionary));
    }
    stream.extend(deflated);
    stream.extend(adler(contents));
    stream
}

#[test]
fn a_member_in_any_form_of_zlib_is_refused() {
    let path = &jq()[0].store_path;
    let long: String = (0..9000).map(|n| format!("{n} {path}\n")).collect();
    for contents in [path.repeat(3), long] {
        for window in 0..8 {
            for level in [1, 2, 6, 9] {
                // The path itself may come from the dictionary.
                for dictionary in ["", "some words before", path] {
                    let method = window << 4 | 8;
                    let data = zlib(method, level, dictionary.as_bytes(), contents.as_bytes());
                    // Without its end, unless hardly anything is left then.
                    let cut = (data.len() > 40).then(|| data[..data.len() - 6].to_vec());
                    for data in std::iter::once(data).chain(cut) {
                        for deflated in [false, true] {
                            let mut zip = Zip::new(String::new());
                            zip.members.push(member("data", data.clone(), deflated));
                            let what = format!("{method:x} {level} {dictionary:?} {deflated}");
                            refused(&what, &elf_around(&mut zip, 9));
                        }
                    }
                }
            }
        }
    }
}

/// Headers as liblzma writes them, and some that it reads but never writes.
#[test]
fn a_member_in_any_form_of_lzma_is_refused() {
    // 3, 0, 2 are the usual lc, lp and pb.
    for properties in [0x5d, 0, 0x5e, 0xd0, 216] {
        for dictionary in [0, 4096, 6144, 1 << 16, 3 << 19, 1 << 23, 5001, u32::MAX] {
            for contents in [u64::MAX, 1, 600, 5 << 30] {
                let mut file = vec![properties];
                file.extend(dictionary.to_le_bytes());
                file.extend(contents.to_le_bytes());
                file.extend(b"\0\x17\x9b\xc9\x11\x43");
                for deflated in [false, true] {
                    let mut zip = Zip::new(String::new());
                    zip.members.push(member("data", file.clone(), deflated));
                    let what = format!("{properties} {dictionary} {contents} {deflated}");
                    refused(&what, &elf_around(&mut zip, 9));
                }
            }
        }
    }
}

#[test]
fn data_that_is_no_lzma_is_accepted() {
    let table: Vec<u8> = (1..200_u32).flat_map(u32::to_le_bytes).collect();
    for contents in [
        vec![0; 500],
        table,
        b"]\n".to_vec(),
        b"a text without any zeros".to_vec(),
        // A program.
        [&support::elf("/lib/ld.so", "/lib")[..], &[0; 9]].concat(),
        // No such properties, no contents, or too many.
        b"\xe1\0\x10\0\0\x01\0\0\0\0\0\0\0\0rest".to_vec(),
        b"\xe0\0\x10\0\0\x01\0\0\0\0\0\0\0\0rest".to_vec(),
        b"\x5e\0\x10\0\0\0\0\0\0\0\0\0\0\0rest".to_vec(),
        b"\x5e\0\x10\0\0\x01\0\0\0\0\0\0\x01\0rest".to_vec(),
        // The data starts with something else.
        b"\x5e\0\x10\0\0\x01\0\0\0\0\0\0\0\x01rest".to_vec(),
    ] {
        for deflated in [false, true] {
            let mut zip = Zip::new(String::new());
            zip.members.push(member("data", contents.clone(), deflated));
            let file = elf_around(&mut zip, 9);
            for paths in both() {
                let result = binary::rewrite(&mut file.clone(), &paths, &mut Report::default());
                assert!(result.is_ok(), "{:?}", &contents[..contents.len().min(20)]);
            }
        }
    }
}

#[test]
fn text_that_starts_like_zlib_is_accepted() {
    let words = " of the words in this text, which is no deflated data at all.\n";
    for start in [
        "(4", "(S", "(r", "80", "8O", "8n", "H,", "HK", "Hj", "X\t", "X(", "XG", "Xf", "h$", "hC",
        "hb", "x ", "x?", "x}",
    ] {
        let [method, flags] = *start.as_bytes() else {
            unreachable!()
        };
        assert!(method & 0x8f == 8 && u16::from_be_bytes([method, flags]) % 31 == 0);
        for contents in [
            start.to_owned(),
            format!("{start}\n"),
            format!("{start} = 1\n"),
            format!("{start}{words}"),
            format!("{start}{}", words.repeat(3000)),
        ] {
            for deflated in [false, true] {
                let mut zip = Zip::new(String::new());
                zip.members.push(member("text", contents.clone(), deflated));
                let file = elf_around(&mut zip, 9);
                for paths in both() {
                    let result = binary::rewrite(&mut file.clone(), &paths, &mut Report::default());
                    assert!(result.is_ok(), "{:?}", &contents[..contents.len().min(20)]);
                }
            }
        }
    }
}

/// A program that reads ZIP files has the signatures in its code and data.
#[test]
fn the_signatures_of_a_zip_alone_are_no_archive() {
    for other in [
        &b"PK\x03\x04PK\x01\x02PK\x05\x06PK\x06\x06\0"[..],
        // cmp eax, 0x04034b50; je; and the same with a near jump.
        b"\x3dPK\x03\x04\x74\x10\x48\x89\xc7\xe8\x01\0\0\0\x0f\x84\x10\0\0\0\x48\x89\xc7\xc3aaaaaaaa",
        b"\x3dPK\x01\x02\x0f\x84\x10\0\0\0\x48\x89\xc7\xe8\x01\0\0\0\x48\x89\xc7\xc3\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        // An archive without members, as Python's zipfile writes it.
        b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    ] {
        let mut data = elf_with(other);
        for paths in both() {
            binary::rewrite(&mut data.clone(), &paths, &mut Report::default()).unwrap();
        }
        // Also in a member.
        let mut zip = Zip::new(String::new());
        zip.members.push(member("code", [b"\0", other].concat(), true));
        data = elf_around(&mut zip, 9);
        for paths in both() {
            binary::rewrite(&mut data.clone(), &paths, &mut Report::default()).unwrap();
        }
    }
}

/// What jdix does not look into could hide a store path.
#[test]
fn an_elf_image_around_a_zip_with_packed_members_is_refused() {
    let path = &jq()[0].store_path;
    let gzip = {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(path.repeat(9).as_bytes()).unwrap();
        encoder.finish().unwrap()
    };
    let zlib = {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(path.repeat(9).as_bytes()).unwrap();
        encoder.finish().unwrap()
    };
    let mut tar = vec![b'a'; 1024];
    tar[257..263].copy_from_slice(b"ustar\0");
    let little: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let big: Vec<u8> = path.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let wide = |text: &[u8]| [text, &[0; 2]].concat();
    // Up to the first character of the name, in bytes.
    let shortest = 2 * (path.find('-').unwrap() + 2);
    let jar = Zip::new(String::new()).build();
    let mut cases = vec![
        ("ZIP", jar.clone()),
        ("ZIP after a script", [b"#!/bin/sh\n", &*jar].concat()),
        ("gzip", gzip),
        ("zlib", zlib),
        ("tar", tar),
        ("xz", b"\xfd7zXZ\0\0\x04".to_vec()),
        ("zstd", b"\x28\xb5\x2f\xfd\x04\0".to_vec()),
        ("bzip2", b"BZh91AY&SY".to_vec()),
        ("UTF-16LE", wide(&little)),
        ("UTF-16BE", wide(&big)),
        ("UTF-16LE before bytes", [&*little, &[0xff; 2]].concat()),
        ("UTF-16BE before bytes", [&*big, &[0xff; 2]].concat()),
        (
            "shortest UTF-16LE",
            [&little[..shortest], &[0xff; 2]].concat(),
        ),
        ("shortest UTF-16BE", [&big[..shortest], &[0xff; 2]].concat()),
    ];
    for magic in [
        &b"\x1f\x9d"[..],
        b"\x04\x22\x4d\x18",
        b"\x02\x21\x4c\x18",
        b"7z\xbc\xaf\x27\x1c",
        b"LZIP\x01",
        b"\x89LZO\0\r\n\x1a\n",
        b"Rar!\x1a\x07\0",
        b"!<arch>\n",
        b"!<thin>\n",
        b"070701",
        b"070702",
        b"070707",
        b"\xc7\x71",
        b"hsqs",
        // Frames to skip.
        b"\x50\x2a\x4d\x18\0\0\0\0",
        b"\x5f\x2a\x4d\x18\0\0\0\0",
    ] {
        cases.push(("magic", [magic, b"rest"].concat()));
    }
    // Contents are inflated in pieces of 64 KiB. Wherever one ends, the parts
    // of what lies across it are put together.
    for before in ((64 << 10) - 100..(64 << 10) + 4).step_by(3) {
        cases.push(("ZIP across pieces", [&vec![7; before], &*jar].concat()));
        let text = [&vec![7; before], &*wide(&big)].concat();
        cases.push(("UTF-16 across pieces", text));
    }
    for (what, contents) in cases {
        for deflated in [false, true] {
            let mut zip = Zip::new(String::new());
            zip.members.push(member("data", contents.clone(), deflated));
            refused(what, &elf_around(&mut zip, 9));
        }
    }
    // The rule for scripts reads one level.
    let mut zip = Zip::new(script(path));
    zip.members.push(member("app.jar", jar, true));
    for paths in both() {
        binary::rewrite(&mut zip.build(), &paths, &mut Report::default()).unwrap();
    }
}

/// A NuGet package with a path in two stored texts.
fn package(path: &str) -> Zip {
    let props = format!("<Project><L>{path}/lib</L><L>{path}/lib64</L></Project>\n");
    Zip {
        members: vec![
            member("Some.Package.nuspec", "<package/>", true),
            member("build/Some.Package.props", props, false),
            member("lib/a.dll", vec![0, 1, 2, 3], false),
            member("build/ünix.targets", format!("{path}\n"), false),
        ],
        ..Zip::default()
    }
}

#[test]
fn texts_of_a_nuget_package_are_rewritten_with_their_checksums() {
    let path = &jq()[0].store_path;
    for comment in ["", "a comment"] {
        let mut zip = package(path);
        zip.comment = comment.into();
        let paths = &both()[0];
        let mut data = zip.build();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut data, paths, &mut report).unwrap());
        assert_eq!(report.text_files_changed, 1);
        for member in &mut zip.members {
            if !member.deflated {
                paths.rewrite(&mut member.contents).unwrap();
            }
        }
        // The same package with the new texts, and so with their CRC-32.
        assert!(data == zip.build());
        assert!(crate::paths::next_reference(&data, 0).is_none());
        // A second time, nothing is left to do.
        let mut again = data.clone();
        binary::rewrite(&mut again, paths, &mut Report::default()).unwrap();
        assert!(again == data);
    }
}

#[test]
fn any_other_package_with_a_path_is_refused() {
    let path = jq()[0].store_path.clone();
    let private = &both()[0];
    let refuse = |what: &str, mut file: Vec<u8>| {
        let error = binary::rewrite(&mut file, private, &mut Report::default()).expect_err(what);
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    };
    let case = |what: &str, change: &dyn Fn(&mut Zip)| {
        let mut zip = package(&path);
        change(&mut zip);
        refuse(what, zip.build());
    };
    for name in [".signature.p7s", "META/.Signature.P7S", "a\\.signature.p7s"] {
        case(name, &|zip| zip.members.push(member(name, "x", true)));
    }
    case("no description", &|zip| drop(zip.members.remove(0)));
    case("a description in a folder", &|zip| {
        zip.members[0].name = b"a/Some.Package.nuspec".to_vec();
    });
    case("a deflated text", &|zip| {
        zip.members.push(member("a", path.as_str(), true));
    });
    case("data with a NUL", &|zip| {
        zip.members.push(member("a", format!("{path}\0"), false));
    });
    // The next header starts with letters that could belong to the name.
    case("a path at the end of a text", &|zip| {
        zip.members.push(member("a", path.as_str(), false));
    });
    case("no UTF-8", &|zip| {
        zip.members[1].contents.push(0xff);
    });
    case("a stream", &|zip| zip.members[1].streamed = true);
    case("a path in UTF-16", &|zip| {
        let wide: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        zip.members.push(member("b.dll", wide, false));
    });
    case("a deflated path in UTF-16", &|zip| {
        let wide: Vec<u8> = path.encode_utf16().flat_map(u16::to_be_bytes).collect();
        zip.members.push(member("b.dll", wide, true));
    });
    case("a path as a name", &|zip| {
        zip.members.push(member(&path, "x", false));
    });
    case("a path in the comment", &|zip| {
        zip.comment = path.clone().into_bytes();
    });
    case("a path in an extra field", &|zip| {
        zip.members[2].extra = path.clone().into_bytes();
    });
    case("a script before it", &|zip| {
        zip.script = b"#!/bin/sh\n".to_vec();
    });

    let file = package(&path).build();
    let paths = Paths::store(Path::new("/tmp/abcde"), &jq()).unwrap();
    assert!(binary::rewrite(&mut file.clone(), &paths, &mut Report::default()).is_err());
    refuse("more data", [&file[..], b"x"].concat());
    let props = file.windows(9).position(|w| w == b"<Project>").unwrap();
    let mut damaged = file.clone();
    damaged[props + 1] ^= 1;
    refuse("another checksum", damaged);
}

#[test]
fn a_package_in_the_folder_that_nuget_unpacked_it_to_is_refused() {
    let objects = &jq()[..1];
    let relocated = |other: &str, package: &Zip| {
        let (source, output) = (private(), private());
        let root = input(source.path(), &objects[0]);
        let folder = root.join("some.package/1.0.0");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("some.package.1.0.0.nupkg"), package.build()).unwrap();
        fs::write(folder.join(other), "hash").unwrap();
        relocate(source.path(), output.path(), output.path(), objects).map(drop)
    };
    let changed = package(&objects[0].store_path);
    relocated("some.package.nuspec", &changed).unwrap();
    for other in ["some.package.1.0.0.nupkg.sha512", ".nupkg.metadata"] {
        let error = relocated(other, &changed).unwrap_err().to_string();
        assert!(error.contains("some.package.1.0.0.nupkg"), "{error}");
        assert!(error.contains("unpacked NuGet package"), "{error}");
        // The hash of a package without a path still fits.
        relocated(other, &package("/usr")).unwrap();
    }

    // Beside a package that is an object itself are other objects.
    let (source, output) = (private(), private());
    fs::write(input(source.path(), &objects[0]), changed.build()).unwrap();
    fs::write(source.path().join("other.nupkg.sha512"), "hash").unwrap();
    relocate(source.path(), output.path(), output.path(), objects).unwrap();
}

#[test]
fn a_link_to_a_changed_package_beside_its_recorded_hash_is_refused() {
    let objects = &jq()[..3];
    let name = "some.package.1.0.0.nupkg";
    let store = |i: usize| &objects[i].store_path;
    // `target` can start with a number for the object.
    let relocated = |other: Option<&str>, package: &Zip, target: &str| {
        let (source, output) = (private(), private());
        let folder = input(source.path(), &objects[0]).join("some.package/1.0.0");
        fs::create_dir_all(&folder).unwrap();
        let dep = input(source.path(), &objects[1]);
        fs::create_dir_all(dep.join("real")).unwrap();
        fs::write(dep.join("real").join(name), package.build()).unwrap();
        symlink(format!("real/{name}"), dep.join(name)).unwrap();
        symlink("real", dep.join("dir")).unwrap();
        fs::write(input(source.path(), &objects[2]), package.build()).unwrap();
        // Nothing in this folder changes.
        let own = folder.parent().unwrap().join("own");
        fs::create_dir(&own).unwrap();
        fs::write(own.join(name), package.build()).unwrap();
        let target = match target.as_bytes()[0] {
            b'1' => format!("{}{}", store(1), &target[1..]),
            b'2' => format!("{}{}", store(2), &target[1..]),
            _ => target.to_owned(),
        };
        symlink(target, folder.join(name)).unwrap();
        if let Some(other) = other {
            fs::write(folder.join(other), "hash").unwrap();
        }
        // As in a real store, so that macOS clones a folder that doesn't change.
        super::clone::seal_as_store(&input(source.path(), &objects[0]));
        relocate(source.path(), output.path(), output.path(), objects).map(drop)
    };
    let changed = package(store(0));
    for target in [
        format!("1/{name}"),
        format!("1/real/{name}"),
        format!("1/dir/{name}"),
        "2".to_owned(),
        format!("../own/{name}"),
    ] {
        relocated(None, &changed, &target).unwrap();
        for other in ["some.package.1.0.0.nupkg.sha512", ".nupkg.metadata"] {
            let error = relocated(Some(other), &changed, &target).unwrap_err();
            let error = error.to_string();
            assert!(error.contains("unpacked NuGet package"), "{error}");
            // The hash of a package without a path still fits.
            relocated(Some(other), &package("/usr"), &target).unwrap();
        }
    }
    // Even an unchanged package can't be reached as a folder, and a folder is
    // no package, whether the link asks for one or not.
    for target in ["2/", "2/.", "1", "1/", "1/."] {
        let error = relocated(Some(".nupkg.metadata"), &package("/usr"), target).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("unpacked NuGet package"),
            "{target}: {error}"
        );
    }
    for target in [
        "1/missing",
        "missing",
        "/etc/some.nupkg",
        "../../../../../etc/some.nupkg",
    ] {
        relocated(Some(".nupkg.metadata"), &changed, target).unwrap();
    }
    // A package that is too large to read whole never changes.
    let large = |package: &Zip| {
        crate::tree::with_input_limit(package.build().len() as u64 - 1, || {
            relocated(Some(".nupkg.metadata"), package, &format!("1/{name}"))
        })
    };
    large(&package("/usr")).unwrap();
    large(&changed).unwrap_err();
}
