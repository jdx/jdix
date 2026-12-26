use super::{input, jq, private, support};
use crate::paths::{MAX_DANGLING, MAX_DANGLING_BYTES, Paths};
use crate::{Report, binary, relocate};
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const HELLO: &str = "/nix/store/zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1";
const SOURCE: &str = "/nix/store/l5m6qlvfs9sdw14ja3qbzpglcjlb6j1x-source";

#[test]
fn dangling_references_point_at_paths_that_never_exist() {
    let objects = jq();
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let jq = &objects[5];
    let text = format!("see {HELLO}/bin/hello and {SOURCE}, again {HELLO}\n");
    fs::write(input(source.path(), jq).join("README"), &text).unwrap();
    let mut relocated = Vec::new();
    for _ in 0..2 {
        let prefix = private();
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        assert_eq!(
            report.dangling,
            BTreeSet::from([HELLO.to_owned(), SOURCE.to_owned()])
        );
        let jq = &report
            .objects
            .iter()
            .find(|o| o.source == *jq)
            .unwrap()
            .path;
        let bytes = fs::read(jq.join("README")).unwrap();
        assert_eq!(bytes.len(), text.len());
        let text = String::from_utf8(bytes).unwrap();
        let root = format!("{}/_", prefix.path().display());
        let mut targets = Vec::new();
        for (start, _) in text.match_indices(&root) {
            let alias = text[start + root.len()..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(b))
                .count();
            // Nothing exists at a rewritten path, not even a link.
            let dangling = Path::new(&text[start..start + root.len() + alias]);
            assert!(
                dangling.symlink_metadata().is_err(),
                "{}",
                dangling.display()
            );
            targets.push(dangling.to_owned());
        }
        assert_eq!(text.matches(&root).count(), 3);
        assert!(!text.contains("/nix/store/"));
        // Relocation created only object aliases in the prefix.
        for entry in fs::read_dir(prefix.path()).unwrap() {
            assert_ne!(entry.unwrap().file_name().as_bytes()[0], b'_');
        }
        // Checking the installed prefix rewrites the same aliases.
        #[cfg(target_os = "linux")]
        assert_eq!(
            crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
            report
        );
        // A trusted report also proves nothing exists at a rewritten path.
        report.verify_at(prefix.path()).unwrap();
        fs::write(&targets[0], "planted").unwrap();
        assert_eq!(
            report.verify_at(prefix.path()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        fs::remove_file(&targets[0]).unwrap();
        relocated.push(text.replace(&prefix.path().display().to_string(), "PREFIX"));
    }
    // The alias depends only on the reference and the prefix length.
    assert_eq!(relocated[0], relocated[1]);
}

#[test]
fn only_references_to_no_object_of_the_closure_dangle() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let mut text = HELLO.as_bytes().to_vec();
    assert!(paths.rewrite(&mut text).unwrap());
    assert!(text.starts_with(b"/home/user/.p/_"));
    assert_eq!(paths.dangling(), BTreeSet::from([HELLO.to_owned()]));
    // A path that shares an object's hash without matching or extending that
    // object's path maps to the reserved dangling namespace of the same length.
    let renamed_path = format!("{}-extra", &objects[0].store_path[..43]);
    let mut renamed = renamed_path.as_bytes().to_vec();
    assert!(paths.rewrite(&mut renamed).unwrap());
    assert_eq!(renamed.len(), renamed_path.len());
    assert!(renamed.starts_with(b"/home/user/.p/_"));
    assert!(paths.dangling().contains(&renamed_path));
    // A dangling path needs room for an alias like any object. Without it,
    // relocation fails instead of writing a path that could resolve.
    let long = format!("/{}", "x".repeat(SOURCE.len() - 2));
    let short = Paths::new(Path::new(&long), &objects).unwrap();
    let error = short.rewrite(&mut SOURCE.as_bytes().to_vec()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("maximum 48 bytes"), "{error}");
    assert!(
        error
            .to_string()
            .contains(&format!("at most {} bytes", crate::MAX_PREFIX_LEN)),
        "{error}"
    );
    // However long the name, a path whose hash names no object is text to
    // Nix. nixpkgs' wrapper tests mention one with 5000 bytes. Its alias
    // keeps the length, so it is too long to be any file's name.
    let long = format!("{}-l{}ng", &HELLO[..43], "o".repeat(5000));
    let mut text = format!("PATH={long}:/bin").into_bytes();
    assert!(paths.rewrite(&mut text).unwrap());
    assert_eq!(text.len(), long.len() + 10);
    assert!(text.starts_with(b"PATH=/home/user/.p/_") && text.ends_with(b"ong:/bin"));
    assert!(paths.dangling().contains(&long));
    // A store directory keeps every name, so a path outside the closure
    // moves with the directory, where it is just as absent, and records
    // nothing as dangling.
    let store = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let mut text = HELLO.as_bytes().to_vec();
    assert!(store.rewrite(&mut text).unwrap());
    assert_eq!(text, HELLO.replace("/nix/store", "/tmp/abcde").as_bytes());
    assert!(store.dangling().is_empty());
}

#[test]
fn dangling_references_are_bounded() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    const DIGITS: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut text = Vec::new();
    for i in 0..=MAX_DANGLING {
        let mut hash = vec![b'0'; 32];
        let (mut n, mut at) = (i, 31);
        while n > 0 {
            hash[at] = DIGITS[n % 32];
            n /= 32;
            at -= 1;
        }
        text.extend_from_slice(b"/nix/store/");
        text.extend_from_slice(&hash);
        text.extend_from_slice(b"-x\n");
    }
    assert_eq!(
        paths.rewrite(&mut text).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    // So is their total length, which a single name can use up.
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let name = |n| format!("{}-{}", &HELLO[..43], "o".repeat(n));
    let fits = name(MAX_DANGLING_BYTES - 44);
    assert_eq!(fits.len(), MAX_DANGLING_BYTES);
    assert!(paths.rewrite(&mut fits.into_bytes()).unwrap());
    let error = paths.rewrite(&mut SOURCE.as_bytes().to_vec()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let error = paths
        .rewrite(&mut name(MAX_DANGLING_BYTES - 43).into_bytes())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().len() < 200, "{error}");
}

#[test]
fn early_prefix_length_check_rejects_too_long_prefix() {
    assert_eq!(crate::MAX_PREFIX_LEN, 43);
    let prefix_of_len = |n: usize| format!("/{}", "x".repeat(n - 1));
    let exact = prefix_of_len(crate::MAX_PREFIX_LEN);
    let one_over = prefix_of_len(crate::MAX_PREFIX_LEN + 1);
    let closure_path = format!("{}-a.drv", &HELLO[..43]); // 49 bytes (max 47)

    // Exactly MAX_PREFIX_LEN (43 bytes) fits every possible store path.
    crate::check_prefix_len(Path::new(&exact), [closure_path.as_str()]).unwrap();

    // Shortest valid store path (/nix/store/<32>-x, 45 bytes) accepts 43 bytes.
    let shortest = format!("{}-x", &HELLO[..43]);
    let paths = Paths::new(Path::new(&exact), &jq()).unwrap();
    assert!(paths.rewrite(&mut shortest.as_bytes().to_vec()).unwrap());

    // One byte over MAX_PREFIX_LEN fails early even though the closure path fits.
    let error = crate::check_prefix_len(Path::new(&one_over), [closure_path.as_str()]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("43-byte maximum"), "{error}");
    assert!(error.to_string().contains("shorter prefix"), "{error}");

    // A prefix that cannot fit a closure path fails with that path's maximum.
    let too_long = prefix_of_len(closure_path.len() - 1);
    let error = crate::check_prefix_len(Path::new(&too_long), [closure_path.as_str()]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("maximum 47 bytes"), "{error}");
    assert!(error.to_string().contains("at most 43 bytes"), "{error}");
}

/// Only macOS can sign a Mach-O file again. Elsewhere, one whose store paths
/// are all foreign is rewritten without a new signature, as nothing there
/// runs it.
#[test]
fn a_foreign_macho_needs_a_signature_only_on_macos() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let rewrite = |bytes: &mut [u8]| {
        let mut report = Report::default();
        binary::rewrite(bytes, &paths, &mut report)
    };
    let local = |path: &str| {
        let mut path = path.as_bytes().to_vec();
        paths.rewrite(&mut path).unwrap();
        String::from_utf8(path).unwrap()
    };
    let mut foreign = support::macho(HELLO, SOURCE);
    assert_eq!(rewrite(&mut foreign).unwrap(), cfg!(target_os = "macos"));
    assert_eq!(foreign, support::macho(&local(HELLO), &local(SOURCE)));
    assert!(local(HELLO).starts_with("/home/user/.p/_"));

    // One path of the closure is enough to need a signature, also as another
    // name with an object's hash.
    let object = &objects[0].store_path;
    for own in [object.clone(), format!("{}-extra", &object[..43])] {
        for mut bytes in [support::macho(HELLO, &own), support::macho(&own, HELLO)] {
            assert!(rewrite(&mut bytes).unwrap(), "{own}");
        }
    }

    // So is an image that is cut off: signing it fails. The segment takes the
    // place of the first command, and ends where the file does.
    let mut whole = support::macho(&"x".repeat(47), HELLO);
    let len = whole.len() as u64;
    whole[32..36].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
    whole[40..104].fill(0);
    whole[80..88].copy_from_slice(&len.to_le_bytes()); // filesize
    assert_eq!(
        rewrite(&mut whole.clone()).unwrap(),
        cfg!(target_os = "macos")
    );
    for (offset, size) in [(1, len), (0, len + 1), (u64::MAX, 2)] {
        let mut cut = whole.clone();
        cut[72..80].copy_from_slice(&offset.to_le_bytes()); // fileoff
        cut[80..88].copy_from_slice(&size.to_le_bytes());
        assert!(rewrite(&mut cut).unwrap(), "{offset} {size}");
    }

    // One section in the command, which has no room for it.
    let mut sections = whole.clone();
    sections[96] = 1; // nsects
    assert!(rewrite(&mut sections).unwrap());

    // With room for it: its size, offset, and relocations.
    let section = |size: u64, offset: u64, relocations: [u64; 2]| {
        let mut image = support::macho(&"x".repeat(127), HELLO);
        image[32..36].copy_from_slice(&0x19u32.to_le_bytes());
        image[40..184].fill(0);
        image[96] = 1;
        image[144..152].copy_from_slice(&size.to_le_bytes());
        let fields = [offset, 0, relocations[0], relocations[1]];
        for (field, value) in image[152..168].chunks_mut(4).zip(fields) {
            field.copy_from_slice(&(value as u32).to_le_bytes());
        }
        rewrite(&mut image).unwrap()
    };
    let end = support::macho(&"x".repeat(127), HELLO).len() as u64 - 8;
    // A dSYM file has offset 0 for the sections that it leaves out.
    for (size, offset, relocations) in [(8, end, [0, 0]), (1 << 40, 0, [0, 0]), (0, 0, [end, 1])] {
        assert_eq!(
            section(size, offset, relocations),
            cfg!(target_os = "macos"),
            "{size} {offset}"
        );
    }
    for (size, offset, relocations) in [(9, end, [0, 0]), (0, 0, [end, 2])] {
        assert!(section(size, offset, relocations), "{size} {offset}");
    }

    // Other commands in the place of the first, with their fields, and an
    // empty one up to the next.
    let with = |command: u32, fields: &[u64]| {
        let mut image = whole.clone();
        let size = 8 + 4 * fields.len();
        image[32..36].copy_from_slice(&command.to_le_bytes());
        image[36..40].copy_from_slice(&(size as u32).to_le_bytes());
        for (field, &value) in image[40..].chunks_mut(4).zip(fields) {
            field.copy_from_slice(&(value as u32).to_le_bytes());
        }
        let rest = 32 + size;
        image[rest..rest + 4].copy_from_slice(&0x7fu32.to_le_bytes()); // unknown
        image[rest + 4..rest + 8].copy_from_slice(&(72 - size as u32).to_le_bytes());
        image[16] = 3; // ncmds
        image
    };
    let mut dyld = [0; 10];
    (dyld[8], dyld[9]) = (len - 8, 8);
    let mut cut_dyld = dyld;
    cut_dyld[9] = 9;
    for (command, fits, cut) in [
        // LC_SYMTAB: symbols, then strings, which an object file ends with.
        (
            0x2,
            &[len - 24, 1, len - 8, 8][..],
            &[len - 24, 2, 0, 0][..],
        ),
        (0x2, &[0, 0, len, 0], &[len - 24, 1, len - 8, 9]),
        (0x29, &[len - 8, 8], &[len, 8]), // LC_DATA_IN_CODE
        (0x22, &dyld, &cut_dyld),         // LC_DYLD_INFO
    ] {
        let mut image = with(command, fits);
        assert_eq!(rewrite(&mut image).unwrap(), cfg!(target_os = "macos"));
        let mut image = with(command, cut);
        assert!(rewrite(&mut image).unwrap(), "{command:#x} {cut:?}");
    }

    // A damaged image is refused, as is a 32-bit one.
    let mut damaged = support::macho(HELLO, SOURCE);
    damaged[36..40].fill(0);
    rewrite(&mut damaged).unwrap_err();
    let mut narrow = support::macho(HELLO, SOURCE);
    narrow[0] = 0xce;
    rewrite(&mut narrow).unwrap_err();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_relocates_a_foreign_macho_and_refuses_one_of_the_closure() {
    let objects = jq();
    let relocated = |path: &str| {
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let file = input(source.path(), &objects[5]).join("tool");
        fs::write(file, support::macho(HELLO, path)).unwrap();
        let prefix = private();
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
        // Checking the installed prefix gives the same file and report.
        let checked = crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap();
        assert_eq!(checked, report);
        assert_eq!(report.macho_files_signed, 0);
        let bytes = fs::read(report.objects[5].path.join("tool")).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("/nix/store/"));
        std::io::Result::Ok(report.dangling)
    };
    let dangling = BTreeSet::from([HELLO.to_owned(), SOURCE.to_owned()]);
    assert_eq!(relocated(SOURCE).unwrap(), dangling);
    let error = relocated(&objects[0].store_path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("ad hoc signing"), "{error}");
}
