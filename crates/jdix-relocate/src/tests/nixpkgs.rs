//! Shapes from real nixpkgs closures that relocation once refused.
use super::{Temp, input, jq, private, private_prefix, support};
use crate::paths::Paths;
use crate::relocate;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;

const LOADER: &str = "lib/ld-linux-x86-64.so.2";

fn name(store_path: &str) -> &str {
    store_path.strip_prefix("/nix/store/").unwrap()
}

/// pkg-config-wrapper's `nix-support/orig-pkg-config` holds
/// `/nix/store/<hash>-strip.sh-config`, where the reference is
/// `<hash>-strip.sh`. The name scan runs on into the suffix.
#[test]
fn a_reference_followed_by_name_bytes_keeps_the_suffix() {
    for len in [25, 50] {
        let objects = jq();
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let (glibc, bin) = (&objects[3].store_path, &objects[5]);
        let support = input(source.path(), bin).join("nix-support");
        fs::create_dir(&support).unwrap();
        let text = format!("{glibc}-config {glibc}/lib {glibc}.d\n");
        fs::write(support.join("orig-pkg-config"), &text).unwrap();
        let prefix: Temp = private_prefix(len);
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        assert!(report.dangling.is_empty());
        let local = report.objects[3].path.display().to_string();
        let relocated =
            fs::read_to_string(report.objects[5].path.join("nix-support/orig-pkg-config")).unwrap();
        assert_eq!(relocated, text.replace(glibc.as_str(), &local));
    }
    // Renaming the store directory already keeps every name.
    let objects = jq();
    let glibc = &objects[3].store_path;
    let store = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let mut text = format!("{glibc}-config").into_bytes();
    assert!(store.rewrite(&mut text).unwrap());
    assert_eq!(
        text,
        format!("{glibc}-config")
            .replace("/nix/store", "/tmp/abcde")
            .as_bytes()
    );
}

/// The longest object path that the reference continues wins, and a hash
/// part with no such object still names that object to Nix.
#[test]
fn a_suffix_maps_through_the_longest_object_and_never_onto_another() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let jq = &objects[0].store_path;
    let local = paths.by_source[jq].display().to_string();
    let mut text = format!("{jq}-bin-extra").into_bytes();
    assert!(paths.rewrite(&mut text).unwrap());
    assert_eq!(text, format!("{local}-bin-extra").as_bytes());
    let other = format!("{}-other", &jq[..43]);
    let mut other_bytes = other.as_bytes().to_vec();
    assert!(paths.rewrite(&mut other_bytes).unwrap());
    assert_eq!(other_bytes.len(), other.len());
    assert!(other_bytes.starts_with(b"/home/user/.p/_"));
    assert!(paths.dangling().contains(&other));
    // Under a 50-byte prefix, jq-1.8.2's alias is a single letter. The aliases
    // of others start with another one, so no suffix can spell them.
    let long = format!("/{}", "x".repeat(49));
    let paths = Paths::new(Path::new(&long), &objects).unwrap();
    assert_eq!(paths.by_source[jq], Path::new(&long).join("A"));
    for suffix in ["-bin", "AAAA", "?x=1", "AAAA-config", ".d"] {
        let mut text = format!("{jq}{suffix}").into_bytes();
        assert!(paths.rewrite(&mut text).unwrap());
        assert_eq!(text, format!("{long}/A{suffix}").as_bytes());
    }
    // With more objects than letters, some aliases do. Refuse those, in either
    // case, as macOS volumes ignore it.
    let object = |i: usize, name: &str| {
        let digit = |i: usize| char::from(crate::paths::NIX32[i % 32]);
        crate::StoreObject {
            store_path: format!(
                "/nix/store/{}{}{}-{name}",
                "0".repeat(30),
                digit(i / 32),
                digit(i)
            ),
            nar_hash: objects[0].nar_hash.clone(),
        }
    };
    let mut many: Vec<_> = (0..32).map(|i| object(i, "x")).collect();
    many.push(object(32, "xyz"));
    let long = format!("/{}", "x".repeat(42));
    let paths = Paths::new(Path::new(&long), &many).unwrap();
    let last = paths.by_source[&many[32].store_path].file_name().unwrap();
    let last = last.to_str().unwrap();
    let first = many.iter().find(|object| {
        let alias = paths.by_source[&object.store_path].file_name().unwrap();
        last.starts_with(alias.to_str().unwrap())
    });
    let first = &first.unwrap().store_path;
    for rest in [&last[1..], &last[1..].to_ascii_uppercase()] {
        for end in ["", "?x=1", "-config", ".d"] {
            let error = paths
                .rewrite(&mut format!("{first}{rest}{end}").into_bytes())
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        }
        let mut text = format!("{first}{rest}more").into_bytes();
        assert!(paths.rewrite(&mut text).unwrap());
    }
}

/// glibc-bin's `bin/ld.so -> ../../<glibc>/lib/ld-linux-x86-64.so.2`. The
/// private store spells it with a leading `./` (see jdix-store), and
/// relocation keeps it relative with the object's new name.
#[test]
fn relative_links_into_another_object_follow_its_new_name() {
    for len in [25, 50] {
        let objects = jq();
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let (glibc, bin) = (&objects[3], &objects[5]);
        let lib = input(source.path(), glibc).join("lib");
        fs::create_dir(&lib).unwrap();
        fs::write(input(source.path(), glibc).join(LOADER), b"loader").unwrap();
        let root = input(source.path(), bin);
        fs::create_dir(root.join("bin")).unwrap();
        let glibc_name = name(&glibc.store_path);
        symlink(
            format!("./../../{glibc_name}/{LOADER}"),
            root.join("bin/ld.so"),
        )
        .unwrap();
        symlink(format!("././../{glibc_name}/lib"), root.join("lib")).unwrap();
        let prefix = private_prefix(len);
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        let alias = report.objects[3]
            .path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let relocated = &report.objects[5].path;
        assert_eq!(
            fs::read_link(relocated.join("bin/ld.so")).unwrap(),
            Path::new(&format!("../../{alias}/{LOADER}"))
        );
        assert_eq!(
            fs::read_link(relocated.join("lib")).unwrap(),
            Path::new(&format!("./../{alias}/lib"))
        );
        assert_eq!(fs::read(relocated.join("bin/ld.so")).unwrap(), b"loader");
        assert_eq!(
            fs::read(relocated.join("lib/ld-linux-x86-64.so.2")).unwrap(),
            b"loader"
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
            report
        );
    }
}

/// A link to a whole package, as in gnat-wrapper. The private store spells it
/// with exactly enough parents to reach the store.
#[test]
fn a_link_to_a_whole_object_follows_its_new_name() {
    for is_file in [false, true] {
        let objects = jq();
        let source = private();
        let (dep, bin) = (&objects[3], &objects[5]);
        for object in &objects {
            let at = input(source.path(), object);
            match is_file && object.store_path == dep.store_path {
                true => fs::write(at, b"data").unwrap(),
                false => fs::create_dir(at).unwrap(),
            }
        }
        let root = input(source.path(), bin);
        fs::create_dir(root.join("a")).unwrap();
        let up = format!("../../{}", name(&dep.store_path));
        symlink(&up, root.join("a/whole")).unwrap();
        let prefix = private_prefix(25);
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        let link = report.objects[5].path.join("a/whole");
        assert_eq!(fs::read_link(&link).unwrap(), report.objects[3].path);
        assert_eq!(link.metadata().unwrap().is_file(), is_file);
        #[cfg(target_os = "linux")]
        assert_eq!(
            crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
            report
        );
        let paths = Paths::new(prefix.path(), &objects).unwrap();
        for bad in [
            format!("{up}/"),
            format!("{up}/."),
            "../../".into(),
            "../../.".into(),
        ] {
            assert!(paths.link(Path::new(&bad), 2).is_err(), "{bad}");
        }
        let other = "../../00000000000000000000000000000000-other";
        assert!(paths.link(Path::new(other), 2).is_err());
    }
}

/// Apple's SDK links to `include/ncurses` of ncurses, which is a link to `.`.
/// The folder stays the one in the relocated package.
#[test]
fn a_link_to_a_folder_link_leads_into_the_relocated_object() {
    for len in [25, 50] {
        let objects = jq();
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let (dep, bin) = (&objects[3], &objects[5]);
        let include = input(source.path(), dep).join("include");
        fs::create_dir(&include).unwrap();
        fs::write(include.join("x.h"), b"header").unwrap();
        symlink(".", include.join("nc")).unwrap();
        symlink(".", input(source.path(), dep).join("top")).unwrap();
        let root = input(source.path(), bin);
        fs::create_dir(root.join("a")).unwrap();
        let up = format!("../../{}", name(&dep.store_path));
        symlink(format!("{up}/include/nc"), root.join("a/absolute")).unwrap();
        symlink(format!("./{up}/include/nc"), root.join("a/relative")).unwrap();
        symlink(format!("{up}/top"), root.join("a/top")).unwrap();
        let prefix = private_prefix(len);
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        let new = report.objects[3].path.canonicalize().unwrap();
        assert_eq!(
            fs::read_link(new.join("include/nc")).unwrap(),
            Path::new(".")
        );
        for (link, target) in [
            ("absolute", "include"),
            ("relative", "include"),
            ("top", ""),
        ] {
            let link = report.objects[5].path.join("a").join(link);
            let expected = new.join(target).canonicalize().unwrap();
            assert_eq!(link.canonicalize().unwrap(), expected);
        }
        #[cfg(target_os = "linux")]
        assert_eq!(
            crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
            report
        );
    }
}

/// The .NET SDK names its own package in a link, lvm2 with a relative one that
/// the private store marks with `./`.
#[test]
fn a_link_that_names_its_own_object_follows_its_new_name() {
    let objects = jq();
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let root = input(source.path(), &objects[5]);
    let own = name(&objects[5].store_path);
    fs::create_dir(root.join("a")).unwrap();
    fs::write(root.join("a/file"), b"data").unwrap();
    symlink(format!("../../{own}/a/file"), root.join("a/absolute")).unwrap();
    symlink(format!("./../../{own}/a/file"), root.join("a/relative")).unwrap();
    symlink(format!("../../{own}"), root.join("a/whole")).unwrap();
    let prefix = private_prefix(25);
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
    let new = report.objects[5].path.canonicalize().unwrap();
    for (link, target) in [
        ("absolute", "a/file"),
        ("relative", "a/file"),
        ("whole", ""),
    ] {
        let link = report.objects[5].path.join("a").join(link);
        let raw = fs::read_link(&link).unwrap();
        assert!(!raw.to_str().unwrap().contains(own), "{raw:?}");
        assert_eq!(
            link.canonicalize().unwrap(),
            new.join(target).canonicalize().unwrap()
        );
    }
    #[cfg(target_os = "linux")]
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
        report
    );
}

#[test]
fn relative_links_into_another_object_stay_in_the_closure() {
    let objects = jq();
    let glibc = name(&objects[3].store_path);
    for paths in [
        Paths::new(Path::new("/home/user/.p"), &objects).unwrap(),
        Paths::store(Path::new("/tmp/abcde"), &objects).unwrap(),
    ] {
        let local = paths.by_source[&objects[3].store_path].clone();
        let alias = local.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            paths
                .link(Path::new(&format!("./../../{glibc}/{LOADER}")), 2)
                .unwrap(),
            Path::new(&format!("../../{alias}/{LOADER}"))
        );
        for bad in [
            format!("./../../../{glibc}/{LOADER}"),
            format!("./../../{glibc}/../{glibc}/{LOADER}"),
            format!("./../../{glibc}//{LOADER}"),
            format!("./../../{glibc}/lib/."),
        ] {
            let mapped = paths.link(Path::new(&bad), 2);
            assert!(mapped.is_err(), "{bad} -> {mapped:?}");
        }
    }
    // Aliases exist only for the closure. Renaming the store directory
    // keeps every name, as for an absolute link, and the store has already
    // checked that the link names a verified reference.
    let hello = "./../../zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1/bin";
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    assert_eq!(
        paths.link(Path::new(hello), 2).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    // The unmarked `../` form still means an absolute link.
    let local = paths.by_source[&objects[3].store_path].clone();
    assert_eq!(
        paths
            .link(Path::new(&format!("../../{glibc}/{LOADER}")), 2)
            .unwrap()
            .as_os_str()
            .as_bytes(),
        local.join(LOADER).as_os_str().as_bytes()
    );
}

/// The `nix` binary embeds `/nix/store/6pmj…-dir`, which names no object of
/// its closure. Like Nix, relocation treats it as text: it points into the
/// reserved namespace, where nothing exists, at the same length.
#[test]
fn a_binary_literal_outside_the_closure_dangles_instead_of_failing() {
    const LITERAL: &str = "/nix/store/6pmjx56pm94n66n4qw1nff0y1crm8nqg-dir";
    const AT: usize = 0x100;
    // A 47-byte reference needs a prefix short enough for an alias.
    for len in [25, 40] {
        let objects = jq();
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let (glibc, bin) = (&objects[3].store_path, &objects[5]);
        let mut binary = support::elf(&format!("{glibc}/{LOADER}"), &format!("{glibc}/lib"));
        // Unused bytes between the program headers and the interpreter.
        binary[AT..AT + LITERAL.len()].copy_from_slice(LITERAL.as_bytes());
        let root = input(source.path(), bin);
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(root.join("bin/nix"), &binary).unwrap();
        let prefix: Temp = private_prefix(len);
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        assert_eq!(report.dangling, BTreeSet::from([LITERAL.to_owned()]));
        let relocated = fs::read(report.objects[5].path.join("bin/nix")).unwrap();
        assert_eq!(relocated.len(), binary.len());
        let dangling = Path::new(std::ffi::OsStr::from_bytes(
            &relocated[AT..AT + LITERAL.len()],
        ));
        assert!(dangling.starts_with(prefix.path()));
        assert!(dangling.file_name().unwrap().as_bytes().starts_with(b"_"));
        assert!(dangling.symlink_metadata().is_err());
        let local = report.objects[3].path.display();
        assert_eq!(relocated, {
            let mut expected = support::elf(&format!("{local}/{LOADER}"), &format!("{local}/lib"));
            expected[AT..AT + LITERAL.len()].copy_from_slice(dangling.as_os_str().as_bytes());
            expected
        });
        report.verify_at(prefix.path()).unwrap();
    }
}

#[test]
fn root_symlinks_relocate_and_verify_from_private_and_verbatim_trees() {
    let objects = jq();
    let (dep, root_obj) = (&objects[3], &objects[5]);
    let dep_name = dep.store_path.strip_prefix("/nix/store/").unwrap();
    let closure = [dep.clone(), root_obj.clone()];

    for (verbatim, with_suffix) in [(false, true), (false, false), (true, true), (true, false)] {
        let source = private();
        let dep_tree = input(source.path(), dep);
        fs::create_dir_all(dep_tree.join("lib")).unwrap();
        fs::write(dep_tree.join(LOADER), "loader").unwrap();
        let root_tree = input(source.path(), root_obj);
        let link_target = match (verbatim, with_suffix) {
            (true, true) => format!("{}/{LOADER}", dep.store_path),
            (true, false) => dep.store_path.clone(),
            (false, true) => format!("{dep_name}/{LOADER}"),
            (false, false) => dep_name.to_owned(),
        };
        symlink(&link_target, &root_tree).unwrap();

        // Shared store relocation and full + fingerprint verification.
        let prefix = private();
        let report = relocate(source.path(), prefix.path(), prefix.path(), &closure).unwrap();
        let relocated_dep = &report.objects[0].path;
        let relocated_root = &report.objects[1].path;
        assert!(relocated_root.symlink_metadata().unwrap().is_symlink());
        let expected = if with_suffix {
            relocated_dep.join(LOADER)
        } else {
            relocated_dep.clone()
        };
        assert_eq!(fs::read_link(relocated_root).unwrap(), expected);
        crate::verify_relocated(source.path(), prefix.path(), &closure).unwrap();
        let fp_dir = private();
        let manifest = fp_dir.path().join("manifest");
        crate::record_fingerprint(prefix.path(), &report, &manifest).unwrap();
        crate::verify_relocated_with(
            source.path(),
            prefix.path(),
            &closure,
            crate::Check::Fingerprint(&manifest),
        )
        .unwrap();

        // Separate-tree relocation (`relocate_trees` / `verify_relocated_trees`).
        let trees = vec![(dep.clone(), dep_tree), (root_obj.clone(), root_tree)];
        let prefix2 = private();
        let report2 = crate::relocate_trees(&trees, prefix2.path(), prefix2.path()).unwrap();
        assert_eq!(
            fs::read_link(&report2.objects[1].path).unwrap(),
            if with_suffix {
                report2.objects[0].path.join(LOADER)
            } else {
                report2.objects[0].path.clone()
            }
        );
        crate::verify_relocated_trees(&trees, prefix2.path()).unwrap();
    }

    // Refuse external, relative and unmapped root symlinks.
    let paths = Paths::new(Path::new("/home/user/.p"), &closure).unwrap();
    for (bad, kind) in [
        ("/etc/passwd", ErrorKind::Unsupported),
        ("bin/jq", ErrorKind::Unsupported),
        ("./bin/jq", ErrorKind::Unsupported),
        ("../escape", ErrorKind::Unsupported),
        (
            "/nix/store/zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1/bin",
            ErrorKind::InvalidData,
        ),
        (
            "zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1/bin",
            ErrorKind::InvalidData,
        ),
    ] {
        assert_eq!(
            paths.link(Path::new(bad), 0).unwrap_err().kind(),
            kind,
            "{bad}"
        );
    }
}
