//! Native realization of nixpkgs' `fetchYarnDeps` fixed-output derivation, the
//! offline cache of Yarn 1, without running a builder or giving any sandbox
//! network access.
//!
//! `prefetch-yarn-deps --builder <yarn.lock>` stores the tarball of each
//! `resolved` URL in `$out`, under a name made from the URL, and writes the
//! lockfile to `$out/yarn.lock`. Each tarball is checked against its lockfile
//! hash here, and the caller checks the NAR hash of the whole directory against
//! the derivation's pinned `outputHash`.

use super::npm_deps::{
    Attributes, Integrity, MAX_PACKAGES, MAX_TARBALL, MAX_TOTAL, normal_url, read_file, write_file,
};
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, set_mode,
    source_directory, source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use jdix_core::redact;
use serde_json::{Map, Value};
use std::collections::btree_map::Entry as Slot;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

const YARN_LOCK: &str = "yarn.lock";

/// The `buildPhase`s nixpkgs' `fetchYarnDeps` has generated without a
/// `mirrorUrl`, without surrounding blank space.
const BUILD_PHASES: [&str; 2] = [
    r"runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
mkdir -p $out
(cd $out; prefetch-yarn-deps --verbose --builder $yarnLock)

runHook postBuild",
    r"runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
mkdir -p $out
(cd $out; prefetch-yarn-deps --verbose --builder $yarnLock )

runHook postBuild",
];

/// The one before those, around the path of the lockfile.
const INLINE_PHASE: (&str, &str) = (
    "mkdir -p $out\n(cd $out; prefetch-yarn-deps --verbose --builder ",
    ")",
);

/// Where `fetchYarnDeps` reads its lockfile.
#[derive(Clone, Debug)]
pub(super) struct YarnClassic {
    /// Declared input providing the lockfile.
    pub(super) src: SourceInput,
    /// The lockfile in that input, or nothing if it is the input itself.
    path: Vec<String>,
}

/// Recognize nixpkgs' `fetchYarnDeps`: a stdenv derivation with
/// `prefetch-yarn-deps` among its `nativeBuildInputs` and in its `buildPhase`.
/// Anything that could alter the lockfile or `$out` then fails closed.
pub(super) fn recipe(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    let has_tool = attrs
        .get("nativeBuildInputs")
        .ok()?
        .split_ascii_whitespace()
        .filter_map(|path| path.strip_prefix(STORE))
        .any(|name| {
            check_name(name).is_ok()
                && (name.ends_with("-prefetch-yarn-deps") || name.contains("-prefetch-yarn-deps-"))
        });
    let phase = attrs.get("buildPhase").ok()?;
    (has_tool && phase.contains("prefetch-yarn-deps"))
        .then(|| parse(&attrs, &phase, method, inputs, input_outputs))
}

fn parse(
    attrs: &Attributes<'_>,
    phase: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Recipe, String> {
    if method != Method::Nar {
        return Err("fetchYarnDeps requires a recursive output".into());
    }
    let phase = phase.trim();
    let inline = phase
        .strip_prefix(INLINE_PHASE.0)
        .and_then(|rest| rest.strip_suffix(INLINE_PHASE.1));
    if phase.contains("--mirrorUrl") {
        return Err("fetchYarnDeps mirrorUrl is unsupported".into());
    }
    if inline.is_none() && !BUILD_PHASES.contains(&phase) {
        return Err("unsupported fetchYarnDeps buildPhase".into());
    }
    if !attrs.flag("dontInstall")? {
        return Err("fetchYarnDeps requires dontInstall".into());
    }
    for key in ["dontBuild", "doCheck", "doInstallCheck"] {
        if attrs.flag(key)? {
            return Err(format!("fetchYarnDeps {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        if !attrs.get(key)?.is_empty() {
            return Err(format!("fetchYarnDeps {key} is unsupported"));
        }
    }
    let named = match inline {
        Some(path) => path.to_owned(),
        None => attrs.get("yarnLock")?,
    };
    let (root, path) = if named.is_empty() && inline.is_none() {
        if attrs.flag("dontUnpack")? {
            return Err("fetchYarnDeps requires yarnLock or src".into());
        }
        (
            source_directory(&attrs.get("src")?).to_owned(),
            vec![YARN_LOCK.to_owned()],
        )
    } else {
        split(&named).ok_or_else(|| format!("unsupported fetchYarnDeps yarnLock {named:?}"))?
    };
    let src = source_input(&root, inputs, input_outputs)
        .ok_or("fetchYarnDeps requires its lockfile among the inputs")?;
    Ok(Recipe {
        urls: Vec::new(),
        mirrors: None,
        kind: Kind::YarnClassic(YarnClassic { src, path }),
        fallback: false,
    })
}

/// Split the path of a lockfile into its store path and the components below
/// it. The shell expands the path unquoted, so only plain characters keep it.
fn split(path: &str) -> Option<(String, Vec<String>)> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"+-._=/@".contains(&b);
    let rest = path.strip_prefix(STORE)?;
    if !rest.bytes().all(plain) {
        return None;
    }
    let mut parts = rest.split('/').map(str::to_owned);
    let root = format!("{STORE}{}", parts.next()?);
    let parts: Vec<_> = parts.collect();
    let safe = |part: &String| !matches!(part.as_str(), "" | "." | "..");
    parts.iter().all(safe).then_some((root, parts))
}

/// Realize a `fetchYarnDeps` directory at `out_path`.
pub(super) fn realize(
    drv: &str,
    deps: &YarnClassic,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let object = pool
        .get(&deps.src.name)
        .ok_or_else(|| Invalid(format!("missing yarn.lock input {STORE}{}", deps.src.name)))?;
    let mut path = object.path.clone();
    for part in &deps.path {
        // Do not follow a symlink out of the input.
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            return Err(failed(format!("{} is not in a directory", part)));
        }
        path.push(part);
    }
    let lock = read_file(&path, YARN_LOCK, drv)?
        .ok_or_else(|| failed("the input has no yarn.lock file".into()))?;
    // The tool reads and writes the lockfile as UTF-8 text.
    let text = std::str::from_utf8(&lock)
        .map_err(|_| failed("invalid yarn.lock: it is not UTF-8".into()))?;
    let tarballs = tarballs(text).map_err(|error| match error {
        LockError::Unsupported(reason) => Unsupported(format!(
            "fixed-output derivation {drv}: fetchYarnDeps lockfile {reason}"
        )),
        LockError::Invalid(reason) => failed(format!("invalid yarn.lock: {reason}")),
    })?;
    if tarballs.len() > MAX_PACKAGES {
        return Err(failed(format!("yarn.lock exceeds {MAX_PACKAGES} packages")));
    }

    fs::create_dir(out_path)?;
    write_file(&out_path.join(YARN_LOCK), &lock)?;
    let mut total: u64 = 0;
    for (name, Tarball { url, integrity }) in tarballs {
        let mut body = upstream
            .get(&url)
            .map_err(|source| BuildError::fetch(&url, source))?;
        let path = out_path.join(name);
        let mut file = fs::File::create_new(&path)?;
        let limit = MAX_TARBALL.min(MAX_TOTAL - total);
        let size = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
        file.sync_all()?;
        drop(file);
        if size > limit {
            return Err(failed(format!(
                "{} exceeds the download size limit",
                redact::url(&url)
            )));
        }
        if !integrity.matches(&mut fs::File::open(&path)?)? {
            return Err(failed(format!(
                "{} integrity mismatch, expected {}",
                redact::url(&url),
                integrity.sri()
            )));
        }
        set_mode(&path, 0o444)?;
        total += size;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum LockError {
    /// Something `prefetch-yarn-deps` handles in a way not reproduced here.
    Unsupported(String),
    Invalid(String),
}
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};

#[derive(Debug, PartialEq, Eq)]
struct Tarball {
    url: String,
    integrity: Integrity,
}

/// One block of a lockfile.
#[derive(Debug, Default, PartialEq, Eq)]
struct Entry {
    keys: Vec<String>,
    /// Plain fields, without nested ones such as `dependencies`.
    fields: BTreeMap<String, String>,
}

/// The tarballs a lockfile pins, by their file name in the output.
fn tarballs(lock: &str) -> Result<BTreeMap<String, Tarball>, LockError> {
    let mut found = BTreeMap::new();
    // What is wrong with the format comes before what is wrong with a package.
    let mut result = Ok(());
    entries(lock, |entry| {
        if result.is_ok() {
            result = add(&mut found, &entry);
        }
    })?;
    result.map(|()| found)
}

/// Add the tarball of `entry`, if it has one.
fn add(found: &mut BTreeMap<String, Tarball>, entry: &Entry) -> Result<(), LockError> {
    let Some((name, tarball)) = tarball(entry)? else {
        return Ok(());
    };
    match found.entry(name) {
        Slot::Vacant(slot) => {
            slot.insert(tarball);
        }
        Slot::Occupied(mut slot) => {
            let known = slot.get_mut();
            if known.url == tarball.url {
                known.integrity = known
                    .integrity
                    .clone()
                    .stronger(tarball.integrity)
                    .map_err(|reason| {
                        BadLock(format!("{reason} for {}", redact::url(&known.url)))
                    })?;
            } else if known.integrity != tarball.integrity {
                // The tool downloads both at once into one file.
                return Err(UnsupportedLock(format!(
                    "has two different files named {}: {} and {}",
                    slot.key(),
                    redact::url(&slot.get().url),
                    redact::url(&tarball.url)
                )));
            }
        }
    }
    Ok(())
}

/// The tarball of `entry` with its file name, or nothing for a local package.
fn tarball(entry: &Entry) -> Result<Option<(String, Tarball)>, LockError> {
    let key = &entry.keys[0];
    let mut local = 0;
    for key in &entry.keys {
        match key.matches("@file:").count() + key.matches("@link:").count() {
            0 => {}
            1 => local += 1,
            _ => {
                return Err(UnsupportedLock(format!(
                    "has an unsupported key {:?}",
                    redact::named(key)
                )));
            }
        }
    }
    let resolved = entry.fields.get("resolved");
    let is_file = resolved.is_some_and(|resolved| resolved.starts_with("file:"));
    if is_file || (local == entry.keys.len() && resolved.is_none()) {
        return Ok(None);
    }
    if local > 0 {
        return Err(UnsupportedLock(format!(
            "has a local package {:?} with a URL",
            redact::named(key)
        )));
    }
    let resolved =
        resolved.ok_or_else(|| BadLock(format!("{}: no resolved URL", redact::named(key))))?;
    let (url, fragment) = match resolved.split_once('#') {
        Some((url, fragment)) => (url, Some(fragment)),
        None => (resolved.as_str(), None),
    };
    // These become a tar archive of a Git checkout.
    if is_git(url) {
        return Err(UnsupportedLock(format!(
            "has a Git dependency {}",
            redact::named(key)
        )));
    }
    if !normal_url(url) {
        return Err(UnsupportedLock(format!(
            "has an unsupported URL for {}: {:?}",
            redact::named(key),
            redact::url(url)
        )));
    }
    let integrity = match (entry.fields.get("integrity"), fragment) {
        (Some(text), _) => Integrity::parse(text),
        (None, Some(fragment)) => sha1(fragment)
            .map(Integrity::Sha1)
            .ok_or_else(|| format!("unsupported SHA-1 {fragment:?}")),
        // Newer versions of the tool only warn. Like every other fetcher here,
        // download nothing that the lockfile has no hash for.
        (None, None) => Err("neither integrity nor a SHA-1".into()),
    }
    .map_err(|reason| BadLock(format!("{}: {reason}", redact::named(key))))?;
    let name = file_name(url);
    // The tool would write the lockfile over a tarball of that name.
    if matches!(name.as_str(), "" | "." | ".." | YARN_LOCK) || name.len() > 255 {
        return Err(UnsupportedLock(format!(
            "has an unsupported file name for {}",
            redact::url(url)
        )));
    }
    let url = url.to_owned();
    Ok(Some((name, Tarball { url, integrity })))
}

/// A SHA-1 as the tool compares it: in lower case.
fn sha1(text: &str) -> Option<[u8; 20]> {
    let mut digest = [0; 20];
    hex::decode_to_slice(text, &mut digest).ok()?;
    (hex::encode(digest) == text).then_some(digest)
}

/// Whether some version of the tool clones the repository of `url` instead of
/// downloading a file.
fn is_git(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        let git = |scheme| url.starts_with(scheme);
        return ["git:", "git+", "ssh:"].into_iter().any(git) || url.ends_with(".git");
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let repository = path.split('/').filter(|part| !part.is_empty()).count() == 2;
    url.ends_with(".git")
        || match host {
            "codeload.github.com" => true,
            "github.com" => repository || path.ends_with(".tar.gz"),
            "gitlab.com" | "bitbucket.com" | "bitbucket.org" => repository,
            _ => false,
        }
}

/// The name `prefetch-yarn-deps` gives the file of an HTTPS URL. It drops all up
/// to the last `com/` that has a character before it, which need not be the end
/// of the host, and replaces some characters, among them every `/`.
fn file_name(url: &str) -> String {
    const SCHEME: &str = "https://";
    let start = url
        .rfind("com/")
        .filter(|at| *at > SCHEME.len())
        .map_or(0, |at| at + "com/".len());
    url[start..].replace(['@', '/', '%', ':', '-'], "_")
}

/// Read the blocks of a Yarn 1 lockfile, in the form Yarn writes them. Each one is
/// passed to `each` as soon as it is complete, so that they are never in memory
/// together.
fn entries(lock: &str, mut each: impl FnMut(Entry)) -> Result<(), LockError> {
    let mut last: Option<Entry> = None;
    let mut keys = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut nested = false;
    for (number, line) in lock.lines().enumerate() {
        let bad = || BadLock(format!("line {} is not in Yarn 1's format", number + 1));
        let text = line.trim_start_matches(' ');
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        match line.len() - text.len() {
            0 => {
                let mut entry = Entry::default();
                let mut rest = text;
                loop {
                    let (key, after) = token(rest).ok_or_else(bad)?;
                    if !keys.insert(key.clone()) {
                        return Err(BadLock(format!("{} appears twice", redact::named(&key))));
                    }
                    entry.keys.push(key);
                    if after == ":" {
                        break;
                    }
                    rest = after.strip_prefix(", ").ok_or_else(bad)?;
                }
                if let Some(complete) = last.replace(entry) {
                    each(complete);
                }
                names.clear();
                nested = false;
            }
            2 => {
                let entry = last.as_mut().ok_or_else(bad)?;
                let (name, rest) = token(text).ok_or_else(bad)?;
                if !names.insert(name.clone()) {
                    return Err(BadLock(format!("line {} repeats {name}", number + 1)));
                }
                nested = rest == ":";
                if !nested {
                    entry.fields.insert(name, value(rest).ok_or_else(bad)?);
                }
            }
            4 if nested => {
                let (_, rest) = token(text).ok_or_else(bad)?;
                value(rest).ok_or_else(bad)?;
            }
            _ => return Err(bad()),
        }
    }
    if let Some(complete) = last {
        each(complete);
    }
    Ok(())
}

/// The value after a field's name, up to the end of the line.
fn value(rest: &str) -> Option<String> {
    let (value, rest) = token(rest.strip_prefix(' ')?)?;
    rest.is_empty().then_some(value)
}

/// A quoted or plain string at the start of `text`, and the rest.
fn token(text: &str) -> Option<(String, &str)> {
    if !text.starts_with('"') {
        let end = text.find([':', ' ', ',', '"']).unwrap_or(text.len());
        return (end > 0).then(|| (text[..end].to_owned(), &text[end..]));
    }
    let mut escaped = false;
    let end = text[1..].find(|c| {
        let end = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        end
    })?;
    let (quoted, rest) = text.split_at(end + 2);
    Some((serde_json::from_str(quoted).ok()?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA1: &str = "0101010101010101010101010101010101010101";

    fn block(key: &str, fields: &str) -> String {
        format!("{key}:\n  version \"1.0.0\"\n{fields}\n")
    }

    fn resolved(url: &str) -> String {
        block("a@^1.0.0", &format!("  resolved \"{url}\""))
    }

    #[test]
    fn keeps_one_block_at_a_time() {
        let lock = [block("a@1", ""), block("b@1", ""), "not a lockfile".into()];
        let mut keys = Vec::new();
        assert!(entries(&lock.concat(), |entry| keys.extend(entry.keys)).is_err());
        assert_eq!(keys, ["a@1"]);
        let mut keys = Vec::new();
        entries(&lock[..2].concat(), |entry| keys.extend(entry.keys)).unwrap();
        assert_eq!(keys, ["a@1", "b@1"]);
    }

    #[test]
    fn names_files_as_the_tool_does() {
        for (url, name) in [
            (
                "https://registry.yarnpkg.com/@babel/code-frame/-/code-frame-7.0.0.tgz",
                "_babel_code_frame___code_frame_7.0.0.tgz",
            ),
            (
                "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                "https___registry.npmjs.org_a___a_1.0.0.tgz",
            ),
            // The last `com/` counts, wherever it is.
            ("https://registry.npmjs.org/@tele.com/a-1.tgz", "a_1.tgz"),
            ("https://registry.npmjs.org/telecom/-/b.tgz", "__b.tgz"),
            ("https://com/a.tgz", "https___com_a.tgz"),
            ("https://xcom/a.tgz", "a.tgz"),
        ] {
            assert_eq!(file_name(url), name, "{url}");
        }
    }

    #[test]
    fn reads_quoted_plain_and_nested_fields() {
        let lock = format!(
            "# yarn lockfile v1\n\n\n\"@s/a@^1.0.0\", \"@s/a@~1.0.0\":\n  version \"1.0.0\"\n  resolved \"https://registry.yarnpkg.com/@s/a/-/a-1.0.0.tgz#{SHA1}\"\n  dependencies:\n    resolved \"^2.0.0\"\n    \"@s/b\" \"1 || 2\"\n\nb@1:\n  version \"1.0.0\"\n  resolved \"file:b.tgz\"\n\n\"c@file:c\":\n  version \"0.0.0\"\n\n\"d@link:d\":\n  version \"0.0.0\"\n  uid \"\"\n"
        );
        let expected = Tarball {
            url: "https://registry.yarnpkg.com/@s/a/-/a-1.0.0.tgz".into(),
            integrity: Integrity::Sha1([1; 20]),
        };
        let expected = BTreeMap::from([("_s_a___a_1.0.0.tgz".to_owned(), expected)]);
        assert_eq!(tarballs(&lock).unwrap(), expected);
        assert_eq!(tarballs(&lock.replace('\n', "\r\n")).unwrap(), expected);
    }

    #[test]
    fn refuses_git_dependencies() {
        for url in [
            "git+https://example.com/a.git",
            "git+ssh://git@example.com/a.git",
            "git://example.com/a",
            "ssh://git@example.com/a",
            "http://example.com/a.git",
            "https://example.com/a.git",
            "https://codeload.github.com/o/r/tar.gz/v1",
            "https://github.com/o/r",
            "https://github.com/o/r/archive/v1.tar.gz",
            "https://github.com/o/r/releases/download/v1/a.tar.gz",
            "https://gitlab.com/o/r",
            "https://bitbucket.org/o/r",
        ] {
            assert_eq!(
                tarballs(&resolved(&format!("{url}#{SHA1}"))).unwrap_err(),
                UnsupportedLock("has a Git dependency a@^1.0.0".into()),
                "{url}"
            );
        }
    }

    #[test]
    fn refuses_unsafe_urls_and_names() {
        for url in [
            "http://registry.yarnpkg.com/a.tgz",
            "https://registry.yarnpkg.com/../a.tgz",
            "https://registry.yarnpkg.com/a/../../b.tgz",
            "https://user@registry.yarnpkg.com/a.tgz",
            "https://registry.yarnpkg.com/a.tgz\\n",
            "/etc/passwd",
            // Their file names would be empty, `yarn.lock` or too long.
            "https://registry.yarnpkg.com/",
            "https://registry.yarnpkg.com/yarn.lock",
            &format!("https://registry.yarnpkg.com/{}", "a".repeat(256)),
        ] {
            let error = tarballs(&resolved(&format!("{url}#{SHA1}"))).unwrap_err();
            assert!(matches!(error, UnsupportedLock(_)), "{url}: {error:?}");
        }
    }

    #[test]
    fn needs_a_hash_for_every_tarball() {
        const URL: &str = "https://registry.yarnpkg.com/a/-/a-1.0.0.tgz";
        for lock in [
            resolved(URL),
            resolved(&format!("{URL}#")),
            resolved(&format!("{URL}#{}", &SHA1[2..])),
            resolved(&format!("{URL}#{}", SHA1.replace("01", "AB"))),
            resolved(&format!("{URL}#{SHA1}#{SHA1}")),
            // An `integrity` replaces the SHA-1, so a bad one is not ignored.
            resolved(&format!("{URL}#{SHA1}")) + "  integrity md5-AAAA\n",
        ] {
            let lock = lock.replace("\n\n", "\n");
            let error = tarballs(&lock).unwrap_err();
            assert!(matches!(error, BadLock(_)), "{lock}: {error:?}");
        }
    }

    #[test]
    fn two_urls_with_one_name_need_one_hash() {
        let lock = |url: &str, hash: &str| {
            let second = format!("  resolved \"{url}#{hash}\"");
            resolved(&format!("https://registry.yarnpkg.com/a/b.tgz#{SHA1}"))
                + &block("c@1", &second)
        };
        let other = SHA1.replace("01", "02");
        for url in [
            "https://registry.npmjs.com/a/b.tgz",
            "https://registry.yarnpkg.com/a-b.tgz",
        ] {
            assert_eq!(tarballs(&lock(url, SHA1)).unwrap().len(), 1);
            let error = tarballs(&lock(url, &other)).unwrap_err();
            assert!(matches!(error, UnsupportedLock(_)), "{error:?}");
        }
        let same = "https://registry.yarnpkg.com/a/b.tgz";
        assert_eq!(tarballs(&lock(same, SHA1)).unwrap().len(), 1);
        let error = tarballs(&lock(same, &other)).unwrap_err();
        assert!(matches!(error, BadLock(_)), "{error:?}");
    }

    #[test]
    fn refuses_other_text() {
        let good = resolved(&format!("https://registry.yarnpkg.com/a.tgz#{SHA1}"));
        for lock in [
            format!("<<<<<<< HEAD\n{good}=======\n{good}>>>>>>> b\n"),
            // Yarn 2 and later.
            "__metadata:\n  version: 6\n".into(),
            format!("{good}{good}"),
            good.replace("  version", "   version"),
            good.replace("  version", "\tversion"),
            good.replace("  version", "    version"),
            good.replace("a@^1.0.0:", "a@^1.0.0"),
            good.replace("\"1.0.0\"", "\"1.0.0"),
            good.replace("\"1.0.0\"", "\"1.0.0\" 2"),
            good.replace("version", "resolved"),
            "  version \"1.0.0\"\n".into(),
            "a@1:\n  version \"1.0.0\"\n".into(),
        ] {
            let error = tarballs(&lock).unwrap_err();
            assert!(matches!(error, BadLock(_)), "{lock}: {error:?}");
        }
        for key in ["a@file:b@file:c", "a@file:b\", \"a@1"] {
            let lock = good.replace("a@^1.0.0", &format!("\"{key}\""));
            let error = tarballs(&lock).unwrap_err();
            assert!(matches!(error, UnsupportedLock(_)), "{lock}: {error:?}");
        }
    }

    #[test]
    fn splits_the_lockfile_path() {
        let name = "44444444444444444444444444444444-source";
        let root = format!("{STORE}{name}");
        let parts = |path: &str| split(&format!("{root}{path}")).map(|(_, parts)| parts);
        assert_eq!(parts(""), Some(vec![]));
        assert_eq!(
            split(&format!("{root}/a/yarn.lock")),
            Some((root.clone(), vec!["a".into(), "yarn.lock".into()]))
        );
        for path in [
            "/",
            "//yarn.lock",
            "/./yarn.lock",
            "/../x/yarn.lock",
            "/a b",
            "/*",
            "/$x",
        ] {
            assert_eq!(parts(path), None, "{path}");
        }
        assert_eq!(split("yarn.lock"), None);
    }
}
