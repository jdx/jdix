use super::existing::{check_reuse, supports_reuse};
use super::{Path, Report, StoreObject, fs, input, private, relocate, then_zip};
use crate::binary::{self, rdb};
use crate::paths::Paths;
use crate::tree::without_sync;
use crate::verify_relocated;
use std::io::{ErrorKind, Read, Result, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

const RDB: &str = "library/demo/R/demo.rdb";

/// The package, what its code refers to, and one more dependency.
fn objects() -> [StoreObject; 3] {
    [
        // A digest that compresses better than a real one.
        ("11111111111111111111111111111111", "r-demo-1.0"),
        ("0123456789abcdfghijklmnpqrsvwxyz", "which-2.25"),
        ("22222222222222222222222222222222", "other-1.0"),
    ]
    .map(|(digest, name)| StoreObject {
        store_path: format!("/nix/store/{digest}-{name}"),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

fn zlib(contents: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(contents, 1)
}

/// The contents of a record that can have padding.
fn unpacked(record: &[u8]) -> Vec<u8> {
    let mut contents = Vec::new();
    flate2::bufread::ZlibDecoder::new(&record[4..])
        .read_to_end(&mut contents)
        .unwrap();
    assert_eq!((contents.len() as u32).to_be_bytes(), record[..4]);
    contents
}

fn record(len: usize, data: &[&[u8]]) -> Vec<u8> {
    [&(len as u32).to_be_bytes(), &data.concat()[..]].concat()
}

/// Some code with `path`.
fn code(path: &str) -> Vec<u8> {
    let mut text = format!("which <- function(names) system(\"{path}/bin/which\")\n");
    for n in 0..150 {
        text += &format!("value_{} <- {}\n", n * 7919 % 1000, n * 104729 % 9973);
    }
    text.into_bytes()
}

/// R's serialization, as its manual describes it.
#[derive(Default)]
struct Serial(Vec<u8>);

impl Serial {
    fn number(&mut self, value: i32) {
        self.0.extend(value.to_be_bytes());
    }

    fn numbers(&mut self, kind: i32, values: &[i32]) {
        self.number(kind);
        self.number(values.len() as i32);
        values.iter().for_each(|&value| self.number(value));
    }

    fn string(&mut self, text: &str) {
        self.number(0x40009);
        self.number(text.len() as i32);
        self.0.extend(text.as_bytes());
    }

    /// The attribute with the names of a list. `first` is where the symbol is
    /// new, and later ones refer to it.
    fn names(&mut self, names: &[&str], first: bool) {
        self.number(0x402);
        if first {
            self.number(1);
            self.string("names");
        } else {
            self.number(0x1ff);
        }
        self.numbers(16, &[]);
        let len = self.0.len();
        self.0[len - 4..].copy_from_slice(&(names.len() as i32).to_be_bytes());
        names.iter().for_each(|name| self.string(name));
        self.number(254);
    }
}

/// An index with the last of `places` as a reference, and the others as
/// variables.
fn index(places: &[(usize, usize)], compressed: i32) -> Vec<u8> {
    index_with(places, compressed, None)
}

/// [index] where the reference is a list of one `part`, as for a large environment.
fn index_with(places: &[(usize, usize)], compressed: i32, part: Option<&str>) -> Vec<u8> {
    let mut out = Serial(b"X\n".to_vec());
    out.number(3);
    out.number(0x0004_0602);
    out.number(0x0003_0500);
    out.number(5);
    out.0.extend(b"UTF-8");
    out.number(0x213);
    out.number(3);
    let (last, first) = places.split_last().unwrap();
    for (group, new) in [(first, true), (std::slice::from_ref(last), false)] {
        out.number(0x213);
        out.number(group.len() as i32);
        for &(start, len) in group {
            let part = part.filter(|_| !new);
            if part.is_some() {
                out.number(0x213);
                out.number(1);
            }
            out.numbers(13, &[start as i32, len as i32]);
            if let Some(part) = part {
                out.names(&[part], false);
            }
        }
        let names: Vec<_> = group.iter().map(|_| "name").collect();
        out.names(&names, new);
    }
    // As R writes them: TRUE, an integer and a floating-point number.
    match compressed {
        1 => out.numbers(10, &[1]),
        2 => out.numbers(13, &[2]),
        _ => {
            out.number(14);
            out.number(1);
            out.0.extend(f64::from(compressed).to_be_bytes());
        }
    }
    out.names(&["variables", "references", "compressed"], false);
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&out.0).unwrap();
    gzip.finish().unwrap()
}

/// The `.rdb` and `.rdx` file with `records`.
fn database(records: &[Vec<u8>], compressed: i32) -> (Vec<u8>, Vec<u8>) {
    let mut start = 0;
    let mut places = Vec::new();
    for record in records {
        places.push((start, record.len()));
        start += record.len();
    }
    (records.concat(), index(&places, compressed))
}

/// Relocate a package with the files, and return its database and report.
fn relocated(rdb: &[u8], rdx: Option<&[u8]>) -> Result<(Vec<u8>, Report)> {
    let (source, output) = (private(), private());
    let objects = objects();
    write(source.path(), &objects, rdb, rdx);
    let report = without_sync(|| relocate(source.path(), output.path(), output.path(), &objects))?;
    let file = report.objects[0].path.join(RDB);
    if let Some(rdx) = rdx {
        assert_eq!(fs::read(file.with_extension("rdx"))?, rdx);
    }
    let verified = verify_relocated(source.path(), output.path(), &objects);
    check_reuse(output.path(), verified, &report);
    Ok((fs::read(file)?, report))
}

fn write(source: &Path, objects: &[StoreObject; 3], rdb: &[u8], rdx: Option<&[u8]>) {
    let file = input(source, &objects[0]).join(RDB);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, rdb).unwrap();
    if let Some(rdx) = rdx {
        fs::write(file.with_extension("rdx"), rdx).unwrap();
    }
    for object in &objects[1..] {
        fs::create_dir(input(source, object)).unwrap();
    }
}

fn refused(rdb: &[u8], rdx: &[u8], message: &str) {
    let error = relocated(rdb, Some(rdx)).unwrap_err();
    assert!(error.to_string().ends_with(message), "{error}");
}

#[test]
fn rewrites_a_record_in_its_place() {
    let [_, which, _] = objects();
    let old = code(&which.store_path);
    let plain = record(9, &[&zlib(b"unchanged")]);
    let changed = record(old.len(), &[&zlib(&old)]);
    let (rdb, rdx) = database(&[plain.clone(), changed.clone(), plain.clone()], 1);
    let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();

    assert_eq!(report.archives_changed, 1);
    assert_eq!(new.len(), rdb.len());
    let (start, rest) = new.split_at(plain.len());
    let (middle, end) = rest.split_at(changed.len());
    assert_eq!((start, end), (&plain[..], &plain[..]));
    let path = report.objects[1].path.to_str().unwrap();
    assert_eq!(path.len(), which.store_path.len());
    assert_eq!(unpacked(middle), code(path));
}

/// Which bytes a compressor writes depends on its version, so any stream with
/// the right contents is right.
#[test]
fn verification_compares_the_contents_of_changed_records() {
    let (source, output) = (private(), private());
    let objects = objects();
    let old = code(&objects[1].store_path);
    let plain = record(9, &[&zlib(b"unchanged")]);
    // Room for a worse compressor.
    let loose = record(old.len(), &[&zlib(&old), &[0; 100]]);
    let (rdb, rdx) = database(&[loose.clone(), plain.clone(), loose.clone()], 1);
    write(source.path(), &objects, &rdb, Some(&rdx));
    let prefix = output.path();
    let report = without_sync(|| relocate(source.path(), prefix, prefix, &objects)).unwrap();
    if !supports_reuse(prefix) {
        return;
    }
    let verify = || verify_relocated(source.path(), prefix, &objects);
    assert_eq!(verify().unwrap(), report);
    let file = report.objects[0].path.join(RDB);
    let replace = |bytes: &[u8]| {
        let mode = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o644);
        fs::write(&file, bytes).unwrap();
        mode(0o444);
    };
    let right = fs::read(&file).unwrap();
    let new = code(report.objects[1].path.to_str().unwrap());
    let first = |contents: &[u8], level| {
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(contents, level);
        let mut bytes = right.clone();
        bytes[4..loose.len()].fill(0);
        bytes[4..4 + packed.len()].copy_from_slice(&packed);
        bytes
    };
    let mut different = 0;
    for level in [1, 3, 6, 10] {
        let other = first(&new, level);
        different += usize::from(other != right);
        replace(&other);
        let verified = verify().unwrap();
        // The digest is of what is there.
        assert_eq!(verified == report, other == right);
        verified.verify_at(prefix).unwrap();
    }
    assert!(different > 1);

    let mut contents = new.clone();
    *contents.last_mut().unwrap() = b'!';
    let mut padding = right.clone();
    padding[loose.len() - 1] = 1;
    let mut header = right.clone();
    header[3] ^= 1;
    // The record between them, with the same contents in another stream.
    let mut between = right.clone();
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(b"unchanged", 0);
    let at = loose.len() + 4;
    let len = packed.len().min(plain.len() - 4);
    between[at..at + len].copy_from_slice(&packed[..len]);
    for wrong in [first(&contents, 9), padding, header, between, rdb.clone()] {
        assert_ne!(wrong, right);
        replace(&wrong);
        assert_eq!(verify().unwrap_err().kind(), ErrorKind::InvalidData);
    }
    replace(&right);
    assert_eq!(verify().unwrap(), report);
}

/// A record that is too short for the digest in a new path.
fn tight(contents: &[u8]) -> Vec<u8> {
    let mut packed = Vec::new();
    let options = zopfli::Options::default();
    zopfli::compress(options, zopfli::Format::Zlib, contents, &mut packed).unwrap();
    record(contents.len(), &[&packed])
}

/// A list of R with names, and with `own` instead of the text "PATH".
fn list(out: &mut Serial, items: &[(&str, &[&str])], own: &str) {
    out.number(0x213);
    out.number(items.len() as i32);
    for (_, texts) in items {
        out.number(16);
        out.number(texts.len() as i32);
        for text in *texts {
            out.string(&text.replace("PATH", own));
        }
    }
    let names: Vec<_> = items.iter().map(|(name, _)| *name).collect();
    out.names(&names, false);
}

/// An environment as a package's database has it, with some variables and a
/// class.
fn environment(own: &str, bindings: &[(&str, &[&str])], class: &str) -> Vec<u8> {
    let mut out = Serial(b"X\n".to_vec());
    for number in [2, 0x0004_0602, 0x0002_0300] {
        out.number(number);
    }
    out.number(0x213);
    out.number(3);
    // The first list of all has the symbol.
    out.number(0x213);
    out.number(0);
    out.names(&[], true);
    list(&mut out, bindings, own);
    list(&mut out, &[("class", &[class])], own);
    out.names(&["enclos", "bindings", "attributes"], false);
    out.0
}

#[test]
fn a_record_that_gets_too_long_keeps_only_harmless_paths() {
    let [own, _, other] = objects();
    let own = own.store_path;
    let outside = other.store_path.replace('2', "3");
    let namespace = |path| -> [(&str, &[&str]); 4] {
        let path = match path {
            true => &["PATH/library/demo"][..],
            false => &["demo"],
        };
        [
            ("exports", &[]),
            ("imports", &[]),
            ("path", path),
            ("spec", &["demo"]),
        ]
    };
    let file: &[(&str, &[&str])] = &[("filename", &["PATH/library/demo"])];
    let harmless = record(9, &[&zlib(b"unchanged")]);
    // The last one is an environment of the package.
    let as_environment = |contents: &[u8]| database(&[harmless.clone(), tight(contents)], 1);
    let environments = [
        environment(&own, &namespace(true), "none"),
        environment(&own, file, "srcfile"),
    ];
    let mut kept = vec![database(
        &vec![tight(format!("{outside}/bin/cc").as_bytes()); 2],
        1,
    )];
    for contents in &environments {
        let (rdb, rdx) = as_environment(contents);
        let places = [
            (0, harmless.len()),
            (harmless.len(), rdb.len() - harmless.len()),
        ];
        // Itself, and a value of it that looks like one.
        kept.push((rdb.clone(), index_with(&places, 1, Some("eagerKey"))));
        let value = index_with(&places, 1, Some("lazyKeys"));
        refused(&rdb, &value, "whose record gets too long");
        kept.push((rdb, rdx));
        // So can a variable, also one that shares its record with an environment.
        let (rdb, rdx) = database(&[tight(contents), harmless.clone()], 1);
        refused(&rdb, &rdx, "whose record gets too long");
        let rdx = index(&[places[0], places[1], places[1]], 1);
        refused(
            &as_environment(contents).0,
            &rdx,
            "whose record gets too long",
        );
    }
    for (rdb, rdx) in kept {
        let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
        assert_eq!((new, report.archives_changed), (rdb.clone(), 0));
        // It points nowhere else, as nothing changed it.
        assert!(report.dangling.is_empty());

        // A search that leaves out the slow work can't say that it stays.
        let objects = objects();
        let paths = Paths::new(Path::new("/tmp/abc"), &objects).unwrap();
        let index = rdb::Index::read(&rdx[..]);
        let own = &objects[0].store_path;
        let searched = rdb::rewrite(&mut rdb.clone(), &index, own, &paths, None, None);
        assert_eq!(searched.unwrap_err().kind(), ErrorKind::Unsupported);
    }
    // R leaves everything else as it is.
    let mut variable = Serial(b"X\n".to_vec());
    for number in [2, 0x0004_0602, 0x0002_0300, 16, 1] {
        variable.number(number);
    }
    variable.string(&format!("{own}/library/demo"));
    let twice = [&namespace(true)[..], &[("other", &["PATH/library/demo"])]].concat();
    let elsewhere = [&namespace(false)[..], file].concat();
    for contents in [
        variable.0,
        environment(&own, &twice, "none"),
        environment(&own, &elsewhere, "none"),
        environment(&own, &namespace(true)[..3], "none"),
        environment(&own, file, "none"),
        environment(&other.store_path, &namespace(true), "none"),
        environment(&other.store_path, file, "srcfile"),
        format!("{outside} {}", other.store_path).into_bytes(),
    ] {
        let (rdb, rdx) = as_environment(&contents);
        refused(&rdb, &rdx, "whose record gets too long");
    }
}

/// A record with `contents`, which has as much room as the usual compressor
/// needs for them, but for 20 bytes.
fn dense(contents: &[u8]) -> Vec<u8> {
    let usual = miniz_oxide::deflate::compress_to_vec_zlib(contents, 9).len();
    let mut record = tight(contents);
    assert!(record.len() + 40 < usual, "{} {usual}", record.len());
    record.resize(usual - 20, 0);
    record
}

#[test]
fn a_denser_stream_makes_room_for_a_path() {
    let [own, which, _] = objects();
    for (at, path) in [own.store_path, which.store_path].iter().enumerate() {
        let record = dense(&code(path));
        let (rdb, rdx) = database(&vec![record.clone(); 2], 1);
        let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
        let path = report.objects[at].path.to_str().unwrap();
        assert_eq!(unpacked(&new[..record.len()]), code(path));
    }
}

/// As much as one slow record can have, with a path that can stay.
fn slow() -> Vec<u8> {
    let path = objects()[2].store_path.replace('2', "3");
    let mut contents = format!("{path}/bin/cc").into_bytes();
    contents.resize(128 << 10, 0);
    tight(&contents)
}

#[test]
fn slow_work_has_a_limit_for_each_record_and_file() {
    let [_, which, _] = objects();
    let small = dense(&code(&which.store_path));
    let (rdb, rdx) = database(&[slow(), small.clone(), small.clone()], 1);
    assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().1.archives_changed, 1);
    let (rdb, rdx) = database(&[slow(), slow(), small], 1);
    refused(&rdb, &rdx, "whose record gets too long");
    let mut large = code(&which.store_path);
    large.resize((128 << 10) + 1, 0);
    let (rdb, rdx) = database(&vec![dense(&large); 2], 1);
    refused(&rdb, &rdx, "whose record gets too long");
}

#[test]
fn slow_work_has_a_limit_for_each_package() {
    let objects = objects();
    let (rdb, rdx) = database(&vec![slow(); 2], 1);
    for (files, fits) in [(4, true), (5, false)] {
        let (source, output) = (private(), private());
        write(source.path(), &objects, &rdb, Some(&rdx));
        // Another package has an amount of its own.
        for object in &objects[..2] {
            for n in 1..files {
                let file = input(source.path(), object).join(format!("library/{n}/R/{n}.rdb"));
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, &rdb).unwrap();
                fs::write(file.with_extension("rdx"), &rdx).unwrap();
            }
        }
        let run = || relocate(source.path(), output.path(), output.path(), &objects);
        let result = without_sync(run);
        assert_eq!(result.is_ok(), fits);
        if let Err(error) = result {
            let message = "more than 1 MiB of records in R databases that get too long";
            assert!(error.to_string().ends_with(message), "{error}");
        }
    }
}

#[test]
fn a_mark_tells_the_kind_of_a_record() {
    let [_, which, _] = objects();
    let path = which.store_path.as_bytes();
    let records = [
        record(path.len(), &[b"0", path]),
        record(9, &[b"2", b"BZh91AY&SY not read"]),
        record(9, &[b"Z", b"not read"]),
    ];
    for compressed in [2, 3] {
        let (rdb, rdx) = database(&records, compressed);
        let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
        let path = report.objects[1].path.to_str().unwrap().as_bytes();
        assert_eq!(new[..records[0].len()], record(path.len(), &[b"0", path]));
        assert_eq!(new[records[0].len()..], rdb[records[0].len()..]);
    }
    let (rdb, rdx) = database(&vec![record(4, &[b"?", b"data"]); 2], 2);
    refused(&rdb, &rdx, "unknown record in an R database");
    // Without marks, no record is stored as it is.
    let (rdb, rdx) = database(&vec![record(path.len(), &[b"0", path]); 2], 1);
    refused(&rdb, &rdx, "damaged record in an R database");
    let (rdb, rdx) = database(&vec![record(path.len(), &[b"Z", path]); 2], 2);
    refused(&rdb, &rdx, "outside the records of an R database");
}

#[test]
fn only_a_database_with_its_index_is_read() {
    let [_, which, _] = objects();
    let old = code(&which.store_path);
    let records = vec![record(old.len(), &[&zlib(&old)]); 2];
    let (rdb, rdx) = database(&records, 1);
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(&rdx[..])
        .read_to_end(&mut plain)
        .unwrap();
    let cut = |len| {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&plain[..len]).unwrap();
        gzip.finish().unwrap()
    };
    // Without an index it is another program's.
    let (new, report) = relocated(&rdb, None).unwrap();
    assert_eq!((new, report.archives_changed), (rdb.clone(), 0));
    // R's, but in a form that isn't known.
    let mut unknown: Vec<_> = (2..plain.len()).step_by(7).map(cut).collect();
    unknown.push(index(&[(0, 9), (9, 9)], 4));
    // Damaged or cut off before it says whose it is.
    unknown.extend([0, 1, 2, 10, 12].map(|len| rdx[..len].to_vec()));
    unknown.extend([1, 2].map(|len| plain[..len].to_vec()));
    unknown.extend([cut(0), cut(1), [cut(0), rdx.clone()].concat()]);
    unknown.extend([0, 1].map(|at| {
        let mut damaged = rdx.clone();
        damaged[at] ^= 1;
        damaged
    }));
    unknown.push(b"another program's".to_vec());
    // A record with two lengths.
    let len = records[0].len();
    unknown.push(index(&[(0, len), (0, len - 1)], 1));
    let mut damaged = rdx.clone();
    damaged[10] = 0xff;
    unknown.push(damaged);
    // R can read an index without gzip too.
    unknown.push(plain.clone());
    for magic in [&b"BZh91AY&SY"[..], b"\xfd7zXZ\0\0\x04", b"\x5d\0\0\x80\0"] {
        unknown.push(magic.to_vec());
    }
    let harmless = record(9, &[&zlib(b"unchanged")]).repeat(3);
    let outside = code(&which.store_path.replace('0', "1"));
    let outside = record(outside.len(), &[&zlib(&outside)]).repeat(2);
    for rdx in unknown {
        refused(&rdb, &rdx, "unknown index of an R database");
        // Without a path of the closure, it doesn't matter.
        for rdb in [&harmless, &outside, &b"another program's".to_vec()] {
            let (new, report) = relocated(rdb, Some(&rdx)).unwrap();
            assert_eq!((&new, report.archives_changed), (rdb, 0));
        }
    }
}

/// Only a compressed path of the closure stops it.
#[test]
fn a_database_of_another_program_is_an_ordinary_file() {
    let [_, which, _] = objects();
    let foreign = Some(&b"another program's"[..]);
    let visible = format!("{}/bin/which\n", which.store_path).into_bytes();
    let (new, _) = relocated(&visible, foreign).unwrap();
    assert!(new != visible && new.len() == visible.len());
    let compressed = zlib(b"unchanged");
    assert_eq!(relocated(&compressed, foreign).unwrap().0, compressed);
}

#[test]
fn an_index_that_fails_to_be_read_is_unknown() {
    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> Result<usize> {
            Err(ErrorKind::PermissionDenied.into())
        }
    }
    let index = rdb::Index::read(std::io::BufReader::new(Failing));
    assert!(matches!(index, rdb::Index::Unknown));
}

/// Installs of earlier versions have the old paths in these databases, and
/// are only made again for another version.
#[test]
fn the_version_tells_installs_with_old_databases_apart() {
    const { assert!(crate::TRANSFORM_VERSION >= 27) };
}

#[test]
fn a_change_points_other_paths_elsewhere() {
    let outside = objects()[2].store_path.replace('2', "3");
    let old = code(&outside);
    let (rdb, rdx) = database(&vec![record(old.len(), &[&zlib(&old)]); 2], 1);
    let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
    assert_ne!(new, rdb);
    assert_eq!(report.dangling, [outside].into());
}

#[test]
fn an_unknown_index_does_not_end_the_search_early() {
    let [_, which, _] = objects();
    let old = code(&which.store_path);
    let good = record(old.len(), &[&zlib(&old)]);
    let harmless = record(9, &[&zlib(b"unchanged")]);
    let (_, rdx) = database(&vec![harmless.clone(); 2], 4);
    // 0x78 and a check byte that fits look like the start of a stream.
    let marked = record(9, &[b"2", b"BZh91AY&SY x\x9c not read"]);
    for (records, message) in [
        (vec![harmless.clone(), good.clone()], true),
        (vec![marked.clone(), good.clone()], true),
        (vec![marked.clone(), harmless.clone(), good], true),
        // Stored as it is.
        (
            vec![
                marked.clone(),
                harmless.clone(),
                record(old.len(), &[b"0", &old]),
            ],
            true,
        ),
        (vec![marked.clone(), harmless], false),
        (vec![marked], false),
    ] {
        let rdb = records.concat();
        if message {
            refused(&rdb, &rdx, "unknown index of an R database");
        } else {
            assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
        }
    }
}

#[test]
fn a_stream_that_the_index_leaves_out_is_searched() {
    let [_, which, _] = objects();
    let message = "a store reference outside the records of an R database";
    let old = code(&which.store_path);
    let (good, other) = (zlib(&old), zlib(b"unchanged"));
    let plain = record(9, &[&other]);
    for (stream, stops) in [(&good, true), (&other, false)] {
        let extra = record(old.len(), &[stream]);
        let (size, more) = (plain.len(), extra.len());
        let two = 2 * size + more;
        for (rdb, places) in [
            // Before, between and after the records, and behind the stream of one.
            (
                [&extra[..], &plain, &plain].concat(),
                [(more, size), (more + size, size)],
            ),
            (
                [&plain[..], &extra, &plain].concat(),
                [(0, size), (size + more, size)],
            ),
            (
                [&plain[..], &plain, &extra].concat(),
                [(0, size), (size, size)],
            ),
            (
                [&plain[..], &plain, &extra].concat(),
                [(0, size), (size, two - size)],
            ),
        ] {
            let rdx = index(&places, 1);
            if stops {
                refused(&rdb, &rdx, message);
            } else {
                assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
            }
        }
    }
}

/// A place that looks like a stream can cost a lot to read before it fails.
#[test]
fn false_starts_have_a_limit() {
    let mut broken = zlib(&vec![0; 40 << 20]);
    let len = broken.len();
    broken[len - 1] ^= 1;
    let harmless = record(9, &[&zlib(b"unchanged")]);
    let mut rdb = harmless.repeat(2);
    let rdx = index(&[(0, harmless.len()), (harmless.len(), harmless.len())], 1);
    rdb.extend(broken.repeat(20));
    assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
    rdb.extend(broken.repeat(10));
    refused(&rdb, &rdx, "too much unknown data in an R database");
    // Without R's index, too, as the rest was not searched.
    refused(
        &rdb,
        b"another program's",
        "too much unknown data in an R database",
    );
}

/// Only its end tells whether it is a stream, and that can be far away.
#[test]
fn one_stream_that_the_index_leaves_out_has_the_same_limit() {
    const PART: usize = 64 << 20;
    let mut part = flate2::Compress::new(flate2::Compression::fast(), false);
    let mut block = Vec::with_capacity(1 << 20);
    part.compress_vec(&vec![0; PART], &mut block, flate2::FlushCompress::Full)
        .unwrap();
    assert_eq!(part.total_in(), PART as u64);
    let harmless = record(9, &[&zlib(b"unchanged")]);
    let rdx = index(&[(0, harmless.len()), (harmless.len(), harmless.len())], 1);
    // With a wrong sum it only looks like a stream.
    let stream = |parts: usize, wrong: u32| {
        // Each part stands for itself, and an empty last block ends the stream.
        let mut stream = [&b"\x78\x01"[..], &block.repeat(parts), b"\x03\0"].concat();
        let sum = (parts * PART % 65521) as u32;
        stream.extend(((sum << 16 | 1) ^ wrong).to_be_bytes());
        stream
    };
    for (streams, stops) in [
        (stream(2, 0), false),
        (stream(17, 0), true),
        // What only looks like one leaves less for the next.
        ([stream(9, 1), stream(9, 0)].concat(), true),
    ] {
        let rdb = [harmless.repeat(2), streams].concat();
        if stops {
            refused(&rdb, &rdx, "too much unknown data in an R database");
        } else {
            assert!(relocated(&rdb, Some(&rdx)).unwrap().0 == rdb);
        }
    }
}

#[test]
fn an_index_that_is_a_link_is_unknown() {
    let (source, output) = (private(), private());
    let objects = objects();
    let old = code(&objects[1].store_path);
    let (rdb, rdx) = database(&vec![record(old.len(), &[&zlib(&old)]); 2], 1);
    write(source.path(), &objects, &rdb, Some(&rdx));
    let index = input(source.path(), &objects[0])
        .join(RDB)
        .with_extension("rdx");
    fs::rename(&index, index.with_extension("other")).unwrap();
    std::os::unix::fs::symlink("demo.other", &index).unwrap();
    let error = relocate(source.path(), output.path(), output.path(), &objects).unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("unknown index of an R database"),
        "{error}"
    );
}

#[test]
fn large_records_are_only_searched() {
    let [_, which, _] = objects();
    // Over the limit for a record that changes. A path crosses two pieces.
    let mut contents = vec![b' '; (64 << 20) + 1];
    let large = |contents: &[u8]| database(&vec![record(contents.len(), &[&zlib(contents)]); 2], 1);
    let (rdb, rdx) = large(&contents);
    assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
    let at = (64 << 10) - 20;
    let end = at + which.store_path.len();
    contents[at..end].copy_from_slice(which.store_path.replace('0', "1").as_bytes());
    let (rdb, rdx) = large(&contents);
    assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
    // What is behind such a stream is searched all the same.
    let hidden = zlib(&code(&which.store_path));
    let behind = record(contents.len(), &[&zlib(&contents), &hidden]);
    let (rdb, rdx) = database(&[record(9, &[&zlib(b"unchanged")]), behind], 1);
    let message = "a store reference outside the records of an R database";
    refused(&rdb, &rdx, message);
    contents[at..end].copy_from_slice(which.store_path.as_bytes());
    let (rdb, rdx) = large(&contents);
    refused(&rdb, &rdx, "in more than 64 MiB of an R database");
    // Each of these can change, but not all in one file.
    contents.truncate(60 << 20);
    let one = record(contents.len(), &[&zlib(&contents)]);
    let (rdb, rdx) = database(&vec![one; 5], 1);
    refused(&rdb, &rdx, "in more than 256 MiB of an R database");
}

#[test]
fn stored_records_have_the_same_limits() {
    let [_, which, _] = objects();
    let path = which.store_path.as_bytes();
    let foreign = which.store_path.replace('0', "1");
    let stored = |len: usize, path: &[u8]| {
        let rest = vec![b' '; len - path.len()];
        record(len, &[b"0", path, &rest])
    };
    let small = record(path.len(), &[b"0", path]);
    let (rdb, rdx) = database(&[small.clone(), stored(64 << 20, path)], 2);
    let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
    let place = report.objects[1].path.to_str().unwrap().as_bytes();
    let expected = [record(place.len(), &[b"0", place]), stored(64 << 20, place)];
    assert!(new == expected.concat());
    let (rdb, rdx) = database(&[small.clone(), stored((64 << 20) + 1, path)], 2);
    refused(&rdb, &rdx, "in more than 64 MiB of an R database");
    let (rdb, rdx) = database(&vec![stored(60 << 20, path); 5], 2);
    refused(&rdb, &rdx, "in more than 256 MiB of an R database");
    // One of another object leads nowhere either way.
    let large = stored((64 << 20) + 1, foreign.as_bytes());
    let (rdb, rdx) = database(&[small.clone(), large.clone()], 2);
    let (new, _) = relocated(&rdb, Some(&rdx)).unwrap();
    assert!(new[small.len()..] == large && new[..small.len()] != small);
}

/// The change would leave the checksums of the archive wrong.
#[test]
fn refuses_a_database_that_is_also_an_archive() {
    let [_, which, _] = objects();
    let path = which.store_path.as_bytes();
    let database = |first: Vec<u8>| {
        let zip = then_zip(b"unchanged".to_vec());
        database(&[first, record(zip.len(), &[b"0", &zip])], 2)
    };
    let (rdb, rdx) = database(record(path.len(), &[b"0", path]));
    assert_eq!(binary::archive_in(&rdb).unwrap(), Some("ZIP"));
    refused(
        &rdb,
        &rdx,
        "a ZIP archive, whose checksums the change would leave stale",
    );
    let (rdb, rdx) = database(record(9, &[b"0", b"unchanged"]));
    assert_eq!(relocated(&rdb, Some(&rdx)).unwrap().0, rdb);
}

/// Its contents would add up to too much memory over all threads.
#[test]
fn only_one_large_file_changes_at_a_time() {
    let [_, which, _] = objects();
    let with_path = |len: usize| {
        let mut contents = vec![b' '; len];
        contents[..which.store_path.len()].copy_from_slice(which.store_path.as_bytes());
        database(&vec![record(len, &[&zlib(&contents)]); 2], 1)
    };
    let changes = |(rdb, rdx): &(Vec<u8>, Vec<u8>)| {
        assert!(relocated(rdb, Some(rdx)).unwrap().0 != *rdb);
    };
    let small = with_path(rdb::SMALL / 2);
    let large = with_path(rdb::SMALL / 2 + 1);
    let started = Instant::now();
    changes(&large);
    let usual = started.elapsed();
    let (send, done) = std::sync::mpsc::channel();
    let (first, second) = std::thread::scope(|scope| {
        let other = rdb::LARGE.lock().unwrap_or_else(PoisonError::into_inner);
        let start = |database| {
            let (changes, send) = (&changes, send.clone());
            scope.spawn(move || {
                changes(database);
                send.send(()).unwrap();
            });
        };
        // This one doesn't wait.
        start(&small);
        let first = done.recv_timeout(usual * 20 + Duration::from_secs(20));
        start(&large);
        let second = done.recv_timeout(usual * 3 + Duration::from_millis(200));
        // Before any assertion, as the threads have to end.
        drop(other);
        (first, second)
    });
    assert!(first.is_ok(), "a small one waited");
    assert!(second.is_err(), "a large one did not wait");
}

#[test]
fn a_path_can_be_visible_in_a_record() {
    let [_, which, _] = objects();
    // zlib leaves what doesn't compress as it is.
    let text = [&code("")[..20], which.store_path.as_bytes(), b"/bin"].concat();
    let data = miniz_oxide::deflate::compress_to_vec_zlib(&text, 0);
    let one = record(text.len(), &[&data]);
    let (rdb, rdx) = database(&vec![one.clone(); 2], 1);
    let (new, report) = relocated(&rdb, Some(&rdx)).unwrap();
    let path = report.objects[1].path.to_str().unwrap();
    let expected = [&code("")[..20], path.as_bytes(), b"/bin"].concat();
    assert_eq!(unpacked(&new[..one.len()]), expected);
}

#[test]
fn refuses_damaged_and_too_large_databases() {
    let [_, which, _] = objects();
    let old = code(&which.store_path);
    let packed = zlib(&old);
    let good = record(old.len(), &[&packed]);
    let twice = |bad: Vec<u8>| database(&[good.clone(), bad], 1);

    let (rdb, rdx) = twice(record(old.len() + 1, &[&packed]));
    refused(&rdb, &rdx, "wrong length in an R database");
    let (rdb, rdx) = twice(record(old.len() - 1, &[&packed]));
    refused(&rdb, &rdx, "wrong length in an R database");
    let (rdb, rdx) = twice(record(old.len(), &[&packed[..packed.len() - 1]]));
    refused(&rdb, &rdx, "damaged record in an R database");
    let (rdb, rdx) = twice(record(old.len(), &[&packed, b"more"]));
    refused(&rdb, &rdx, "unknown data in a record of an R database");
    let (rdb, _) = twice(good.clone());
    for places in [
        [(0, 20), (19, 20)],
        [(0, 20), (20, rdb.len())],
        [(0, 4), (4, 20)],
    ] {
        refused(&rdb, &index(&places, 1), "invalid index of an R database");
    }
}
