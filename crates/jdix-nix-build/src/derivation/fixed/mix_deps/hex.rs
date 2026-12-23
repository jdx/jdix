//! Unpacking a package from hex.pm the way Hex does, with the two files that it
//! adds: the package's metadata and its own manifest.

use super::super::npm_deps::write_file;
use super::super::tar::{TarKind, TarMember, TarRules, decompress, invalid, walk_tar};
use super::super::{file_digest, set_mode};
use super::project::HexLock;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Hex's own limits for a package and its contents.
pub(super) const MAX_TARBALL: u64 = 16 << 20;
const MAX_CONTENTS: u64 = 128 << 20;
const MAX_METADATA: u64 = 1 << 20;
/// The names of a package's files.
const MAX_NAMES: usize = super::super::tar::MAX_NAMES;
/// Names in the path of one of them, the same limit as for every output.
const MAX_DEPTH: usize = 256;
const METADATA: &str = "hex_metadata.config";
const MANIFEST: &str = ".hex";

const RULES: TarRules<'_> = TarRules {
    refused: &["path", "linkpath", "size"],
    directories: false,
    keep_extensions: true,
};

/// The files and bytes that may still be unpacked.
pub(super) struct Budget {
    pub(super) bytes: u64,
    pub(super) entries: usize,
    /// The bytes of archives, also of what is not written.
    pub(super) archives: u64,
}

impl Budget {
    pub(super) fn spend(&mut self, bytes: u64, entries: usize) -> io::Result<()> {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .ok_or_else(|| invalid("exceeds the unpacked size limit"))?;
        self.entries = self
            .entries
            .checked_sub(entries)
            .ok_or_else(|| invalid("exceeds the limit of unpacked files"))?;
        Ok(())
    }
}

enum Entry {
    Directory,
    /// Its offset and size in the archive.
    File(u64, u64),
    Symlink(String),
}

/// Unpack `tarball` as the new directory `path`. `scratch` is a file for
/// temporary data.
pub(super) fn unpack(
    tarball: &Path,
    lock: &HexLock,
    scratch: &Path,
    path: &Path,
    budget: &mut Budget,
) -> io::Result<()> {
    let mut file = fs::File::open(tarball)?;
    if let Some(outer) = &lock.outer
        && file_digest::<Sha256>(&mut file)?[..] != outer[..]
    {
        return Err(invalid("does not match its checksum in mix.lock"));
    }
    let Package { metadata, contents } = package(&mut file, lock)?;
    let compressed = scratch.with_extension("gz");
    fs::write(&compressed, contents)?;
    let limit = MAX_CONTENTS.min(budget.archives);
    let size = decompress(&compressed, scratch, limit).map_err(|err| {
        if limit < MAX_CONTENTS && err.kind() == io::ErrorKind::InvalidData {
            // Only this package's part of the limit for all of them was left.
            return io::Error::new(io::ErrorKind::Unsupported, err);
        }
        err
    })?;
    budget.archives -= size;
    fs::remove_file(&compressed)?;
    let mut tar = fs::File::open(scratch)?;
    let mut entries = entries(&mut tar, size, budget.entries)?;
    // Hex writes these two last.
    for name in [METADATA, MANIFEST] {
        if matches!(
            entries.remove(name),
            Some(Entry::Directory | Entry::Symlink(_))
        ) {
            return Err(invalid(format!("has {name}, which is not a file")));
        }
    }
    let bytes = entries.values().map(|entry| match entry {
        Entry::File(_, size) => *size,
        _ => 0,
    });
    let bytes: u64 = bytes.sum();
    let tools = build_tools(&metadata)?;
    let (new, old) = (
        manifest(lock, &tools, false)?,
        manifest(lock, &tools, true)?,
    );
    // The directory itself, these two files, and the one older versions of
    // Elixir add.
    let own = metadata.len() + new.len().max(old.len());
    budget.spend(bytes + own as u64, entries.len() + 4)?;

    fs::create_dir(path)?;
    for (name, entry) in &entries {
        let to = path.join(name);
        match entry {
            Entry::Directory => fs::create_dir(&to)?,
            Entry::File(offset, size) => {
                let mut file = fs::File::create_new(&to)?;
                tar.seek(SeekFrom::Start(*offset))?;
                let copied = io::copy(&mut Read::by_ref(&mut tar).take(*size), &mut file)?;
                if copied != *size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                drop(file);
                set_mode(&to, 0o444)?;
            }
            Entry::Symlink(target) => symlink(target, &to)?,
        }
    }
    write_file(&path.join(METADATA), &metadata)?;
    write_file(&path.join(MANIFEST), &new)?;
    drop(tar);
    fs::remove_file(scratch)
}

/// Replace the manifest of the unpacked package at `path` with the one that
/// Erlang/OTP 25 and older write. It can be as large as the metadata, so nothing
/// keeps those of all packages.
pub(super) fn set_old_manifest(path: &Path, lock: &HexLock) -> io::Result<()> {
    let tools = build_tools(&fs::read(path.join(METADATA))?)?;
    let path = path.join(MANIFEST);
    fs::remove_file(&path)?;
    write_file(&path, &manifest(lock, &tools, true)?)
}

pub(super) fn symlink(target: &str, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, path);
    #[cfg(not(unix))]
    {
        let _ = (target, path);
        Err(io::ErrorKind::Unsupported.into())
    }
}

struct Package {
    metadata: Vec<u8>,
    /// A compressed tar archive.
    contents: Vec<u8>,
}

/// Read the outer archive, and check that it has what the lockfile pins.
fn package(tarball: &mut fs::File, lock: &HexLock) -> io::Result<Package> {
    let len = tarball.metadata()?.len();
    let mut members = BTreeMap::new();
    walk_tar(
        tarball,
        len,
        RULES,
        |_| true,
        |member| {
            let name = match &member.extended_name {
                Some(name) => name.clone(),
                None => member.header_name()?.1.to_owned(),
            };
            if member.kind != TarKind::File || members.contains_key(&name) {
                return Err(invalid(format!("has an unexpected entry {name:?}")));
            }
            members.insert(name, (member.offset, member.size));
            Ok(())
        },
    )?;
    let mut read = |name: &str, limit: u64| {
        let (offset, size) = members
            .remove(name)
            .ok_or_else(|| invalid(format!("has no {name}")))?;
        if size > limit {
            return Err(invalid(format!("{name} is too large")));
        }
        tarball.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        tarball.take(size).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let version = read("VERSION", 16)?;
    let checksum = read("CHECKSUM", 64)?;
    let metadata = read("metadata.config", MAX_METADATA)?;
    let contents = read("contents.tar.gz", MAX_TARBALL)?;
    if let Some(name) = members.keys().next() {
        return Err(invalid(format!("has an unexpected entry {name:?}")));
    }
    if version != b"3" {
        return Err(invalid("has an unknown package format"));
    }
    let mut hash = Sha256::new();
    for part in [&version, &metadata, &contents] {
        hash.update(part);
    }
    let digest = hash.finalize();
    if digest[..] != lock.inner[..]
        || !checksum.eq_ignore_ascii_case(hex::encode(digest).as_bytes())
    {
        return Err(invalid("does not match its inner checksum in mix.lock"));
    }
    Ok(Package { metadata, contents })
}

/// At most `limit` files, links and directories of a package by path, parents
/// first.
fn entries(tar: &mut fs::File, len: u64, limit: usize) -> io::Result<BTreeMap<String, Entry>> {
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut names = 0;
    walk_tar(
        tar,
        len,
        RULES,
        |_| true,
        |member| {
            let name = name(&member)?;
            let mut parts = Vec::new();
            for part in name.split('/') {
                match part {
                    "" | "." => {}
                    ".." | ".git" => return Err(invalid(format!("has the path {name:?}"))),
                    part => parts.push(part),
                }
            }
            let entry = match member.kind {
                // Erlang's reader leaves them out.
                TarKind::HardLink => return Ok(()),
                TarKind::Directory => Entry::Directory,
                TarKind::File => Entry::File(member.offset, member.size),
                TarKind::Symlink => {
                    let target = member.link()?;
                    if !contained(target, parts.len()) {
                        return Err(invalid(format!("has the link target {target:?}")));
                    }
                    names += target.len();
                    Entry::Symlink(target.to_owned())
                }
            };
            if parts.is_empty() {
                return match entry {
                    Entry::Directory => Ok(()),
                    _ => Err(invalid(format!("has the path {name:?}"))),
                };
            }
            if parts.len() > MAX_DEPTH {
                return Err(invalid(format!(
                    "has files or directories more than {MAX_DEPTH} deep"
                )));
            }
            let path = parts.join("/");
            // The parents that are new. All parents of a known one are known.
            let mut parents = Vec::new();
            let mut parent = path.as_str();
            while let Some((next, _)) = parent.rsplit_once('/') {
                parent = next;
                match entries.get(parent) {
                    None => parents.push(parent),
                    Some(Entry::Directory) => break,
                    Some(_) => {
                        return Err(invalid(format!("has conflicting entries for {parent:?}")));
                    }
                }
            }
            match (entries.get(&path), &entry) {
                (None, _)
                | (Some(Entry::Directory), Entry::Directory)
                | (Some(Entry::File(..)), Entry::File(..)) => {}
                _ => return Err(invalid(format!("has conflicting entries for {path:?}"))),
            }
            names += path.len() + parents.iter().map(|parent| parent.len()).sum::<usize>();
            if names > MAX_NAMES {
                return Err(invalid("has too long names"));
            }
            if entries.len() + parents.len() >= limit {
                return Err(invalid("exceeds the limit of unpacked files"));
            }
            for parent in parents {
                entries.insert(parent.to_owned(), Entry::Directory);
            }
            entries.insert(path, entry);
            Ok(())
        },
    )?;
    Ok(entries)
}

/// The name from an extension, or the header's with its prefix.
fn name(member: &TarMember) -> io::Result<String> {
    if let Some(name) = &member.extended_name {
        return Ok(name.clone());
    }
    let (prefix, name) = member.header_name()?;
    Ok(match prefix {
        "" => name.to_owned(),
        prefix => format!("{prefix}/{name}"),
    })
}

/// Whether the target of a link at `depth` stays in the package, also if its
/// components are links too: it only goes up at its start.
fn contained(target: &str, depth: usize) -> bool {
    let parts = target.split('/').filter(|part| !matches!(*part, "" | "."));
    let up = parts.clone().take_while(|part| *part == "..").count();
    !target.is_empty()
        && !target.starts_with('/')
        && up < depth
        && parts.skip(up).all(|part| part != "..")
}

/// `term_to_binary({{hex, 2, 0}, #{...}})`, as Hex 2 writes it with Erlang/OTP 26
/// and later. `old` ones write the map sorted by its keys and have another tag
/// for atoms.
fn manifest(lock: &HexLock, tools: &BTreeSet<String>, old: bool) -> io::Result<Vec<u8>> {
    let mut out = vec![131];
    let atom = |out: &mut Vec<u8>, name: &str| {
        let len = u8::try_from(name.len()).map_err(|_| invalid("has a too long build tool"))?;
        if old {
            out.extend([100, 0, len]);
        } else {
            out.extend([119, len]);
        }
        out.extend(name.as_bytes());
        io::Result::Ok(())
    };
    let count = |len: usize| {
        u32::try_from(len)
            .expect("bounded by the metadata")
            .to_be_bytes()
    };
    out.extend([104, 2, 104, 3]);
    atom(&mut out, "hex")?;
    out.extend([97, 2, 97, 0, 116]);
    let inner = hex::encode(lock.inner);
    let mut pairs = vec![
        ("name", Some(lock.package.as_str())),
        ("version", Some(&lock.version)),
        ("repo", Some("hexpm")),
        ("managers", None),
        ("inner_checksum", Some(&inner)),
    ];
    let outer = lock.outer.map(hex::encode);
    pairs.push(("outer_checksum", outer.as_deref()));
    if old {
        pairs.sort_unstable();
    }
    out.extend(count(pairs.len()));
    for (key, value) in pairs {
        atom(&mut out, key)?;
        if let Some(text) = value {
            out.push(109);
            out.extend(count(text.len()));
            out.extend(text.as_bytes());
        } else if key == "managers" {
            if !tools.is_empty() {
                out.push(108);
                out.extend(count(tools.len()));
                for tool in tools {
                    atom(&mut out, tool)?;
                }
            }
            out.push(106);
        } else {
            atom(&mut out, "nil")?;
        }
    }
    Ok(out)
}

/// The `build_tools` of a package's metadata, or what its files suggest.
fn build_tools(metadata: &[u8]) -> io::Result<BTreeSet<String>> {
    let terms = erlang::terms(metadata).ok_or_else(|| invalid("has unreadable metadata"))?;
    let find = |key: &str| {
        let mut terms = terms.iter();
        terms.find_map(|(name, value)| (name == key.as_bytes()).then_some(value))
    };
    let texts = |term: &erlang::Term| {
        let erlang::Term::List(items) = term else {
            return None;
        };
        let text = |item: &erlang::Term| match item {
            erlang::Term::Binary(bytes) => String::from_utf8(bytes.clone()).ok(),
            _ => None,
        };
        items.iter().map(text).collect::<Option<BTreeSet<_>>>()
    };
    if let Some(tools) = find("build_tools") {
        return texts(tools).ok_or_else(|| invalid("has unreadable build_tools"));
    }
    let files = match find("files") {
        None => BTreeSet::new(),
        Some(files) => texts(files).ok_or_else(|| invalid("has unreadable files"))?,
    };
    Ok([
        ("mix.exs", "mix"),
        ("rebar", "rebar"),
        ("rebar.config", "rebar"),
        ("Makefile", "make"),
        ("Makefile.win", "make"),
    ]
    .into_iter()
    .filter(|(file, _)| files.contains(*file))
    .map(|(_, tool)| tool.to_owned())
    .collect())
}

/// The part of Erlang's term syntax that the metadata of packages has.
mod erlang {
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Term {
        Binary(Vec<u8>),
        List(Vec<Term>),
        Tuple(Vec<Term>),
        /// An atom, a number or a map.
        Other,
    }

    const MAX_DEPTH: usize = 64;

    /// The `{<<"key">>, value}.` terms of a file.
    pub(super) fn terms(text: &[u8]) -> Option<Vec<(Vec<u8>, Term)>> {
        let mut reader = Reader { text };
        let mut terms = Vec::new();
        loop {
            reader.space();
            if reader.text.is_empty() {
                return Some(terms);
            }
            let Term::Tuple(pair) = reader.term(0)? else {
                return None;
            };
            let Ok([Term::Binary(key), value]) = <[Term; 2]>::try_from(pair) else {
                return None;
            };
            reader.eat(b".")?;
            terms.push((key, value));
        }
    }

    struct Reader<'a> {
        text: &'a [u8],
    }

    impl Reader<'_> {
        fn space(&mut self) {
            loop {
                self.text = self.text.trim_ascii_start();
                if !self.text.starts_with(b"%") {
                    return;
                }
                let end = self.text.iter().position(|&b| b == b'\n');
                self.text = &self.text[end.unwrap_or(self.text.len())..];
            }
        }

        /// The next token must be `token`.
        fn eat(&mut self, token: &[u8]) -> Option<()> {
            self.space();
            self.text = self.text.strip_prefix(token)?;
            Some(())
        }

        fn term(&mut self, depth: usize) -> Option<Term> {
            if depth > MAX_DEPTH {
                return None;
            }
            self.space();
            if self.eat(b"<<").is_some() {
                return self.binary().map(Term::Binary);
            }
            if self.eat(b"#").is_some() {
                return self.map(depth);
            }
            match self.text.first()? {
                b'[' => self.items(b"]", depth).map(Term::List),
                b'{' => self.items(b"}", depth).map(Term::Tuple),
                b'a'..=b'z' | b'0'..=b'9' | b'-' => {
                    let used = |b: &u8| b.is_ascii_alphanumeric() || b"_@-".contains(b);
                    let end = self.text.iter().position(|b| !used(b));
                    self.text = &self.text[end.unwrap_or(self.text.len())..];
                    Some(Term::Other)
                }
                _ => None,
            }
        }

        /// The rest of a map, `{key => value, ...}`. Only the requirements of
        /// packages are one, which `mix.lock` has too, so nothing needs it.
        fn map(&mut self, depth: usize) -> Option<Term> {
            self.eat(b"{")?;
            if self.eat(b"}").is_some() {
                return Some(Term::Other);
            }
            loop {
                self.term(depth + 1)?;
                self.eat(b"=>")?;
                self.term(depth + 1)?;
                if self.eat(b"}").is_some() {
                    return Some(Term::Other);
                }
                self.eat(b",")?;
            }
        }

        fn items(&mut self, close: &[u8], depth: usize) -> Option<Vec<Term>> {
            self.text = &self.text[1..];
            let mut items = Vec::new();
            if self.eat(close).is_some() {
                return Some(items);
            }
            loop {
                items.push(self.term(depth + 1)?);
                if self.eat(close).is_some() {
                    return Some(items);
                }
                self.eat(b",")?;
            }
        }

        /// The rest of a binary: strings and bytes. A long string may be split
        /// into several without a comma.
        fn binary(&mut self) -> Option<Vec<u8>> {
            let mut bytes = Vec::new();
            if self.eat(b">>").is_some() {
                return Some(bytes);
            }
            loop {
                self.space();
                if self.text.starts_with(b"\"") {
                    while self.eat(b"\"").is_some() {
                        self.string(&mut bytes)?;
                    }
                } else {
                    let digits = self.text.iter().take_while(|b| b.is_ascii_digit());
                    let (number, rest) = self.text.split_at(digits.count());
                    bytes.push(std::str::from_utf8(number).ok()?.parse().ok()?);
                    self.text = rest;
                }
                if self.eat(b">>").is_some() {
                    return Some(bytes);
                }
                self.eat(b",")?;
            }
        }

        /// The rest of a string, whose characters are bytes unless it is marked
        /// as UTF-8.
        fn string(&mut self, bytes: &mut Vec<u8>) -> Option<()> {
            loop {
                let (&byte, rest) = self.text.split_first()?;
                self.text = rest;
                match byte {
                    b'"' => break,
                    b'\\' => {
                        let (&byte, rest) = self.text.split_first()?;
                        self.text = rest;
                        bytes.push(match byte {
                            b'n' => b'\n',
                            b't' => b'\t',
                            b'r' => b'\r',
                            b's' => b' ',
                            // Only descriptions have others, which do not count.
                            byte => byte,
                        });
                    }
                    byte => bytes.push(byte),
                }
            }
            if self.text.starts_with(b"/utf8") {
                self.text = &self.text[5..];
            }
            Some(())
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::tar::tests::{Raw, archive, pax};
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    pub(in super::super) const TOOLS: &str = "{<<\"build_tools\">>,[<<\"mix\">>]}.\n";

    /// A package's archive and its entry in the lockfile.
    pub(in super::super) fn tarball(
        name: &str,
        metadata: &str,
        members: &[Raw<'_>],
    ) -> (Vec<u8>, HexLock) {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&archive(members)).unwrap();
        let contents = gzip.finish().unwrap();
        let parts = [b"3", metadata.as_bytes(), &contents].concat();
        let inner: [u8; 32] = Sha256::digest(parts).into();
        let checksum = hex::encode_upper(inner);
        fn member<'a>(name: &'a str, bytes: &'a [u8]) -> Raw<'a> {
            (name.as_bytes(), b"", b"", b'0', bytes)
        }
        let tar = archive(&[
            member("VERSION", b"3"),
            member("CHECKSUM", checksum.as_bytes()),
            member("metadata.config", metadata.as_bytes()),
            member("contents.tar.gz", &contents),
        ]);
        let lock = HexLock {
            package: name.into(),
            version: "1.0.0".into(),
            inner,
            outer: Some(Sha256::digest(&tar).into()),
            managed: true,
            deps: Vec::new(),
        };
        (tar, lock)
    }

    fn unpacked(members: &[Raw<'_>]) -> io::Result<tempfile::TempDir> {
        let (tar, lock) = tarball("a", TOOLS, members);
        run(&tar, &lock)
    }

    fn run(tar: &[u8], lock: &HexLock) -> io::Result<tempfile::TempDir> {
        run_within(tar, lock, 1000, 100)
    }

    fn run_within(
        tar: &[u8],
        lock: &HexLock,
        bytes: u64,
        entries: usize,
    ) -> io::Result<tempfile::TempDir> {
        let directory = tempfile::tempdir()?;
        let path = |name: &str| directory.path().join(name);
        fs::write(path("tar"), tar)?;
        let mut budget = Budget {
            bytes,
            entries,
            archives: MAX_CONTENTS,
        };
        unpack(
            &path("tar"),
            lock,
            &path("scratch"),
            &path("out"),
            &mut budget,
        )?;
        Ok(directory)
    }

    fn file<'a>(name: &'a str, contents: &'a [u8]) -> Raw<'a> {
        (name.as_bytes(), b"0000755", b"", b'0', contents)
    }

    #[test]
    fn unpacks_like_hex() {
        let long = "d/".repeat(60) + "file";
        let long_name = pax("path", &long);
        let directory = unpacked(&[
            file("mix.exs", b"old"),
            file("./mix.exs", b"new"),
            (b"lib/", b"", b"", b'5', b""),
            file("lib/a.ex", b"a"),
            file(".hex", b"replaced"),
            (b"hard", b"", b"mix.exs", b'1', b""),
            (b"lib/link", b"", b"../mix.exs", b'2', b""),
            (b"x", b"", b"", b'x', &long_name),
            file("short", b"long"),
        ])
        .unwrap();
        let out = directory.path().join("out");
        let read = |name: &str| fs::read(out.join(name)).unwrap();
        assert_eq!(read("mix.exs"), b"new");
        assert_eq!(read("lib/a.ex"), b"a");
        assert_eq!(read(&long), b"long");
        assert_eq!(read(METADATA), TOOLS.as_bytes());
        assert!(!out.join("hard").exists() && !out.join("short").exists());
        assert_eq!(
            fs::read_link(out.join("lib/link")).unwrap(),
            Path::new("../mix.exs")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(out.join("mix.exs")).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o444);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn everything_that_is_written_counts() {
        let (tar, lock) = tarball("a", TOOLS, &[file("lib/a.ex", b"a")]);
        let tools = build_tools(TOOLS.as_bytes()).unwrap();
        let manifest = |old| manifest(&lock, &tools, old).unwrap().len();
        let bytes = 1 + TOOLS.len() + manifest(false).max(manifest(true));
        let bytes = bytes as u64;
        // lib, lib/a.ex, and four of Mix and Hex.
        assert!(run_within(&tar, &lock, bytes, 6).is_ok());
        assert!(run_within(&tar, &lock, bytes - 1, 6).is_err());
        assert!(run_within(&tar, &lock, bytes, 5).is_err());
    }

    #[test]
    fn unsafe_or_ambiguous_contents_are_refused() {
        let link = |target: &'static [u8]| -> Raw<'static> { (b"l", b"", target, b'2', b"") };
        for members in [
            vec![file("../a", b"")],
            vec![file(".git/HEAD", b"")],
            vec![link(b"/etc")],
            vec![link(b"..")],
            vec![link(b"a/../..")],
            vec![link(b"b"), file("l", b"")],
            vec![link(b"b"), file("l/a", b"")],
            vec![file("a", b""), file("a/b", b"")],
            vec![file("a/b", b""), file("a", b"")],
            vec![(&b"p"[..], &b""[..], &b""[..], b'6', &b""[..])],
            vec![file("large", &[0; 1001])],
            vec![(b".hex", b"", b"a", b'2', b"")],
        ] {
            let error = unpacked(&members).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        }
    }

    fn listed(members: &[Raw<'_>], limit: usize) -> io::Result<Vec<String>> {
        let tar = archive(members);
        let mut file = tempfile::tempfile()?;
        file.write_all(&tar)?;
        Ok(entries(&mut file, tar.len() as u64, limit)?
            .into_keys()
            .collect())
    }

    #[test]
    fn parents_are_added_once() {
        let members = [
            file("a/b/c", b""),
            file("a/b/d", b""),
            (b"a/e/", b"", b"", b'5', b""),
            file("a/e/f/g", b""),
            file("a/b/c", b""),
        ];
        let expected = ["a", "a/b", "a/b/c", "a/b/d", "a/e", "a/e/f", "a/e/f/g"];
        assert_eq!(listed(&members, 100).unwrap(), expected);
        for (last, path) in [("a/b/c/d/e", "a/b/c"), ("a/b", "a/b"), ("a", "a")] {
            let members = [file("a/b/c", b""), file(last, b"")];
            let error = listed(&members, 100).unwrap_err().to_string();
            assert_eq!(error, format!("has conflicting entries for {path:?}"));
        }
    }

    #[test]
    fn entries_and_link_targets_count_before_they_are_kept() {
        let name = pax("path", &vec!["d"; 100].join("/"));
        let members = [
            (&b"x"[..], &b""[..], &b""[..], b'x', &name[..]),
            file("f", b""),
            // Never reached.
            file("..", b""),
        ];
        let error = listed(&members, 99).unwrap_err().to_string();
        assert_eq!(error, "exceeds the limit of unpacked files");

        let target = pax("linkpath", &"a/".repeat(MAX_NAMES / 8));
        let names: Vec<_> = (0..5).map(|n| n.to_string()).collect();
        let links = |count: usize| {
            let members: Vec<Raw<'_>> = names[..count]
                .iter()
                .flat_map(|name| {
                    [
                        (&b"x"[..], &b""[..], &b""[..], b'x', &target[..]),
                        (name.as_bytes(), b"", b"", b'2', b""),
                    ]
                })
                .collect();
            listed(&members, 100)
        };
        assert_eq!(links(3).unwrap().len(), 3);
        assert_eq!(links(4).unwrap_err().to_string(), "has too long names");
    }

    /// Also what is left out of the output.
    #[test]
    fn all_contents_of_archives_count() {
        let hard = (&b"h"[..], &b""[..], &b"x"[..], b'1', &[0; 10_000][..]);
        let (tar, lock) = tarball("a", TOOLS, &[hard]);
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        fs::write(path("tar"), tar).unwrap();
        let mut budget = Budget {
            bytes: 1000,
            entries: 100,
            archives: 30_000,
        };
        let mut unpack = |out: &str| {
            let out = path(out);
            unpack(&path("tar"), &lock, &path("scratch"), &out, &mut budget)
        };
        unpack("one").unwrap();
        unpack("two").unwrap();
        let error = unpack("three").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
        assert!(!path("three").exists());
    }

    #[test]
    fn deep_paths_are_refused() {
        let entries = |depth: usize| {
            let path = vec!["d"; depth].join("/");
            let name = pax("path", &path);
            let members = [
                (&b"x"[..], &b""[..], &b""[..], b'x', &name[..]),
                file("f", b""),
            ];
            let tar = archive(&members);
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&tar).unwrap();
            super::entries(&mut file, tar.len() as u64, 1000).map(|entries| entries.len())
        };
        assert_eq!(entries(MAX_DEPTH).unwrap(), MAX_DEPTH);
        let error = entries(MAX_DEPTH + 1).unwrap_err().to_string();
        assert!(error.contains("more than 256 deep"), "{error}");
    }

    #[test]
    fn a_package_must_match_both_checksums() {
        let lock = || tarball("a", TOOLS, &[file("a", b"a")]).1;
        let (tar, _) = tarball("a", TOOLS, &[file("a", b"a")]);
        let without = HexLock {
            outer: None,
            ..lock()
        };
        run(&tar, &without).unwrap();
        let inner = HexLock {
            inner: [0; 32],
            ..lock()
        };
        let outer = HexLock {
            outer: Some([0; 32]),
            ..lock()
        };
        for (lock, reason) in [(inner, "inner checksum"), (outer, "its checksum")] {
            let error = run(&tar, &lock).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn manifests() {
        let (_, lock) = tarball("ab", TOOLS, &[]);
        let tools = ["mix".to_owned(), "make".to_owned()].into();
        let mut expected = b"\x83h\x02h\x03w\x03hexa\x02a\x00t\0\0\0\x06\
            w\x04namem\0\0\0\x02abw\x07versionm\0\0\0\x051.0.0w\x04repom\0\0\0\x05hexpm\
            w\x08managersl\0\0\0\x02w\x04makew\x03mixjw\x0einner_checksumm\0\0\0\x40"
            .to_vec();
        expected.extend(hex::encode(lock.inner).as_bytes());
        expected.extend(b"w\x0eouter_checksumm\0\0\0\x40");
        expected.extend(hex::encode(lock.outer.unwrap()).as_bytes());
        assert_eq!(manifest(&lock, &tools, false).unwrap(), expected);
        let none = manifest(&lock, &BTreeSet::new(), false).unwrap();
        assert!(none.windows(11).any(|bytes| bytes == b"\x08managersjw"));

        let mut expected = b"\x83h\x02h\x03d\0\x03hexa\x02a\x00t\0\0\0\x06\
            d\0\x0einner_checksumm\0\0\0\x40"
            .to_vec();
        expected.extend(hex::encode(lock.inner).as_bytes());
        expected.extend(
            b"d\0\x08managersl\0\0\0\x02d\0\x04maked\0\x03mixj\
            d\0\x04namem\0\0\0\x02abd\0\x0eouter_checksumm\0\0\0\x40",
        );
        expected.extend(hex::encode(lock.outer.unwrap()).as_bytes());
        expected.extend(b"d\0\x04repom\0\0\0\x05hexpmd\0\x07versionm\0\0\0\x051.0.0");
        assert_eq!(manifest(&lock, &tools, true).unwrap(), expected);
    }

    #[test]
    fn maps_have_the_same_depth_limit_as_lists() {
        for (open, close) in [("#{a => ", "}"), ("#{", " => 1}"), ("[", "]")] {
            let tools = |depth: usize| {
                let (open, close) = (open.repeat(depth), close.repeat(depth));
                build_tools(format!("{{<<\"r\">>,{open}1{close}}}.").as_bytes())
            };
            // The pair around them is the first level.
            assert!(tools(63).is_ok());
            assert!(tools(64).is_err());
        }
    }

    #[test]
    fn build_tools_of_metadata() {
        for (text, expected) in [
            (TOOLS, Some(vec!["mix"])),
            (
                "% x\n{<<\"app\">>,<<\"a\\\"}.\"/utf8>>}.{<<\"build_tools\">>,\n [<<\"rebar3\">>,<<\"make\">>,<<\"make\">>]}.",
                Some(vec!["make", "rebar3"]),
            ),
            ("{<<\"build_tools\">>,[]}.", Some(vec![])),
            (
                "{<<\"files\">>,[<<\"rebar.config\">>,<<\"lib/mix.exs\">>,<<\"Makefile\">>]}.",
                Some(vec!["make", "rebar"]),
            ),
            (
                "{<<\"r\">>,[{<<>>,true,-1}]}.{<<\"r\">>,[[{<<\"n\">>,<<\"x\">>}]]}.",
                Some(vec![]),
            ),
            (
                "{<<\"d\">>,<<73, 206,\n 180>>}.{<<98,\"uild_\"\n \"tools\">>,[<<\"mi\" \"x\">>,<<>>]}.",
                Some(vec!["", "mix"]),
            ),
            // Requirements as older versions of Rebar's plugin wrote them.
            (
                "{<<\"requirements\">>,#{}}.{<<\"build_tools\">>,[<<\"rebar3\">>]}.",
                Some(vec!["rebar3"]),
            ),
            (
                "{<<\"requirements\">>,\n #{<<\"a\">> => #{<<\"app\">> => <<\"a\">>,<<\"optional\">>=>false},\n\
                 % x\n <<\"b\">> => # { }}}.{<<\"files\">>,[<<\"rebar.config\">>]}.",
                Some(vec!["rebar"]),
            ),
            ("{<<\"build_tools\">>,#{}}.", None),
            ("{<<\"files\">>,#{<<\"mix.exs\">> => 1}}.", None),
            ("{<<\"r\">>,#{a}}.", None),
            ("{<<\"r\">>,#{a => 1,}}.", None),
            ("{<<\"r\">>,#{a := 1}}.", None),
            ("{<<\"r\">>,#{a => 1}.", None),
            ("{<<\"r\">>,#[]}.", None),
            ("{<<\"build_tools\">>,[<<256>>]}.", None),
            ("{<<\"build_tools\">>,[<<1,>>]}.", None),
            ("{<<\"build_tools\">>,x}.", None),
            ("{<<\"build_tools\">>,[]}", None),
            ("[[", None),
        ] {
            let tools = build_tools(text.as_bytes()).ok();
            let expected = expected.map(|tools| tools.into_iter().map(String::from).collect());
            assert_eq!(tools, expected, "{text}");
        }
    }
}
