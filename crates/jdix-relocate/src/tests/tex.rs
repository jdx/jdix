//! Synthetic dumps of TeX and Metafont, with the layout of TeX Live's.

use super::*;
use proptest::prelude::*;

const LAST: u32 = 4999999;
const EMPTY: u32 = 0xf000_0001;

/// `text` is spelled in TeX's memory, one character in each node, with other
/// nodes between them and the last character first, as TeX takes them.
fn dump_with(tex: bool, strings: &[&[u8]], text: &[u8], rest: &[u8]) -> Vec<u8> {
    let mut bytes = match tex {
        true => b"W2TX\0\0\0\x04tex\0".to_vec(),
        false => b"W2MF\0\0\0\x0cmetafont\0\0\0\0".to_vec(),
    };
    bytes.extend((0..3).flat_map(|_| 0..=255_u8));
    let constants: &[u32] = match tex {
        true => &[
            0, 268435455, 117, 0, LAST, 28018, 8501, 607, 0x4d4c5458, 0, 0x45435458, 0,
        ],
        false => &[0x01010101, 0, LAST, 9500, 7919, 15],
    };
    let mut numbers = constants.to_vec();
    let len = |strings: &[&[u8]]| strings.iter().map(|s| s.len() as u32).sum();
    numbers.extend([len(strings), strings.len() as u32]);
    numbers.extend((0..=strings.len()).map(|n| len(&strings[..n])));
    let add = |bytes: &mut Vec<u8>, numbers: &[u32]| {
        bytes.extend(numbers.iter().flat_map(|n| n.to_be_bytes()));
    };
    add(&mut bytes, &numbers);
    let pool = strings.concat();
    if tex {
        bytes.extend(&pool);
        // 31 words, of which 10 to 14 and 20 to 23 are free.
        let mut numbers = vec![30, 10];
        numbers.extend([[7, 7]; 10].concat());
        numbers.extend([268435455, 5, 20, 20]);
        numbers.extend([[7, 7]; 5].concat());
        numbers.extend([268435455, 4, 10, 10]);
        numbers.extend([[7, 7]; 7].concat());
        // The one-word nodes, of which the first two are free.
        let first = LAST + 1 - 2 * text.len() as u32 - 2;
        numbers.extend([first, first, first + 1, 0, EMPTY, 0]);
        for (n, character) in text.iter().enumerate().rev() {
            let next = match n + 1 == text.len() {
                true => EMPTY,
                false => LAST - 2 * (n as u32 + 1),
            };
            numbers.extend([EMPTY, 5, next, 12 * 256 + u32::from(*character)]);
        }
        numbers.extend([99, 2 * text.len() as u32]);
        add(&mut bytes, &numbers);
    } else {
        let whole = pool.len() / 4 * 4;
        bytes.extend(&pool[..whole]);
        if whole < pool.len() {
            bytes.extend(&pool[pool.len() - 4..]);
        }
    }
    bytes.extend(rest);
    add(&mut bytes, &[69069]);
    bytes
}

fn dump(tex: bool, strings: &[&[u8]], rest: &[u8]) -> Vec<u8> {
    dump_with(tex, strings, b"a macro", rest)
}

/// The strings the programs make for a file. Without a boundary between them,
/// the store name after the first would run on into `hyphen`.
fn plain(tex: bool, root: &str) -> Vec<u8> {
    let dir = format!("{root}/tex/");
    let name = format!("{dir}plain.tex");
    let (dir, name) = (dir.as_bytes(), name.as_bytes());
    let mut strings: Vec<&[u8]> = vec![b"^^@", b"plain", b"", b".tex", name, dir];
    if tex {
        strings.push(name);
    }
    strings.push(b"hyphen");
    dump(tex, &strings, &[0, 0, 1, 2, 3, 4, 5])
}

fn fixture() -> (StoreObject, Paths) {
    let object = jq().remove(0);
    let paths = Paths::new(Path::new("/home/user/.p"), std::slice::from_ref(&object)).unwrap();
    (object, paths)
}

#[test]
fn dumps_of_tex_and_metafont_are_relocated() {
    let (object, _) = fixture();
    let objects = std::slice::from_ref(&object);
    let (source, prefix) = (private(), private());
    let root = input(source.path(), &object);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("tex.fmt"), plain(true, &object.store_path)).unwrap();
    fs::write(root.join("mf.base"), plain(false, &object.store_path)).unwrap();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    report.verify_at(prefix.path()).unwrap();
    let root = &report.objects[0].path;
    let local = root.to_str().unwrap();
    assert!(fs::read(root.join("tex.fmt")).unwrap() == plain(true, local));
    assert!(fs::read(root.join("mf.base")).unwrap() == plain(false, local));
}

#[test]
fn a_prefix_that_ends_like_the_store_is_accepted() {
    let object = fixture().0;
    let prefix = Path::new("/h/nix/store");
    let paths = Paths::new(prefix, std::slice::from_ref(&object)).unwrap();
    for tex in [true, false] {
        let mut bytes = plain(tex, &object.store_path);
        let len = bytes.len();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert_eq!(bytes.len(), len);
        assert!(memchr::memmem::find(&bytes, b"/h/nix/store/").is_some());
        assert!(memchr::memmem::find(&bytes, object.store_path.as_bytes()).is_none());
    }
}

#[test]
fn a_prefix_without_room_for_the_names_is_refused() {
    let (object, _) = fixture();
    let source = private();
    let root = input(source.path(), &object);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("tex.fmt"), plain(true, &object.store_path)).unwrap();
    let prefix = private_prefix(object.store_path.len());
    let error = relocate(source.path(), prefix.path(), prefix.path(), &[object]).unwrap_err();
    assert!(error.to_string().contains("prefix cannot fit"), "{error}");
}

fn refused(original: &[u8]) -> String {
    let (_, paths) = fixture();
    let mut bytes = original.to_vec();
    let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert!(bytes == original);
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    error.to_string()
}

const OTHER: &str = "store path in a TeX or Metafont dump that is not a file name";

#[test]
fn a_store_path_in_the_text_of_a_macro_is_refused() {
    let (object, _) = fixture();
    let path = format!("a {}/tex/plain.tex", object.store_path);
    let name = &path.as_bytes()[2..];
    let dir = &name[..name.len() - 9];
    for strings in [&[&b"plain"[..]][..], &[name, dir, name]] {
        let error = refused(&dump_with(true, strings, path.as_bytes(), b"rest"));
        assert!(error.contains(OTHER), "{error}");
    }
    // Also in a tree, without any whole reference to find.
    let (source, prefix) = (private(), private());
    let root = input(source.path(), &object);
    fs::create_dir_all(&root).unwrap();
    let bytes = dump_with(true, &[b"plain"], path.as_bytes(), b"rest");
    fs::write(root.join("tex.fmt"), bytes).unwrap();
    let error = relocate(source.path(), prefix.path(), prefix.path(), &[object]).unwrap_err();
    assert!(error.to_string().contains(OTHER), "{error}");
    // Any other path keeps its text.
    let text = b"/usr/share/nix/store and /nix/stor/";
    let (_, paths) = fixture();
    let mut local = name.to_vec();
    paths.rewrite(&mut local).unwrap();
    let local_dir = &local[..local.len() - 9];
    let mut bytes = dump_with(true, &[name, dir, name], text, b"rest");
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes == dump_with(true, &[&local, local_dir, &local], text, b"rest"));
}

#[test]
fn a_control_sequence_named_like_a_file_is_refused() {
    let (object, _) = fixture();
    let name = format!("{}/tex/extra.tex", object.store_path);
    let (name, dir) = (name.as_bytes(), &name.as_bytes()[..name.len() - 9]);
    for strings in [
        &[name, dir, name, name][..],
        &[name, name, dir, name],
        &[name, dir, name, b"extra", name],
        &[name, dir, name, dir],
    ] {
        let error = refused(&dump(true, strings, b"rest"));
        assert!(error.contains(OTHER), "{error}");
    }
}

#[test]
fn a_store_path_in_two_strings_is_refused() {
    let (object, _) = fixture();
    let name = object.store_path.strip_prefix("/nix/store/").unwrap();
    let file = format!("{}/tex/extra.tex", object.store_path);
    let (file, dir) = (file.as_bytes(), &file.as_bytes()[..file.len() - 9]);
    let (store, name) = (&b"/nix/store/"[..], name.as_bytes());
    for tex in [true, false] {
        for strings in [
            &[store, name][..],
            &[store],
            &[name, store],
            &[b"/nix/st", b"ore/", name],
            &[file, dir, file, store, name],
        ] {
            let error = refused(&dump(tex, strings, b"rest"));
            assert!(error.contains(OTHER), "{error}");
        }
    }
}

#[test]
fn dumps_without_store_paths_and_text_are_not_read() {
    let (object, paths) = fixture();
    let rewrite = |bytes: &mut Vec<u8>| {
        binary::rewrite(bytes, &paths, &mut Report::default()).unwrap();
    };
    // Of a layout this doesn't know.
    let mut bytes = b"W2TX\0\0\0\x08xyz\0\0\0\0\0rest".to_vec();
    let original = bytes.clone();
    rewrite(&mut bytes);
    assert!(bytes == original);
    let mut text = format!("W2TX is {}\n", object.store_path).into_bytes();
    rewrite(&mut text);
    let mut local = object.store_path.clone().into_bytes();
    paths.rewrite(&mut local).unwrap();
    assert_eq!(text, [b"W2TX is ", &local[..], b"\n"].concat());
}

#[test]
fn dumps_that_do_not_add_up_are_refused_unchanged() {
    let (object, paths) = fixture();
    let refused = |original: Vec<u8>| {
        let mut bytes = original.clone();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert!(bytes == original);
    };
    let root = object.store_path.as_str();
    let good = plain(true, root);
    let at = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] = value;
        bytes
    };
    // The program, MLTeX's mark, the size and count of strings, their starts.
    for place in [8, 812, 831, 835, 839, 843] {
        refused(at(place, 0xee));
    }
    refused(good[..good.len() - 1].to_vec());
    refused([&good[..], b"\0"].concat());
    let (dir, name) = (format!("{root}/tex/"), format!("{root}/tex/a.tex"));
    let (dir, name) = (dir.as_bytes(), name.as_bytes());
    let pool = |strings: &[&[u8]]| refused(dump(true, strings, b"rest"));
    // A name or directory alone, as a control sequence could have.
    pool(&[name]);
    pool(&[dir]);
    pool(&[dir, name, dir]);
    pool(&[name, dir]);
    pool(&[name, dir, name, root.as_bytes()]);
    // Not the start of a string, split, twice in one, or with a line break.
    let own = [name, dir, name];
    let with = |other: &[&[u8]]| pool(&[&own, other].concat());
    with(&[&[b"\\", name].concat()]);
    with(&[&root.as_bytes()[..20], &root.as_bytes()[20..]]);
    with(&[&[dir, name].concat(), dir, &[dir, name].concat()]);
    let broken = [dir, b"a\nb"].concat();
    with(&[&broken, dir, &broken]);
    // Outside the pool.
    refused(dump(true, &own, root.as_bytes()));
    // Metafont's last bytes, which are not where they belong.
    let short: Vec<u8> = vec![b'a'; (4 - (2 * dir.len() + 5) % 4) % 4 + 1];
    refused(dump(false, &[&short, name, dir], b"rest"));
}

#[test]
fn a_name_in_the_bytes_that_metafont_repeats_is_refused() {
    let (object, paths) = fixture();
    let dir = format!("{}/tex/", object.store_path);
    let name = format!("{dir}a.tex");
    let (dir, name) = (dir.as_bytes(), name.as_bytes());
    for after in 0..=8 {
        for start in 1..=4 {
            let len = start + name.len() + dir.len() + after;
            let strings: [&[u8]; 4] = [&b"abcd"[..start], name, dir, &b"12345678"[..after]];
            let bytes = dump(false, &strings, b"rest");
            // The last four bytes are there twice unless they are whole.
            if len % 4 != 0 && after < 4 {
                assert!(refused(&bytes).contains(OTHER), "{start} {after}");
                continue;
            }
            let mut local = bytes.clone();
            binary::rewrite(&mut local, &paths, &mut Report::default()).unwrap();
            let [mut own, mut own_dir] = [name.to_vec(), dir.to_vec()];
            paths.rewrite(&mut own).unwrap();
            paths.rewrite(&mut own_dir).unwrap();
            let strings: [&[u8]; 4] = [strings[0], &own, &own_dir, strings[3]];
            assert!(local == dump(false, &strings, b"rest"), "{start} {after}");
        }
    }
}

proptest! {
    #[test]
    fn fuzz_damaged_dumps_never_panic_or_resize(
        damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
        header in any::<bool>(),
    ) {
        let (object, paths) = fixture();
        let original = plain(true, &object.store_path);
        let mut bytes = original.clone();
        for (at, byte) in damage {
            // Half of the cases damage the numbers before the pool.
            let at = match header {
                true => 780 + at.index(100),
                false => at.index(bytes.len()),
            };
            bytes[at] = byte;
        }
        let damaged = bytes.clone();
        let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        // With other first bytes a file is not read as a dump.
        if result.is_err() && damaged.starts_with(b"W2TX\0") {
            prop_assert!(bytes == damaged);
        }
        prop_assert_eq!(bytes.len(), original.len());
    }
}
