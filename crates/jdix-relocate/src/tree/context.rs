//! The file databases of ConTeXt, which nixpkgs' TeX Live environments write
//! with `mtxrun --generate` for each Lua engine they have:
//!
//! `share/texmf-var/<engine>-cache/context/<configuration>/trees/<tree>.lua`
//!
//! Established from the caches of nixpkgs 22.11 to 26.05 and runs of the
//! programs. Both names are the MD5 of a path in ASCII lower case: that of
//! the `texmfcnf.lua` in use, and that of the TeX tree listed, which the file
//! has as its `root`. So a relocated cache needs the names for the relocated
//! paths. Without them ConTeXt finds none of its own files and stops.
//!
//! Next to each file is the same table compiled by that engine: `.luc`,
//! `.lub` or `.lud`. ConTeXt reads the Lua text where that file is missing,
//! so the copy leaves it out. Its format differs between the engines and
//! their releases, and one with the original paths would be used as it is.

use super::{Object, input_limit, read_file};
use crate::{
    paths::{self, Paths},
    unsupported,
};
use md5::{Digest as _, Md5};
use memchr::memmem;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Each engine's cache, and the extension and the first bytes of the tables
/// it compiled.
const ENGINES: [(&str, &str, &[u8]); 3] = [
    ("luatex-cache", ".luc", b"\x1bLua"),
    ("luajittex-cache", ".lub", b"\x1bLJ"),
    ("luametatex-cache", ".lud", b"\x1bLua"),
];

/// Where nixpkgs has had the configuration, below `share`.
const CONFIGURATIONS: [&str; 2] = ["texmf-var", "texmf"];

const ROOT: &[u8] = b"\n [\"root\"]=\"";

/// The entries of a directory whose names change in the copy, and those the
/// copy leaves out.
pub(super) type Renames = BTreeMap<OsString, Option<OsString>>;

/// The entries to rename or leave out of the directory `input`, which is
/// `depth` levels below the object `source`.
///
/// Only for a cache that has a compiled table with a store reference: no
/// other relocation accepts one, and any other tree keeps its names. Renaming
/// the store keeps every file, whatever its format.
pub(super) fn renames(
    input: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
) -> io::Result<Renames> {
    let mut renames = Renames::new();
    if !matches!(depth, 4 | 6) || paths.renames_store() {
        return Ok(renames);
    }
    let mut parts = input.components().rev().map(Component::as_os_str);
    if depth == 6
        && !(parts.next() == Some(OsStr::new("trees")) && parts.next().is_some_and(is_md5))
    {
        return Ok(renames);
    }
    if parts.next() != Some(OsStr::new("context")) {
        return Ok(renames);
    }
    let cache = parts.next();
    let Some(&(_, extension, magic)) = ENGINES
        .iter()
        .find(|(name, ..)| cache == Some(name.as_ref()))
    else {
        return Ok(renames);
    };
    if parts.next() != Some(OsStr::new("texmf-var")) || parts.next() != Some(OsStr::new("share")) {
        return Ok(renames);
    }
    if depth == 6 {
        let tables = tables(input, extension, magic)?;
        for (name, compiled) in tables.into_iter().flatten() {
            let text = format!("{name}.lua");
            let root = root(&read_file(&input.join(&text), input_limit())?)
                .filter(|root| md5(root) == name)
                .ok_or_else(|| unsupported("ConTeXt file database of another tree"))?;
            let new = format!("{}.lua", relocated(root, paths)?);
            if compiled {
                renames.insert(format!("{name}{extension}").into(), None);
            }
            renames.insert(text.into(), Some(new.into()));
        }
        return Ok(renames);
    }
    for entry in input.read_dir()? {
        let name = entry?.file_name();
        let trees = input.join(&name).join("trees");
        let is_cache = is_md5(&name)
            && input.join(&name).symlink_metadata()?.is_dir()
            && trees.symlink_metadata().is_ok_and(|meta| meta.is_dir());
        if !is_cache || tables(&trees, extension, magic)?.is_none() {
            continue;
        }
        let configuration = CONFIGURATIONS
            .iter()
            .map(|tree| format!("{source}/share/{tree}/web2c/texmfcnf.lua").into_bytes())
            .find(|path| name == *md5(path))
            .ok_or_else(|| unsupported("ConTeXt cache of another configuration"))?;
        renames.insert(name, Some(relocated(configuration, paths)?.into()));
    }
    Ok(renames)
}

/// Refuse the link `link` to `target` if it leads through a name that changes
/// or is left out. Only the text of a link can have such a name, so any chain
/// of links that uses one has a link that this refuses.
pub(super) fn check_link(
    link: &Path,
    target: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> io::Result<()> {
    if paths.renames_store() || !target.iter().any(can_change) {
        return Ok(());
    }
    let refused = || unsupported("symlink into a ConTeXt cache");
    let mut found = false;
    let visit = |dir: &Path, depth: usize, source: &str, name: &OsStr| {
        found |= renames(dir, depth, paths, source)?.contains_key(name);
        Ok(())
    };
    let followed = if depth > 0 {
        let object = Object::new(link, depth, paths, source, roots)?;
        object.follow_with(object.at, visit)
    } else {
        // The object is a link itself, to another object or into one.
        let target = target.strip_prefix(paths::STORE).unwrap_or(target);
        let mut parts = target.components();
        let name = parts.next().and_then(|name| name.as_os_str().to_str());
        let source = format!("{}{}", paths::STORE, name.unwrap_or_default());
        match roots.get(&source) {
            Some(root) => {
                Object::new(root, 0, paths, &source, roots)?.follow_with(parts.as_path(), visit)
            }
            None => Ok(None),
        }
    };
    match followed {
        // It leads out of the closure or through `..` after a name.
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            let mut names = target.iter().chain(link.iter().rev().take(depth));
            match names.any(|name| ENGINES.iter().any(|(cache, ..)| name == *cache)) {
                true => Err(refused()),
                false => Ok(()),
            }
        }
        Err(e) => Err(e),
        Ok(_) if found => Err(refused()),
        Ok(_) => Ok(()),
    }
}

/// Whether [renames] could have `name`.
fn can_change(name: &OsStr) -> bool {
    let name = Path::new(name);
    let extension = name.extension();
    name.file_stem().is_some_and(is_md5)
        && extension.is_none_or(|extension| {
            extension == "lua" || ENGINES.iter().any(|(_, own, _)| *extension == own[1..])
        })
}

/// The names, without extension, of the tables in `trees`, and whether each
/// is also there compiled. None if no compiled one has a store reference.
fn tables(trees: &Path, extension: &str, magic: &[u8]) -> io::Result<Option<Vec<(String, bool)>>> {
    let mut names = Vec::new();
    let mut found = false;
    for entry in trees.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".lua")) else {
            continue;
        };
        if !is_md5(name.as_ref()) || !entry.file_type()?.is_file() {
            continue;
        }
        let path = trees.join(format!("{name}{extension}"));
        let mut compiled = path.symlink_metadata().is_ok_and(|meta| meta.is_file());
        if compiled {
            let bytes = read_file(&path, input_limit())?;
            // Any other file stays, and is refused if it has a reference.
            compiled = bytes.starts_with(magic);
            found |= compiled && paths::next_reference(&bytes, 0).is_some();
        }
        names.push((name.to_owned(), compiled));
    }
    Ok(found.then_some(names))
}

/// The path of the tree that a database lists.
fn root(text: &[u8]) -> Option<Vec<u8>> {
    let start = memmem::find(text, ROOT)? + ROOT.len();
    let end = start + memchr::memchr(b'"', &text[start..])?;
    Some(text[start..end].to_vec())
}

/// The name for the relocated `path`.
fn relocated(mut path: Vec<u8>, paths: &Paths) -> io::Result<String> {
    paths.rewrite(&mut path)?;
    Ok(md5(&path))
}

fn md5(path: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Md5::digest(path.to_ascii_lowercase()))
}

fn is_md5(name: &OsStr) -> bool {
    name.len() == 32
        && name
            .as_encoded_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
