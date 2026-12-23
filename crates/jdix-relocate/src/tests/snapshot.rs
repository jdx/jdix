//! V8 startup snapshots, laid out as in V8's `snapshot.cc`.

use super::existing::supports_reuse;
use super::store::{LIB, OUT, TOOL, relocate_file, store_dir};
use super::{Paths, Report, StoreObject, Temp, binary, input, jq, private, relocate, support};
use crate::{Check, restore_store, tree, verify_relocated, verify_relocated_with};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The versions of V8 in Node.js 18.20.8, 19.9.0 and 20.20.1.
const VERSIONS: [&str; 3] = [NODE, "10.8.168.25-node.16", "11.3.244.8-node.34"];
const NODE: &str = "10.2.154.26-node.39";
const MAGIC: u32 = 0xc0de_0563;

/// Adler-32 from `start`, one byte at a time.
fn adler32(start: u32, bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (start, 0);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    b * 65536 + a
}

/// Record the checksum of a whole snapshot.
fn sum(mut snapshot: Vec<u8>) -> Vec<u8> {
    let sum = adler32(0, &snapshot[12..]);
    snapshot[8..12].copy_from_slice(&sum.to_le_bytes());
    snapshot
}

/// A snapshot with a startup part, a read-only part, a shared heap and a
/// context each for the rest of `parts`.
fn snapshot(version: &str, parts: &[Vec<u8>]) -> Vec<u8> {
    let contexts = parts.len() - 3;
    let mut bytes = Vec::new();
    for word in [contexts as u32, 1, 0] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(version.as_bytes());
    bytes.resize(76, 0);
    let mut at = (76 + 4 * (2 + contexts)).next_multiple_of(8);
    let start = at;
    for part in &parts[..parts.len() - 1] {
        at += 8 + part.len();
        bytes.extend((at as u32).to_le_bytes());
    }
    bytes.resize(start, 0);
    for part in parts {
        bytes.extend(MAGIC.to_le_bytes());
        bytes.extend((part.len() as u32).to_le_bytes());
        bytes.extend(part);
    }
    sum(bytes)
}

/// The two snapshots of a `node` program, the second with `process.config`.
fn node(version: &str, path: &str) -> [Vec<u8>; 2] {
    let part = |text: &str| [b"\x01\x02", text.as_bytes(), b"\0\x03"].concat();
    let config = part(&format!("{path}\0\0-L{path}/lib"));
    // Longer than the sums can go without a division.
    let heap = vec![0xff; 20_000];
    let plain = part("");
    [
        snapshot(version, &[plain.clone(), heap.clone(), vec![], plain]),
        snapshot(
            version,
            &[config, heap, vec![], vec![7; 5], vec![], part("a"), vec![9]],
        ),
    ]
}

/// The bytes around the snapshots, in a program that names `path` too.
fn program(mut image: Vec<u8>, path: &str, snapshots: &[Vec<u8>]) -> Vec<u8> {
    image.extend(b"10.2.154.26-node.39\0");
    for snapshot in snapshots {
        image.extend(snapshot);
        image.extend(format!("\0{path}/share\x0010.2.").as_bytes());
    }
    image
}

/// Rewrite `bytes` for a prefix. Returns them and what `source` became.
fn rewritten(mut bytes: Vec<u8>, source: &str) -> (Vec<u8>, String) {
    let paths = Paths::new(Path::new("/home/test/.p"), &jq()).unwrap();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    (bytes, paths.by_source[source].to_str().unwrap().to_owned())
}

#[test]
fn a_changed_snapshot_gets_a_new_checksum() {
    // The usual sum starts from 1.
    assert_eq!(adler32(1, b"Wikipedia"), 0x11e6_0398);
    let source = &jq()[0].store_path;
    let elf = |path: &str| support::elf(&format!("{path}/ld.so"), path);
    let macho = |path: &str| support::macho(&format!("{path}/lib/a.dylib"), path);
    for image in [&elf as &dyn Fn(&str) -> Vec<u8>, &macho] {
        // The versions together, the last one first.
        let file = |path: &str| {
            let snapshots = VERSIONS.iter().rev().flat_map(|v8| node(v8, path));
            program(image(path), path, &snapshots.collect::<Vec<_>>())
        };
        let (new, local) = rewritten(file(source), source);
        assert_ne!(&local, source);
        assert!(new == file(&local));
    }
}

#[test]
fn anything_but_a_valid_snapshot_keeps_its_bytes() {
    let source = &jq()[0].store_path;
    let valid = node(NODE, source)[1].clone();
    // With a right checksum over the change.
    let changed = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = valid.clone();
        change(&mut bytes);
        sum(bytes)
    };
    let word = |at: usize, value: u32| {
        changed(&|bytes| bytes[at..at + 4].copy_from_slice(&value.to_le_bytes()))
    };
    let mut wrong_sum = valid.clone();
    wrong_sum[8] ^= 1;
    let mut cases = vec![
        wrong_sum,
        // No contexts, another number of them, or too many.
        word(0, 0),
        word(0, 3),
        word(0, 5),
        word(0, u32::MAX),
        // Its strings' hashes are stored.
        word(4, 0),
        // The read-only part starts elsewhere, or the shared heap does.
        word(76, 0),
        word(80, u32::MAX),
        // The startup part's magic number and length.
        word(104, 0xc0dd_0563),
        word(104, 0xc0de_0564),
        word(108, 0),
        word(108, u32::MAX),
        // Text after the version.
        changed(&|bytes| bytes[75] = b'x'),
        // The last part goes on after the end of the file.
        valid[..valid.len() - 1].to_vec(),
    ];
    // V8 versions that do not compare the checksum, and no versions.
    for version in [
        "10.7.193.13-node.16",
        "11.8.172.17-node.20",
        "12.4.254.21-node.33",
        "10.2.154",
        "10.2..1",
        "10.2.x.1",
    ] {
        cases.push(node(version, source)[1].clone());
    }
    for (i, case) in cases.iter().enumerate() {
        let mut file = support::elf("/lib/ld.so", "");
        file.extend(case);
        let (new, local) = rewritten(file.clone(), source);
        // As in any other data, only the paths change.
        let mut expected = file;
        while let Some(at) = memchr::memmem::find(&expected, source.as_bytes()) {
            expected[at..at + local.len()].copy_from_slice(local.as_bytes());
        }
        assert!(new == expected, "case {i}");
    }
}

#[test]
fn a_renamed_store_directory_and_a_restored_output_keep_checksums_right() {
    let file = |path: &str| {
        let image = support::elf(&format!("{path}/ld.so"), path);
        program(image, path, &node(NODE, path))
    };
    let store = store_dir();
    let local = |path: &str| path.replace("/nix/store", store.path().to_str().unwrap());
    let (new, _) = relocate_file(&store, &file(TOOL)).unwrap();
    assert!(new == file(&local(TOOL)));

    let built = store.path().join(&OUT["/nix/store/".len()..]);
    fs::write(&built, file(&local(LIB))).unwrap();
    let target = tempfile::tempdir().unwrap();
    let target = target.path().join("restored");
    restore_store(&built, &target, store.path(), &[]).unwrap();
    assert!(fs::read(target).unwrap() == file(LIB));
}

/// The closure of [jq] with `file` as its program, relocated to a prefix.
struct Installed {
    source: Temp,
    prefix: Temp,
    closure: Vec<StoreObject>,
    report: Report,
    program: PathBuf,
}

impl Installed {
    fn new(file: &[u8]) -> Self {
        let (source, prefix) = (private(), private());
        let closure = jq();
        for object in &closure {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let path = input(source.path(), &closure[0]).join("node");
        fs::write(&path, file).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        let report = relocate(source.path(), prefix.path(), prefix.path(), &closure).unwrap();
        let root = &report
            .objects
            .iter()
            .find(|object| object.source == closure[0])
            .unwrap()
            .path;
        let program = root.join("node");
        Self {
            source,
            prefix,
            closure,
            report,
            program,
        }
    }

    /// Replace the program, and seal the prefix again.
    fn write(&self, bytes: &[u8]) {
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&self.program, 0o755);
        fs::write(&self.program, bytes).unwrap();
        mode(&self.program, 0o555);
    }

    fn verify(&self) -> io::Result<Report> {
        verify_relocated(self.source.path(), self.prefix.path(), &self.closure)
    }

    /// The report of the full check, which must have the hashes of what is
    /// there and otherwise equal the one of the relocation.
    fn accepts(&mut self) {
        let report = self.verify().unwrap();
        report.verify_at(self.prefix.path()).unwrap();
        for object in &mut self.report.objects {
            object.tree_sha256 = tree::digest(&object.path, 0).unwrap();
        }
        assert_eq!(report, self.report);
    }

    fn refuses(&self, bytes: &[u8]) {
        self.write(bytes);
        let error = self.verify().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    }
}

/// Where the checksum fields are that differ between a file as relocation
/// writes it and its input, and what the input holds there.
fn checksums(new: &[u8], original: &[u8]) -> Vec<(usize, [u8; 4])> {
    let fields: Vec<_> = memchr::memmem::find_iter(original, &MAGIC.to_le_bytes())
        .filter_map(|magic| {
            // Before the startup part: the offsets of six or three parts.
            [104, 88].into_iter().find_map(|header| {
                let at = magic.checked_sub(header)? + 8;
                let sum = *original[at..].first_chunk::<4>()?;
                let version = VERSIONS
                    .iter()
                    .any(|version| original[at + 4..].starts_with(version.as_bytes()));
                (version && new[at..at + 4] != sum).then_some((at, sum))
            })
        })
        .collect();
    assert!(!fields.is_empty());
    fields
}

fn put(bytes: &mut [u8], (at, sum): (usize, [u8; 4])) {
    bytes[at..at + 4].copy_from_slice(&sum);
}

#[test]
fn a_prefix_with_the_old_checksums_is_still_accepted() {
    let source = &jq()[0].store_path;
    let image = support::elf(&format!("{source}/ld.so"), source);
    let original = program(image, source, &VERSIONS.map(|v8| node(v8, source)).concat());
    let mut installed = Installed::new(&original);
    if !supports_reuse(installed.prefix.path()) {
        return;
    }
    installed.accepts();
    let new = fs::read(&installed.program).unwrap();
    let fields = checksums(&new, &original);
    // One snapshot of each version names a path.
    assert_eq!(fields.len(), 3);
    let mut old = new.clone();
    for field in &fields {
        put(&mut old, *field);
    }
    installed.write(&old);
    installed.accepts();
    // By fingerprint too, first from the full check and then without it.
    let state = private();
    let manifest = state.path().join("manifest");
    for _ in 0..2 {
        let report = verify_relocated_with(
            installed.source.path(),
            installed.prefix.path(),
            &installed.closure,
            Check::Fingerprint(&manifest),
        )
        .unwrap();
        report.verify_at(installed.prefix.path()).unwrap();
    }

    // Another byte: at the start, in a snapshot, in a path, at the end.
    let path = memchr::memmem::rfind(&old, b"/share").unwrap() - 1;
    for at in [20, fields[0].0 + 4, fields[1].0 - 1, path, old.len() - 1] {
        for form in [&old, &new] {
            let mut bytes = form.clone();
            bytes[at] ^= 1;
            installed.refuses(&bytes);
        }
    }
    for &(at, sum) in &fields {
        // A third value, next to old ones and next to new ones.
        for form in [&old, &new] {
            let mut bytes = form.clone();
            put(&mut bytes, (at, [sum[0] ^ 0x55, sum[1], sum[2], sum[3]]));
            installed.refuses(&bytes);
        }
        // One field old and the others new, and the reverse.
        let mut bytes = new.clone();
        put(&mut bytes, (at, sum));
        installed.refuses(&bytes);
        let mut bytes = old.clone();
        bytes[at..at + 4].copy_from_slice(&new[at..at + 4]);
        installed.refuses(&bytes);
    }
    // Another length.
    installed.refuses(&old[..old.len() - 1]);
    installed.refuses(&[&old[..], b"\0"].concat());
    // Another mode.
    installed.write(&old);
    installed.accepts();
    fs::set_permissions(&installed.program, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(installed.verify().is_err());
}

// Relocation signs a changed image after its checksums, so the hashes of the
// code differ between both forms as well.
#[cfg(target_os = "macos")]
#[test]
fn a_signed_image_with_the_old_checksums_is_still_accepted() {
    use crate::binary::{CODESIGN_RUNS, adhoc, force_codesign};
    use std::process::Command;

    let source = &jq()[0].store_path;
    let dir = tempfile::tempdir().unwrap();
    let data: Vec<_> = VERSIONS
        .iter()
        .flat_map(|v8| node(v8, source))
        .flatten()
        .map(|byte| byte.to_string())
        .collect();
    let code = dir.path().join("main.c");
    fs::write(
        &code,
        format!(
            "const unsigned char data[] = {{{}}};\nint main(int n, char **v) {{ return data[n]; }}\n",
            data.join(",")
        ),
    )
    .unwrap();
    let image = dir.path().join("node");
    let built = Command::new("/usr/bin/cc")
        .arg("-Wl,-adhoc_codesign")
        .arg(&code)
        .arg("-o")
        .arg(&image)
        .status()
        .unwrap();
    assert!(built.success());
    let original = fs::read(image).unwrap();
    let codesign = |path: &Path, args: &[&str]| {
        let done = Command::new("/usr/bin/codesign")
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        done.status.success()
    };

    // Signed in place, then by codesign.
    for forced in [false, true] {
        let _codesign = forced.then(force_codesign);
        let mut installed = Installed::new(&original);
        assert_eq!(installed.report.macho_files_signed, 1);
        if !supports_reuse(installed.prefix.path()) {
            return;
        }
        installed.accepts();
        let new = fs::read(&installed.program).unwrap();
        let fields = checksums(&new, &original);
        assert_eq!(fields.len(), 3);
        // What 1.3 did: rewrite without the checksums, then sign.
        let sign = |fields: &[(usize, [u8; 4])]| {
            let mut bytes = new.clone();
            for field in fields {
                put(&mut bytes, *field);
            }
            let unsigned = bytes.clone();
            if forced {
                let path = dir.path().join("signed").join("node");
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                assert!(codesign(
                    &path,
                    &["--force", "--sign", "-", "--timestamp=none"]
                ));
                bytes = fs::read(path).unwrap();
            } else {
                assert!(adhoc::resign(&mut bytes));
            }
            assert!(bytes != unsigned);
            (bytes, unsigned)
        };
        let (old, unsigned) = sign(&fields);
        installed.write(&old);
        assert!(codesign(&installed.program, &["--verify", "--strict"]));
        CODESIGN_RUNS.set(0);
        installed.accepts();
        assert_eq!(CODESIGN_RUNS.get() > 0, forced);

        // The old checksums under the new signature, signed mixes, a signed
        // third value and a changed byte.
        installed.refuses(&unsigned);
        installed.refuses(&sign(&fields[..1]).0);
        installed.refuses(&sign(&fields[1..]).0);
        let mut third = fields.clone();
        third[0].1[0] ^= 0x55;
        installed.refuses(&sign(&third).0);
        let mut bytes = old;
        bytes[fields[0].0 + 4] ^= 1;
        installed.refuses(&bytes);
    }
}
