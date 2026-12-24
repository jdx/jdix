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

/// An object of fonts, and others with links, by the length of the name in a
/// prefix of [PREFIX] bytes: `short` has 13, the rest at least 26.
struct Chain {
    parent: Temp,
    /// Name, link and its target, where `{name}` is an object.
    links: Vec<(&'static str, &'static str, &'static str)>,
}

const PREFIX: usize = 34;

impl Chain {
    fn object(name: &str) -> StoreObject {
        let hash = format!("{name:q<32.32}").replace(['e', 'o', 'u', 't'], "x");
        StoreObject {
            store_path: match name {
                "short" => format!("/nix/store/{hash}-path"),
                _ => format!("/nix/store/{hash}-{name}-demo-package-1.0"),
            },
            nar_hash: format!("sha256:{}", "0".repeat(52)),
        }
    }

    /// The objects with a cache for the fonts called `fonts`, and where they
    /// are extracted.
    fn closure(&self, fonts: &'static str) -> (Temp, Vec<StoreObject>) {
        let source = private();
        let mut objects = vec![Self::object("caches"), Self::object(fonts)];
        for (name, ..) in &self.links {
            if !objects.contains(&Self::object(name)) {
                objects.push(Self::object(name));
            }
        }
        let root = |object: &StoreObject| input(source.path(), object);
        for object in &objects {
            fs::create_dir_all(root(object).join("share")).unwrap();
        }
        let dir = &objects[1].store_path;
        fs::write(root(&objects[0]).join(file(9, dir)), cache(9, dir, fonts)).unwrap();
        fs::create_dir_all(root(&objects[1]).join("share/fonts/sub")).unwrap();
        let font = root(&objects[1]).join("share/fonts/a.ttf");
        fs::write(&font, "").unwrap();
        for (name, link, target) in &self.links {
            let mut target = target.replace("{fonts}", &objects[1].store_path);
            // Between objects, as from one store path to the next.
            target = target.replace("../../nix/store/", "../../");
            for object in &objects {
                let name = object.store_path[44..].split('-').next().unwrap();
                let name = if name == "path" { "short" } else { name };
                target = target.replace(&format!("{{{name}}}"), &object.store_path);
            }
            symlink(target, root(&Self::object(name)).join(link)).unwrap();
        }
        // As in a store, where macOS clones directories with their time.
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        fs::File::open(font).unwrap().set_modified(time).unwrap();
        for object in &objects {
            crate::tree::set_times(&root(object), time).unwrap();
            crate::tree::seal(&root(object)).unwrap();
        }
        (source, objects)
    }

    /// The prefix, always at the same path, and empty.
    fn prefix(&self) -> PathBuf {
        let prefix = self.parent.path().join("prefix12");
        assert_eq!(prefix.as_os_str().len(), PREFIX);
        crate::remove_tree(&prefix).unwrap();
        fs::create_dir(&prefix).unwrap();
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
        prefix
    }

    /// Relocates the closure and returns which of `names` have the time 1.
    fn relocate(&self, fonts: &'static str, names: &[&str]) -> Vec<bool> {
        let (source, objects) = self.closure(fonts);
        let prefix = self.prefix();
        let report = relocate(source.path(), &prefix, &prefix, &objects).unwrap();
        report.verify_at(&prefix).unwrap();
        names
            .iter()
            .map(|name| {
                let object = Self::object(name);
                let copy = report.objects.iter().find(|o| o.source == object).unwrap();
                let short = copy.path.file_name().unwrap().len() < 26;
                assert_eq!(short, *name == "short");
                let times = ["", "share"].map(|dir| {
                    let meta = copy.path.join(dir).metadata().unwrap();
                    (meta.mtime(), meta.mtime_nsec()) == (1, 0)
                });
                assert_eq!(times[0], times[1]);
                times[0]
            })
            .collect()
    }
}

fn chain(links: &[(&'static str, &'static str, &'static str)]) -> Chain {
    Chain {
        parent: private(),
        links: links.to_vec(),
    }
}

#[test]
fn what_a_short_name_leads_to_keeps_the_current_time() {
    let to_fonts = ("short", "share/fonts", "{fonts}/share/fonts");
    // Nothing leads from the short name to the fonts.
    for links in [
        &[("short", "share/file", "{fonts}/share/fonts/a.ttf")][..],
        &[("short", "share/none", "{fonts}/share/none")],
        &[("short", "share/file", "{fonts}/share/fonts/a.ttf/")],
        &[("short", "share/loop", "loop")],
        &[("short", "share/other", "/etc/no-such-directory")],
        &[("short", "share/cups", "/var/lib/cups")],
        &[("short", "share/own", "../share")],
        &[
            ("short", "share/own", "."),
            ("long", "share/fonts", "{fonts}/share/fonts"),
        ],
    ] {
        let times = chain(links).relocate("fonts", &["fonts", "caches", "short"]);
        assert_eq!(times, [true, true, false], "{links:?}");
    }
    for links in [
        &[to_fonts][..],
        &[("short", "share/fonts", "{fonts}")],
        &[("short", "share/fonts", "{fonts}/share/fonts/sub")],
        // In the middle of a path.
        &[("long", "share/short", "{short}/share"), to_fonts],
        // One link after the other, and through a directory of links.
        &[
            ("short", "share/fonts", "{long}/share/fonts"),
            ("long", "share/fonts", "{more}/share/fonts"),
            ("more", "share/fonts", "{fonts}/share/fonts"),
        ],
        &[
            ("short", "all", "{long}/share"),
            ("long", "share/more", "{more}/share"),
            ("more", "share/fonts", "{fonts}/share/fonts"),
        ],
        // Relocation refuses a link that climbs after a name.
        &[("short", "share/fonts", "../..{fonts}/share/fonts")],
    ] {
        let times = chain(links).relocate("fonts", &["fonts", "caches", "short"]);
        assert_eq!(times, [false, true, false], "{links:?}");
    }
}

#[test]
fn a_link_that_could_lead_anywhere_keeps_the_current_time_everywhere() {
    // Relocation refuses such links except below `/etc` and `/run`, so the
    // copy is made by hand.
    let parent = private();
    let prefix = parent.path().join("prefix12");
    let objects = ["short", "fonts"].map(Chain::object);
    let paths = crate::paths::Paths::new(&prefix, &objects).unwrap();
    let [short, fonts] = objects.map(|object| paths.by_source[&object.store_path].clone());
    fs::create_dir_all(&short).unwrap();
    fs::create_dir_all(&fonts).unwrap();
    let locked = parent.path().join("locked");
    fs::create_dir_all(locked.join("fonts")).unwrap();
    let link = short.join("link");
    let stored = || {
        let times = crate::tree::DirectoryTimes::new(&prefix, &paths).unwrap();
        let one = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        assert_ne!(times.of(short.file_name().unwrap()), one);
        times.of(fonts.file_name().unwrap()) == one
    };
    symlink(locked.join("fonts"), &link).unwrap();
    assert!(stored());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Root can read it all the same.
    let readable = locked.read_dir().is_ok();
    let unreadable = stored();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(unreadable, readable);
    for target in [prefix.as_path(), parent.path(), Path::new("/")] {
        fs::remove_file(&link).unwrap();
        symlink(target, &link).unwrap();
        assert!(!stored(), "{}", target.display());
    }
}

/// The prefix for the test below, in its helper process.
#[cfg(target_os = "linux")]
const PREFIX_OF_HELPER: &str = "JDIX_TEST_FONT_PREFIX";

#[cfg(target_os = "linux")]
#[test]
#[ignore = "a helper process of the test below"]
fn finds_the_fonts_without_the_system_link() {
    let Some(prefix) = std::env::var_os(PREFIX_OF_HELPER) else {
        return;
    };
    let prefix = Path::new(&prefix);
    let objects = ["short", "fonts"].map(Chain::object);
    let paths = crate::paths::Paths::new(prefix, &objects).unwrap();
    let [short, fonts] = objects.map(|object| paths.by_source[&object.store_path].clone());
    let link = short.join("cups");
    assert_eq!(link.canonicalize().unwrap(), fonts);
    let one = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    let stored = || {
        let times = crate::tree::DirectoryTimes::new(prefix, &paths).unwrap();
        times.of(fonts.file_name().unwrap()) == one
    };
    assert!(stored(), "followed a link that must never be followed");
    // Any other link to the same place is followed.
    fs::remove_file(&link).unwrap();
    symlink(&fonts, &link).unwrap();
    assert!(!stored());
}

/// `/var/lib/cups` leads to the fonts here, which shows whether a link to it
/// is followed. Only Bubblewrap can make such a path without root.
#[cfg(target_os = "linux")]
#[test]
fn a_system_link_is_not_followed_to_the_fonts() {
    use std::process::Command;
    let parent = private();
    let prefix = parent.path().canonicalize().unwrap().join("prefix12");
    let objects = ["short", "fonts"].map(Chain::object);
    let paths = crate::paths::Paths::new(&prefix, &objects).unwrap();
    let [short, fonts] = objects.map(|object| paths.by_source[&object.store_path].clone());
    fs::create_dir_all(&short).unwrap();
    fs::create_dir_all(&fonts).unwrap();
    symlink("/var/lib/cups", short.join("cups")).unwrap();
    let sandbox = || {
        let mut command = Command::new("/usr/bin/bwrap");
        command
            .args(["--unshare-user", "--dev-bind", "/", "/", "--tmpfs"])
            .args(["/var/lib", "--symlink"])
            .arg(&fonts)
            .args(["/var/lib/cups", "--"]);
        command
    };
    if !(sandbox().arg("/bin/true").output()).is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: no Bubblewrap here");
        return;
    }
    let run = sandbox()
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored"])
        .arg("tests::fontconfig::finds_the_fonts_without_the_system_link")
        .env(PREFIX_OF_HELPER, &prefix)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn another_prefix_at_the_same_path_has_other_times() {
    let links = [
        ("short", "share/fonts", "{long}/share/fonts"),
        ("long", "share/fonts", "{fonts}/share/fonts"),
    ];
    let chain = chain(&links);
    let prefix = chain.parent.path().join("prefix12");
    let mut times = Vec::new();
    for fonts in ["first", "second"] {
        assert_eq!(chain.relocate(fonts, &[fonts, "caches"]), [false, true]);
        let mut names = fs::read_dir(&prefix)
            .unwrap()
            .map(|e| e.unwrap().file_name());
        let short = names.find(|name| name.len() < 26).unwrap();
        let path = prefix.join(short).join("share/fonts");
        let meta = path.metadata().unwrap();
        times.push((path, meta.mtime(), meta.mtime_nsec()));
    }
    assert_eq!(times[0].0, times[1].0);
    assert_ne!(times[0], times[1]);
}

#[test]
fn an_interrupted_relocation_is_not_reusable_with_the_wrong_times() {
    let chain = chain(&[("short", "share/fonts", "{fonts}/share/fonts")]);
    let (source, mut objects) = chain.closure("fonts");
    // The fonts last. On macOS they are a clone, with its mode and time.
    let fonts = objects.remove(1);
    objects.push(fonts);
    for steps in 0.. {
        let prefix = chain.prefix();
        crate::tree::STEPS.set(steps);
        #[cfg(target_os = "macos")]
        crate::tree::TREE_CLONES.set(0);
        let finished = relocate(source.path(), &prefix, &prefix, &objects);
        crate::tree::STEPS.set(usize::MAX);
        #[cfg(target_os = "macos")]
        assert_ne!(crate::tree::TREE_CLONES.get(), 0);
        if let Err(error) = &finished {
            assert_eq!(error.to_string(), "stopped");
        }
        // What a later run checks before it uses the prefix.
        if let Ok(report) = crate::verify_relocated(source.path(), &prefix, &objects) {
            let fonts = &report.objects[2].path;
            for dir in ["", "share", "share/fonts", "share/fonts/sub"] {
                let time = fonts.join(dir).metadata().unwrap().mtime();
                assert!(time > 1, "{dir} after {steps} steps");
            }
        }
        if finished.is_ok() {
            assert!(steps > 10);
            break;
        }
    }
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
    assert!(!state.font_caches.has_caches());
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
        format!("{source}/."),
        format!("{source}/.."),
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
    let elsewhere = "symlink to a Fontconfig cache that is not next to it, or to another link";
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
    refused(&files, &chain, elsewhere);
    let chain = [("link".to_owned(), own.clone()), (own, name.clone())];
    refused(&files, &chain, elsewhere);
    // Any other name next to it can stay.
    let copy = relocated(&files, &[("link".to_owned(), name)]).unwrap();
    let target = file(12, copy.root(&fonts()).to_str().unwrap());
    let link = copy.root(&caches()).join("link");
    assert_eq!(fs::read_link(link).unwrap(), Path::new(&target));
}

#[test]
fn links_to_other_files_with_the_name_of_a_font_cache_are_kept() {
    let name = file(12, "/usr/share/fonts");
    let [older, oldest] = [11, 9].map(|version| file(version, "/usr/share/fonts"));
    let own = &caches().store_path["/nix/store/".len()..];
    let links = [
        ("elsewhere".to_owned(), format!("./{name}")),
        (
            "again".to_owned(),
            format!("{}/{name}", caches().store_path),
        ),
        ("up".to_owned(), format!("../{own}/{name}")),
        (older.clone(), name.clone()),
        (oldest.clone(), older.clone()),
        ("missing".to_owned(), format!("./{}", file(7, "/usr"))),
    ];
    // Also beside caches that change.
    for mut files in [BTreeMap::new(), files(12, &fonts().store_path)] {
        files.insert(name.clone(), b"text".to_vec());
        let copy = relocated(&files, &links).unwrap();
        let root = copy.root(&caches());
        for link in ["elsewhere", "again", "up", &older, &oldest] {
            assert_eq!(fs::read(root.join(link)).unwrap(), b"text", "{link}");
        }
        for (link, target) in [&links[0], &links[3], &links[4], &links[5]] {
            assert_eq!(fs::read_link(root.join(link)).unwrap(), Path::new(target));
        }
    }
}

#[test]
fn links_from_another_object_to_a_font_cache_are_refused() {
    let source = private();
    // Before and after the caches.
    for link in ["a", "g"] {
        let objects = [object(link, "links-demo-1.0"), caches(), fonts()];
        let mut sorted = objects.clone();
        sorted.sort_by(|a, b| a.store_path.cmp(&b.store_path));
        let [links, root, dir] = objects.each_ref().map(|o| input(source.path(), o));
        for dir in [&links, &root, &dir] {
            fs::create_dir_all(dir).unwrap();
        }
        let name = file(9, &objects[2].store_path);
        fs::write(root.join(&name), cache(9, &objects[2].store_path, "Demo")).unwrap();
        // Through a link to the directory.
        symlink(&objects[1].store_path, links.join("caches")).unwrap();
        symlink(format!("caches/{name}"), links.join("cache")).unwrap();
        let prefix = private();
        let error = relocate(source.path(), prefix.path(), prefix.path(), &sorted).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("not next to it"), "{error}");
    }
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
