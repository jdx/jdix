//! `exportReferencesGraph`: the closures of chosen inputs, written to the
//! build directory. Every reference comes from the verified objects a build
//! mounts. The format was observed with released Nix 2.36.0.

use super::store::{LocalObject, check_nar_hash, nix32_digits, store_name};
use super::{STORE, check_name};
use crate::BuildError;
use crate::output::{NarSink, nar_string, nar_walk};
use BuildError::{Invalid, Unsupported};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::{self, FixedOutput};
use md5::Md5;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};

/// The attribute, in both forms.
pub(super) const ATTRIBUTE: &str = "exportReferencesGraph";
/// Graphs of one derivation.
const MAX_GRAPHS: usize = 256;
/// Objects in one graph. A complete NixOS system has a few thousand.
const MAX_OBJECTS: usize = 10_000;
/// Text of all the graphs of one derivation.
const MAX_BYTES: usize = 64 << 20;

/// Graph names and the base names of the objects each one starts from.
pub(super) type Graphs = BTreeMap<String, BTreeSet<String>>;

/// The graphs of an ordinary derivation: pairs of a file name and a path.
/// As in Nix, a repeated name keeps the last path.
pub(super) fn parse(value: &str) -> Result<Graphs, BuildError> {
    let words: Vec<&str> = value
        .split([' ', '\t', '\n', '\r'])
        .filter(|word| !word.is_empty())
        .collect();
    let (pairs, rest) = words.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(Invalid(format!(
            "odd number of words in {ATTRIBUTE}: {value:?}"
        )));
    }
    let mut graphs = Graphs::new();
    for [name, path] in pairs {
        if !file_name(name) {
            return Err(Invalid(format!("file name {name:?} in {ATTRIBUTE}")));
        }
        graphs.insert((*name).into(), BTreeSet::from([object(path)?.into()]));
    }
    check_count(&graphs)?;
    Ok(graphs)
}

/// The names Nix accepts. None of them is a file jdix writes to a build
/// directory itself, since those start with a dot.
fn file_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= 255
        && bytes
            .first()
            .is_some_and(|b| *b == b'_' || b.is_ascii_alphabetic())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
}

/// The graphs of a derivation with structured attributes: a set of paths or
/// nested lists of paths. Nix ignores the attribute when it is not a set.
pub(super) fn parse_structured(attrs: &Map<String, Value>) -> Result<Graphs, BuildError> {
    let mut graphs = Graphs::new();
    let Some(Value::Object(map)) = attrs.get(ATTRIBUTE) else {
        return Ok(graphs);
    };
    for (name, value) in map {
        // A graph replaces the attribute of its name. Do not guess whether
        // Nix checks the outputs before or after that.
        if name == "outputChecks" && attrs.contains_key(name) {
            return Err(Unsupported(format!("{ATTRIBUTE} named {name}")));
        }
        let mut objects = BTreeSet::new();
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            match value {
                Value::String(path) => {
                    objects.insert(object(path)?.to_owned());
                }
                Value::Array(items) => pending.extend(items),
                _ => {
                    return Err(Invalid(format!(
                        "{ATTRIBUTE}.{name} is not a path or a list of paths"
                    )));
                }
            }
        }
        graphs.insert(name.clone(), objects);
    }
    check_count(&graphs)?;
    Ok(graphs)
}

fn check_count(graphs: &Graphs) -> Result<(), BuildError> {
    if graphs.len() > MAX_GRAPHS {
        return Err(Unsupported(format!(
            "{ATTRIBUTE} with more than {MAX_GRAPHS} graphs"
        )));
    }
    Ok(())
}

/// The object a path names or is below. Like Nix, look only at the first
/// component below the store directory.
fn object(path: &str) -> Result<&str, BuildError> {
    let name = path
        .strip_prefix(STORE)
        .and_then(|rest| rest.split('/').next())
        .filter(|name| check_name(name).is_ok())
        .ok_or_else(|| Invalid(format!("{ATTRIBUTE} of {path}, which is not in the store")))?;
    check_recipe(name)?;
    Ok(name)
}

/// Nix also exports the outputs of a recipe, which need not be mounted.
fn check_recipe(name: &str) -> Result<(), BuildError> {
    if name.ends_with(".drv") {
        return Err(Unsupported(format!(
            "{ATTRIBUTE} of the derivation {STORE}{name}"
        )));
    }
    Ok(())
}

/// Require every graph to start inside the closure of the derivation's own
/// inputs, `roots`, and to stay within the limits. `closure` can also hold
/// objects mounted for the sandbox, which are not inputs.
pub(super) fn check<'a>(
    graphs: &Graphs,
    closure: &'a BTreeMap<String, LocalObject>,
    roots: impl IntoIterator<Item = &'a str>,
) -> Result<(), BuildError> {
    if graphs.is_empty() {
        return Ok(());
    }
    let inputs = reachable(closure, roots)?;
    let mut bytes = 0;
    for (name, objects) in graphs {
        if let Some(object) = objects.iter().find(|o| !inputs.contains_key(o.as_str())) {
            return Err(Invalid(format!(
                "{ATTRIBUTE} of {STORE}{object}, which is not in the input closure"
            )));
        }
        let exported = reachable(closure, objects.iter().map(String::as_str))?;
        if exported.len() > MAX_OBJECTS {
            return Err(Unsupported(format!(
                "{ATTRIBUTE}.{name} with more than {MAX_OBJECTS} objects"
            )));
        }
        for (name, object) in exported {
            check_recipe(name)?;
            // The JSON form adds quotes, hashes and sizes.
            bytes += 512 + object.store_path.len();
            bytes += object.references.iter().map(|r| r.len() + 3).sum::<usize>();
        }
        if bytes > MAX_BYTES {
            return Err(Unsupported(format!(
                "{ATTRIBUTE} with more than {MAX_BYTES} bytes"
            )));
        }
    }
    Ok(())
}

/// The objects reachable from `roots`, by base name.
fn reachable<'a>(
    closure: &'a BTreeMap<String, LocalObject>,
    roots: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<&'a str, &'a LocalObject>, BuildError> {
    let mut pending: Vec<&str> = roots.into_iter().collect();
    let mut found = BTreeMap::new();
    while let Some(name) = pending.pop() {
        if found.contains_key(name) {
            continue;
        }
        let object = closure
            .get(name)
            .ok_or_else(|| Invalid(format!("missing closure object {STORE}{name}")))?;
        found.insert(name, object);
        for reference in &object.references {
            pending.push(store_name(reference)?);
        }
    }
    Ok(found)
}

/// The files of an ordinary derivation: each object's path, an empty line
/// for the deriver, the number of references and the references. Objects
/// and references are sorted, and a self-reference is listed.
pub(super) fn files(
    graphs: &Graphs,
    closure: &BTreeMap<String, LocalObject>,
) -> Result<Vec<(String, String)>, BuildError> {
    graphs
        .iter()
        .map(|(name, objects)| {
            let mut text = String::new();
            for object in reachable(closure, objects.iter().map(String::as_str))?.values() {
                text += &format!("{}\n\n{}\n", object.store_path, object.references.len());
                for reference in &object.references {
                    text += reference;
                    text.push('\n');
                }
            }
            Ok((name.clone(), text))
        })
        .collect()
}

/// The value of each graph of a derivation with structured attributes. Each
/// exported object is read once, whatever the number of graphs. Its NAR must
/// have the hash jdix verified before. `input_addressed` holds the base names
/// of outputs that are known to have no content address.
pub(super) fn values(
    graphs: &Graphs,
    closure: &BTreeMap<String, LocalObject>,
    input_addressed: &BTreeSet<String>,
) -> Result<Map<String, Value>, BuildError> {
    let mut facts = BTreeMap::new();
    for objects in graphs.values() {
        for (name, object) in reachable(closure, objects.iter().map(String::as_str))? {
            if !facts.contains_key(name) {
                facts.insert(name, Facts::read(object, input_addressed.contains(name))?);
            }
        }
    }
    let closure_sizes = closure_sizes(closure, &facts)?;
    let mut entries = BTreeMap::new();
    for (&name, fact) in &facts {
        let object = &closure[name];
        let mut entry = json!({
            "closureSize": closure_sizes[name],
            "narHash": object.nar_hash,
            "narSize": fact.size,
            "path": object.store_path,
            "references": object.references,
            "valid": true,
        });
        if let Some(address) = &fact.address {
            entry["ca"] = address.as_str().into();
        }
        entries.insert(name, entry);
    }
    graphs
        .iter()
        .map(|(name, objects)| {
            let exported = reachable(closure, objects.iter().map(String::as_str))?;
            let list = exported.keys().map(|name| entries[name].clone()).collect();
            Ok((name.clone(), Value::Array(list)))
        })
        .collect()
}

/// The NAR sizes of each object and everything it references, summed.
fn closure_sizes<'a>(
    closure: &BTreeMap<String, LocalObject>,
    facts: &BTreeMap<&'a str, Facts>,
) -> Result<BTreeMap<&'a str, u64>, BuildError> {
    // Number the objects, since a large graph visits most of them again
    // for each of them.
    let numbers: BTreeMap<&str, usize> = facts.keys().copied().zip(0..).collect();
    let sizes: Vec<u64> = facts.values().map(|fact| fact.size).collect();
    let mut edges = Vec::with_capacity(facts.len());
    for name in facts.keys() {
        let references = closure[*name].references.iter();
        edges.push(
            references
                .map(|reference| Ok(numbers[store_name(reference)?]))
                .collect::<Result<Vec<_>, BuildError>>()?,
        );
    }
    let mut sums = BTreeMap::new();
    let mut seen_from = vec![usize::MAX; sizes.len()];
    for (&name, &start) in &numbers {
        let mut sum = 0u64;
        let mut pending = vec![start];
        seen_from[start] = start;
        while let Some(number) = pending.pop() {
            sum = sum
                .checked_add(sizes[number])
                .ok_or_else(|| Invalid(format!("closure size of {STORE}{name}")))?;
            for &next in &edges[number] {
                if seen_from[next] != start {
                    seen_from[next] = start;
                    pending.push(next);
                }
            }
        }
        sums.insert(name, sum);
    }
    Ok(sums)
}

/// What Nix's database holds about an object besides its hash and references.
#[derive(Debug, PartialEq)]
struct Facts {
    size: u64,
    address: Option<String>,
}

impl Facts {
    fn read(object: &LocalObject, input_addressed: bool) -> Result<Self, BuildError> {
        let path = object.store_path.as_str();
        let name = &store_name(path)?[33..];
        let bad_hash = || Invalid(format!("invalid NAR hash for {path}"));
        let nar_sha256 = decode_nix32(&object.nar_hash).ok_or_else(bad_hash)?;
        let refers_to_itself = object.references.contains(path);
        let references: Vec<&str> = object.references.iter().map(String::as_str).collect();
        let same = |computed: Result<String, jdix_store::Error>| computed.is_ok_and(|p| p == path);
        let nar_addressed = !refers_to_itself && same(identity::nar(name, nar_sha256, &references));
        let undecided = !input_addressed && !nar_addressed;

        let meta = object.path.symlink_metadata()?;
        let mut sums = Reader {
            stored: Sums::new(undecided && references.is_empty()),
            upstream: None,
            file: (undecided && !refers_to_itself && meta.is_file()).then(Digests::default),
        };
        nar_walk(&object.path, &mut sums)?;
        let file = sums.file;
        let nar = [Some(sums.stored), sums.upstream]
            .into_iter()
            .flatten()
            .find(|sums| sums.sha256.clone().finalize()[..] == nar_sha256)
            .ok_or_else(|| {
                Invalid(format!(
                    "{ATTRIBUTE}: the stored copy of {path} does not have its NAR hash"
                ))
            })?;
        let size = nar.size;
        if input_addressed {
            return Ok(Self {
                size,
                address: None,
            });
        }
        if nar_addressed {
            let address = Some(format!("fixed:r:{}", object.nar_hash));
            return Ok(Self { size, address });
        }
        if let Some(digests) = file {
            let sha256: [u8; 32] = digests.sha256.clone().finalize().into();
            if same(identity::text_digest(name, sha256, &references)) {
                let address = Some(format!("text:sha256:{}", nix32_digits(&sha256)));
                return Ok(Self { size, address });
            }
            if references.is_empty() {
                let fixed = [
                    ("sha256", FixedHash::Flat(sha256)),
                    (
                        "sha512",
                        FixedHash::FlatSha512(digests.sha512.finalize().into()),
                    ),
                    ("sha1", FixedHash::FlatSha1(digests.sha1.finalize().into())),
                    ("md5", FixedHash::FlatMd5(digests.md5.finalize().into())),
                ];
                if let Some(address) = fixed_address(path, name, fixed)? {
                    return Ok(Self {
                        size,
                        address: Some(address),
                    });
                }
            }
        }
        if let Some(digests) = nar.others {
            let fixed = [
                (
                    "r:sha512",
                    FixedHash::NarSha512(digests.sha512.finalize().into()),
                ),
                ("r:sha1", FixedHash::NarSha1(digests.sha1.finalize().into())),
                ("r:md5", FixedHash::NarMd5(digests.md5.finalize().into())),
            ];
            if let Some(address) = fixed_address(path, name, fixed)? {
                return Ok(Self {
                    size,
                    address: Some(address),
                });
            }
        }
        // It may be addressed in a way jdix cannot check, such as a NAR that
        // refers to itself or a Git tree. Nix would then write `ca`.
        Err(Unsupported(format!(
            "{ATTRIBUTE} of {path}: cannot tell whether the path is content-addressed"
        )))
    }
}

/// The content address among `hashes` that gives `path`, as Nix spells it.
fn fixed_address<const N: usize>(
    path: &str,
    name: &str,
    hashes: [(&str, FixedHash); N],
) -> Result<Option<String>, BuildError> {
    for (method, hash) in hashes {
        let digits = match &hash {
            FixedHash::Flat(h) | FixedHash::Nar(h) => nix32_digits(h),
            FixedHash::FlatSha512(h) | FixedHash::NarSha512(h) => nix32_digits(h),
            FixedHash::FlatSha1(h) | FixedHash::NarSha1(h) => nix32_digits(h),
            FixedHash::FlatMd5(h) | FixedHash::NarMd5(h) => nix32_digits(h),
        };
        let output = FixedOutput::from_hash(name, hash)
            .map_err(|e| Invalid(format!("{ATTRIBUTE} of {path}: {e}")))?;
        if output.path == path {
            return Ok(Some(format!("fixed:{method}:{digits}")));
        }
    }
    Ok(None)
}

/// The digest of a `sha256:<base32>` hash.
pub(crate) fn decode_nix32(hash: &str) -> Option<[u8; 32]> {
    if !check_nar_hash(hash) {
        return None;
    }
    let mut digest = [0u8; 32];
    for (index, digit) in hash["sha256:".len()..].bytes().rev().enumerate() {
        let value = b"0123456789abcdfghijklmnpqrsvwxyz"
            .iter()
            .position(|b| *b == digit)? as u16;
        let bit = index * 5;
        let [low, high] = (value << (bit % 8)).to_le_bytes();
        digest[bit / 8] |= low;
        match digest.get_mut(bit / 8 + 1) {
            Some(byte) => *byte |= high,
            None if high != 0 => return None,
            None => (),
        }
    }
    Some(digest)
}

/// Digests that content addresses can use, besides the NAR's SHA-256.
#[derive(Clone, Default)]
struct Digests {
    sha256: Sha256,
    sha512: Sha512,
    sha1: Sha1,
    md5: Md5,
}

impl Digests {
    fn update(&mut self, bytes: &[u8]) {
        self.sha256.update(bytes);
        self.sha512.update(bytes);
        self.sha1.update(bytes);
        self.md5.update(bytes);
    }
}

/// The size and digests of one NAR.
#[derive(Clone)]
struct Sums {
    size: u64,
    sha256: Sha256,
    others: Option<Digests>,
}

impl Sums {
    fn new(others: bool) -> Self {
        Self {
            size: 0,
            sha256: Sha256::new(),
            others: others.then(Digests::default),
        }
    }
}

impl Write for Sums {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.size += bytes.len() as u64;
        self.sha256.update(bytes);
        if let Some(others) = &mut self.others {
            others.update(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads an object once under both spellings its links can have. A private
/// store writes links to other objects in a relative form, while local
/// outputs, fetched sources and the system store keep the NAR's own targets.
/// The verified hash tells which one applies.
struct Reader {
    /// The NAR with the links as stored.
    stored: Sums,
    /// The NAR with the original links, from the first one that differs.
    upstream: Option<Sums>,
    /// Digests of the contents when the object is a regular file.
    file: Option<Digests>,
}

impl Write for Reader {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(upstream) = &mut self.upstream {
            upstream.write_all(bytes)?;
        }
        self.stored.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl NarSink for Reader {
    fn link(&mut self, target: &[u8], depth: usize) -> io::Result<()> {
        let original = original_link(target, depth);
        if original.is_some() && self.upstream.is_none() {
            self.upstream = Some(self.stored.clone());
        }
        if let Some(upstream) = &mut self.upstream {
            nar_string(upstream, original.as_deref().unwrap_or(target))?;
        }
        nar_string(&mut self.stored, target)
    }

    fn contents(&mut self, file: &mut File) -> io::Result<u64> {
        let mut buffer = vec![0; 64 << 10];
        let mut copied = 0;
        loop {
            let read = match file.read(&mut buffer) {
                Ok(0) => return Ok(copied),
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if let Some(digests) = &mut self.file {
                digests.update(&buffer[..read]);
            }
            self.write_all(&buffer[..read])?;
            copied += read as u64;
        }
    }
}

/// The NAR's target of a link that a private store spells differently. See
/// the README of jdix-store for the stored forms.
fn original_link(target: &[u8], depth: usize) -> Option<Vec<u8>> {
    // Absolute links into the store climb exactly to it, and an object that
    // is itself a link has only the name left.
    let mut rest = target;
    for _ in 0..depth {
        match rest.strip_prefix(b"../") {
            Some(next) => rest = next,
            None => return sibling(target, depth),
        }
    }
    let name = rest.split(|b| *b == b'/').next()?;
    check_name(std::str::from_utf8(name).ok()?).ok()?;
    Some([STORE.as_bytes(), rest].concat())
}

/// A relative link to another object, which the store marks with `./`.
fn sibling(target: &[u8], depth: usize) -> Option<Vec<u8>> {
    let signed = target.strip_prefix(b"./")?;
    if signed.starts_with(b"/") {
        return None;
    }
    let parents = signed
        .split(|b| *b == b'/')
        .filter(|part| !matches!(*part, b"" | b"."))
        .take_while(|part| *part == b"..")
        .count();
    (depth > 0 && parents == depth).then(|| signed.to_vec())
}

#[cfg(test)]
#[path = "references/tests.rs"]
mod tests;
