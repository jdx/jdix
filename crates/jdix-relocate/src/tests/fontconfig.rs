//! Synthetic Fontconfig caches, in the layout of 64-bit little-endian ones.
use super::*;
use md5::{Digest as _, Md5};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;

type Edit<'a> = &'a dyn Fn(&mut Vec<u8>);

const LINKS: [u32; 3] = [9, 10, 11];

fn object(letter: &str, name: &str) -> StoreObject {
    StoreObject {
        store_path: format!("/nix/store/{}-{name}", letter.repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

fn fonts() -> StoreObject {
    object("f", "demo-fonts-1.0")
}

fn caches() -> StoreObject {
    object("c", "fc-cache-demo")
}

/// The cache of `dir` with a subdirectory and a font, whose family is
/// `family`. The numbers between the strings are not those of real fonts.
fn cache(version: u32, dir: &str, family: &str) -> Vec<u8> {
    let mut bytes = vec![0; if version < 11 { 64 } else { 72 }];
    let string = |bytes: &mut Vec<u8>, string: &str| {
        let start = bytes.len() as u64;
        bytes.extend(string.as_bytes());
        bytes.push(0);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        start
    };
    let name = string(&mut bytes, dir);
    let dirs = bytes.len() as u64;
    bytes.extend(8_u64.to_le_bytes());
    string(&mut bytes, &format!("{dir}/truetype"));
    let set = bytes.len() as u64;
    bytes.extend([1, 0, 0, 0, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    string(&mut bytes, family);
    string(&mut bytes, &format!("{dir}/Demo Sans.ttf"));
    let mut put = |at: usize, number: u64| bytes[at..at + 8].copy_from_slice(&number.to_le_bytes());
    put(0, 0xfc02_fc04 | u64::from(version) << 32);
    put(16, name);
    put(24, dirs);
    put(32, 1);
    put(40, set);
    put(48, 1);
    let len = bytes.len() as u64;
    bytes[8..16].copy_from_slice(&len.to_le_bytes());
    bytes
}

fn md5(dir: &str) -> String {
    data_encoding::HEXLOWER.encode(&Md5::digest(dir))
}

fn file(version: u32, dir: &str) -> String {
    format!("{}-x86_64.cache-{version}", md5(dir))
}

/// The caches of an object of fonts at `root`, by name.
fn files(version: u32, root: &str) -> BTreeMap<String, Vec<u8>> {
    [root.to_owned(), format!("{root}/share/fonts")]
        .iter()
        .map(|dir| (file(version, dir), cache(version, dir, "Demo Sans")))
        .collect()
}

struct Relocated {
    _prefix: Temp,
    report: Report,
}

/// Relocates `files` and `links` in the object of caches, with the fonts.
fn relocated_into(
    prefix: Temp,
    files: &BTreeMap<String, Vec<u8>>,
    links: &[(String, String)],
) -> io::Result<Relocated> {
    let (source, objects) = (private(), [caches(), fonts()]);
    let [root, fonts] = objects.each_ref().map(|o| input(source.path(), o));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(fonts.join("share/fonts/truetype")).unwrap();
    for (name, bytes) in files {
        fs::write(root.join(name), bytes).unwrap();
    }
    for (name, target) in links {
        symlink(target, root.join(name)).unwrap();
    }
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
    report.verify_at(prefix.path())?;
    let again = crate::verify_relocated(source.path(), prefix.path(), &objects)?;
    assert_eq!(again, report);
    Ok(Relocated {
        _prefix: prefix,
        report,
    })
}

fn relocated(
    files: &BTreeMap<String, Vec<u8>>,
    links: &[(String, String)],
) -> io::Result<Relocated> {
    relocated_into(private(), files, links)
}

fn refused(files: &BTreeMap<String, Vec<u8>>, links: &[(String, String)], message: &str) {
    let error = relocated(files, links).err().unwrap();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains(message), "{error}");
}

impl Relocated {
    fn root(&self, object: &StoreObject) -> &Path {
        let mut objects = self.report.objects.iter();
        &objects.find(|o| o.source == *object).unwrap().path
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(self.root(&caches()))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, fs::read(entry.path()).unwrap())
            })
            .collect()
    }
}

#[test]
fn font_caches_are_for_the_relocated_directories() {
    for version in [7, 8, 9, 11, 12] {
        let copy = relocated(&files(version, &fonts().store_path), &[]).unwrap();
        let root = copy.root(&fonts());
        assert_eq!(copy.files(), files(version, root.to_str().unwrap()));
        // The time that the caches record.
        for dir in ["", "share", "share/fonts", "share/fonts/truetype"] {
            let meta = root.join(dir).metadata().unwrap();
            assert_eq!((meta.mtime(), meta.mtime_nsec()), (1, 0));
            assert_eq!(meta.mode() & 0o7777, 0o555);
        }
    }
}

#[test]
fn links_with_older_versions_follow_a_font_cache() {
    let source = fonts().store_path;
    let link = |version, root: &str| (file(version, root), file(12, root));
    let copy = relocated(
        &files(12, &source),
        &LINKS.map(|version| link(version, &source)),
    )
    .unwrap();
    let root = copy.root(&fonts()).to_str().unwrap();
    assert_eq!(copy.files().len(), 2 + LINKS.len());
    for (name, target) in LINKS.map(|version| link(version, root)) {
        let path = copy.root(&caches()).join(name);
        assert_eq!(fs::read_link(path).unwrap(), Path::new(&target));
    }
}

#[test]
fn one_short_name_keeps_the_current_time_in_the_whole_prefix() {
    // Two closures, one after the other at the same path. The object that
    // leads to the fonts is named by its rank, so it has the same name in
    // both. If the fonts had the same time too, Fontconfig would take the
    // user's cache for the first directory as valid for the second.
    let (parent, linked) = (private(), object("s", "path"));
    let prefix = parent.path().join("prefix12");
    let mut seen = Vec::new();
    for (letter, name) in [
        ("a", "first-demo-fonts-1.0"),
        ("g", "second-demo-fonts-1.0"),
    ] {
        let objects = [caches(), object(letter, name), linked.clone()];
        let source = private();
        let [root, fonts, link] = objects.each_ref().map(|o| input(source.path(), o));
        let dir = &objects[1].store_path;
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(file(9, dir)), cache(9, dir, name)).unwrap();
        fs::create_dir_all(fonts.join("share/fonts")).unwrap();
        fs::create_dir_all(link.join("share")).unwrap();
        symlink(format!("{dir}/share/fonts"), link.join("share/fonts")).unwrap();
        fs::create_dir(&prefix).unwrap();
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
        let report = relocate(source.path(), &prefix, &prefix, &objects).unwrap();
        let [.., fonts, link] = &report.objects[..] else {
            panic!("three objects");
        };
        assert!(fonts.path.file_name().unwrap().len() >= 26);
        assert!(link.path.file_name().unwrap().len() < 26);
        let used = link.path.join("share/fonts");
        assert!(used.metadata().unwrap().mtime() > 1);
        seen.push(used);
        crate::remove_tree(&prefix).unwrap();
    }
    assert_eq!(seen[0], seen[1]);
}

#[test]
fn without_a_font_cache_directories_keep_the_current_time() {
    let mut other = cache(9, "/usr/share/fonts", "Demo Sans");
    let name = file(9, "/usr/share/fonts");
    for _ in 0..2 {
        let files = BTreeMap::from([(name.clone(), other.clone())]);
        let copy = relocated(&files, &[(file(8, "/usr/share/fonts"), name.clone())]).unwrap();
        assert_eq!(copy.files()[&name], other);
        // macOS clones an unchanged directory with its time.
        if cfg!(target_os = "linux") {
            assert!(copy.root(&fonts()).metadata().unwrap().mtime() > 1);
        }
        // An unknown version without a store path is kept too.
        other[4] = 99;
    }
}

#[test]
fn renaming_the_store_keeps_the_names_of_font_caches() {
    let (source, output, objects) = (private(), private(), [caches(), fonts()]);
    let tree = input(source.path(), &objects[0]);
    fs::create_dir_all(&tree).unwrap();
    let files = files(12, &fonts().store_path);
    for (name, bytes) in &files {
        fs::write(tree.join(name), bytes).unwrap();
        symlink(name, tree.join(name.replace("-12", "-9"))).unwrap();
    }
    let paths = Paths::store(Path::new("/tmp/store"), &objects).unwrap();
    let copy = output.path().join("copy");
    let state = &mut crate::tree::CopyState::default();
    crate::tree::copy(&tree, &copy, &paths, &objects[0].store_path, state).unwrap();
    assert!(!state.font_caches);
    for name in files.keys() {
        let bytes = fs::read(copy.join(name)).unwrap();
        assert!(memchr::memmem::find(&bytes, b"/nix/store/").is_none());
        let link = copy.join(name.replace("-12", "-9"));
        assert_eq!(fs::read_link(link).unwrap(), Path::new(name));
    }
}

#[test]
fn font_caches_that_do_not_add_up_are_refused() {
    let source = fonts().store_path;
    let good = cache(9, &source, "Demo Sans");
    let only = |name: String, bytes: Vec<u8>| BTreeMap::from([(name, bytes)]);
    refused(
        &only(file(9, "/usr/share/fonts"), good.clone()),
        &[],
        "Fontconfig cache of another directory",
    );
    let edits: [Edit; 7] = [
        &|bytes| bytes[4] = 10,
        &|bytes| bytes[4] = 13,
        &|bytes| bytes.extend([0; 8]),
        &|bytes| bytes.splice(8.., source.bytes()).for_each(drop),
        // The directory's name in the header, off by a few bytes, and nowhere.
        &|bytes| bytes[16] = 48,
        &|bytes| bytes[16] += 4,
        &|bytes| bytes[23] = 0x7f,
    ];
    for edit in edits {
        let mut bytes = good.clone();
        edit(&mut bytes);
        refused(
            &only(file(9, &source), bytes),
            &[],
            "unsupported Fontconfig cache",
        );
    }
    // Paths that are not of an entry in the directory.
    for family in [
        format!("{source}/a/b"),
        format!("{source}/"),
        format!("{source}-other"),
        format!("in {source}"),
        "/nix/store/".to_owned(),
        fonts().store_path.replace('f', "g"),
    ] {
        refused(
            &only(file(9, &source), cache(9, &source, &family)),
            &[],
            "store path in a Fontconfig cache that is not in its directory",
        );
    }
    // Big-endian, and one for another kind of machine.
    let mut other = good.clone();
    other[..4].reverse();
    refused(
        &only(file(9, &source), other),
        &[],
        "store reference in an unsupported binary format",
    );
    let mut other = good;
    other.drain(12..16);
    refused(
        &only(file(9, &source), other),
        &[],
        "unsupported Fontconfig cache",
    );
}

#[test]
fn other_links_to_a_font_cache_are_refused() {
    let (source, files) = (fonts().store_path, files(12, &fonts().store_path));
    let name = file(12, &source);
    let own = file(9, &source);
    let elsewhere = "symlink to a Fontconfig cache elsewhere";
    for target in [
        format!("{}/{name}", caches().store_path),
        format!("./{name}"),
        format!("../{}/{name}", &caches().store_path["/nix/store/".len()..]),
    ] {
        refused(&files, &[(own.clone(), target.clone())], elsewhere);
        refused(&files, &[("link".to_owned(), target)], elsewhere);
    }
    refused(
        &files,
        &[(file(9, "/usr/share/fonts"), name.clone())],
        "Fontconfig cache of another directory",
    );
    // Fontconfig finds the cache through this chain, but never writes one.
    let chain = [
        (file(9, &source), file(11, &source)),
        (file(11, &source), name.clone()),
    ];
    refused(&files, &chain, "symlink to a link to a Fontconfig cache");
    // Any other name next to it can stay.
    let copy = relocated(&files, &[("link".to_owned(), name)]).unwrap();
    let target = file(12, copy.root(&fonts()).to_str().unwrap());
    let link = copy.root(&caches()).join("link");
    assert_eq!(fs::read_link(link).unwrap(), Path::new(&target));
}

proptest! {
    #[test]
    fn fuzz_damaged_font_caches_are_refused_or_keep_their_layout(
        version in prop::sample::select(vec![7_u32, 9, 12]),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
        cut in prop::option::of(any::<prop::sample::Index>()),
    ) {
        let objects = [caches(), fonts()];
        let source = &objects[1].store_path;
        let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
        let mut original = cache(version, source, "Demo Sans");
        for (at, byte) in edits {
            let at = at.index(original.len());
            original[at] = byte;
        }
        original.truncate(cut.map_or(original.len(), |cut| cut.index(original.len())));
        let mut bytes = original.clone();
        let mut report = Report::default();
        if binary::rewrite(&mut bytes, &paths, &mut report).is_ok() {
            prop_assert_eq!(bytes.len(), original.len());
            prop_assert!(memchr::memmem::find(&bytes, source.as_bytes()).is_none());
            // Only the strings with the path differ.
            let local = paths.by_source[source].to_str().unwrap().as_bytes();
            let mut expected = original;
            while let Some(at) = memchr::memmem::find(&expected, source.as_bytes()) {
                expected[at..at + local.len()].copy_from_slice(local);
            }
            if paths.dangling().is_empty() {
                prop_assert!(bytes == expected);
            }
        } else if original.starts_with(&0xfc02_fc04_u32.to_le_bytes()) {
            prop_assert!(bytes == original);
        }
    }
}
