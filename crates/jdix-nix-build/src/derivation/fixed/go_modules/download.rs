//! What `go mod download` leaves in Go's module cache: the files that a module
//! proxy has, see <https://go.dev/ref/mod#module-cache>.
//!
//! `go.mod` files and archives have a hash in `go.sum`. The metadata (`.info`)
//! has none, so only the hash of the whole output covers it.

use super::budget::{Budget, STEP};
use super::gomod::{Version, compare};
use super::loader::Loader;
use super::{GoModules, Stop};
use crate::derivation::fixed::Upstream;
use crate::derivation::fixed::go_proxy::{GoModule, PublicGoProxy};
use serde::Deserialize;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The files of the output, which is `cache/download` in Go's module cache.
pub(super) struct Cache {
    root: PathBuf,
    /// The modules whose `go.mod` files are there.
    module_files: BTreeSet<GoModule>,
}

impl Cache {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            module_files: BTreeSet::new(),
        }
    }

    /// A new file for a module.
    pub(super) fn create(&self, module: &GoModule, kind: &str) -> io::Result<fs::File> {
        let path = self.root.join(format!("{}.{kind}", module.proxy_path()));
        fs::create_dir_all(path.parent().unwrap_or(&self.root))?;
        let mut options = fs::File::options();
        options.read(true).write(true).create_new(true).open(path)
    }

    pub(super) fn write(&self, module: &GoModule, kind: &str, text: &[u8]) -> Result<(), Stop> {
        Ok(self.create(module, kind)?.write_all(text)?)
    }

    /// A `go.mod` file that was written before.
    pub(super) fn read_module_file(&self, module: &GoModule) -> io::Result<Option<Vec<u8>>> {
        let path = self.root.join(format!("{}.mod", module.proxy_path()));
        let known = self.module_files.contains(module);
        known.then(|| fs::read(path)).transpose()
    }

    pub(super) fn write_module_file(&mut self, module: &GoModule, text: &[u8]) -> Result<(), Stop> {
        self.write(module, "mod", text)?;
        self.module_files.insert(module.clone());
        Ok(())
    }

    /// Write the versions of each module that have a `go.mod` file.
    fn lists(&self, go: u32) -> Result<(), Stop> {
        let mut lists = BTreeMap::<String, Vec<String>>::new();
        for module in &self.module_files {
            let path = module.proxy_path();
            let (directory, version) = path.rsplit_once('/').unwrap_or_default();
            let list = lists.entry(directory.to_owned()).or_default();
            // Go takes the names of the files for versions, and one with an
            // upper case letter has another name.
            if !version.contains('!') {
                list.push(version.to_owned());
            }
        }
        for (directory, mut versions) in lists {
            versions.sort_by(|a, b| compare(a, b).then_with(|| a.cmp(b)));
            let list: String = versions.iter().map(|v| format!("{v}\n")).collect();
            let directory = self.root.join(directory);
            // Since Go 1.17 the list itself is locked, which creates it.
            if go < 17 {
                fs::File::create_new(directory.join("list.lock"))?;
            }
            if go >= 17 || !list.is_empty() {
                fs::write(directory.join("list"), list)?;
            }
        }
        Ok(())
    }
}

/// Write the output, and return the modules whose metadata is in it.
pub(super) fn download(
    modules: &GoModules,
    source: &Path,
    out: &Path,
    policy: &PublicGoProxy,
    upstream: &mut Upstream<'_>,
) -> Result<Vec<String>, Stop> {
    download_within(modules, source, out, policy, upstream, Budget::new().into())
}

pub(super) fn download_within(
    modules: &GoModules,
    source: &Path,
    out: &Path,
    policy: &PublicGoProxy,
    upstream: &mut Upstream<'_>,
    budget: Rc<Budget>,
) -> Result<Vec<String>, Stop> {
    let go = modules
        .go
        .ok_or_else(|| Stop::from("the version of Go is unknown".to_owned()))?;
    fs::create_dir(out)?;
    let scratch = tempfile::tempfile_in(out.parent().unwrap_or(out))?;
    let cache = Some(Cache::new(out));
    let budget_ = budget.clone();
    let mut loader = Loader::open(modules, source, policy, upstream, scratch, budget_, cache)?;
    let selected = select(&mut loader, &budget)?;
    for module in &loader.main.require {
        if module.path != loader.main_path
            && !loader.main.exclude.contains(module)
            && selected.get(&module.path) != Some(&module.version)
        {
            let Version { path, version } = module;
            let reason = format!("go.mod requires {path}@{version}, but others a newer version");
            return Err(reason.into());
        }
    }
    // Before Go 1.18 it downloads all modules, and later only what `go.mod`
    // lists if that is complete.
    let all = go < 18 || loader.is_transitive();
    let listed: BTreeSet<_> = loader.main.require.iter().map(|m| &m.path).collect();
    let wanted = selected
        .iter()
        .filter(|(path, _)| all || listed.contains(path))
        .map(|(path, version)| Version {
            path: path.clone(),
            version: version.clone(),
        })
        .map(|module| loader.main.replacement(&module).unwrap_or(&module).clone());
    // A directory in the source is not downloaded.
    let wanted: BTreeSet<_> = wanted.filter(|m| !m.version.is_empty()).collect();
    if wanted.is_empty() {
        return Err("there are no dependencies to download".to_owned().into());
    }
    for module in &wanted {
        loader.cache_module(module, go)?;
    }
    if let Some(cache) = loader.into_cache() {
        cache.lists(go)?;
    }
    let name = |Version { path, version }: &Version| format!("{path}@{version}");
    Ok(wanted.iter().map(name).collect())
}

/// Read the `go.mod` files that Go reads for the module graph, see
/// <https://go.dev/ref/mod#graph-pruning>, and return the highest version of
/// each module in it.
fn select(loader: &mut Loader<'_, '_>, budget: &Budget) -> Result<BTreeMap<String, String>, Stop> {
    let mut selected = BTreeMap::<String, String>::new();
    let mut seen = BTreeSet::new();
    let whole = loader.is_transitive();
    let mut queue = Vec::new();
    for module in &loader.main.require {
        budget.keep_version(module, 1)?;
        queue.push((module.clone(), whole));
    }
    raise(loader, &mut selected, &loader.main.require, budget)?;
    // `whole`: with all that its dependencies require, too.
    while let Some((module, whole)) = queue.pop() {
        budget.step(STEP)?;
        if loader.main.exclude.contains(&module) || seen.contains(&(module.clone(), whole)) {
            continue;
        }
        budget.keep_version(&module, 1)?;
        let file = loader.require_file(&module)?;
        seen.insert((module, whole));
        raise(loader, &mut selected, &file.require, budget)?;
        if whole || !file.at_least(17) {
            for module in &file.require {
                budget.keep_version(module, 1)?;
                queue.push((module.clone(), true));
            }
        }
    }
    Ok(selected)
}

fn raise(
    loader: &Loader<'_, '_>,
    selected: &mut BTreeMap<String, String>,
    required: &[Version],
    budget: &Budget,
) -> Result<(), Stop> {
    for module in required {
        budget.step(STEP)?;
        if module.path == loader.main_path || loader.main.exclude.contains(module) {
            continue;
        }
        match selected.entry(module.path.clone()) {
            Entry::Vacant(entry) => {
                budget.keep_version(module, 1)?;
                entry.insert(module.version.clone());
            }
            Entry::Occupied(mut entry) => {
                if compare(&module.version, entry.get()).is_gt() {
                    entry.insert(module.version.clone());
                }
            }
        }
    }
    Ok(())
}

/// What to add to a hash mismatch.
pub(super) fn unpinned(modules: &[String]) -> String {
    format!(
        "the Go proxy may have changed the metadata (.info) of a module, which has no hash of its \
         own; it was fetched for {}",
        modules.join(", ")
    )
}

/// The answer of a proxy, of which Go ignores what it does not know.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Info {
    version: String,
    time: Option<String>,
    origin: Option<Origin>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Origin {
    #[serde(rename = "VCS")]
    vcs: String,
    #[serde(rename = "URL")]
    url: String,
    subdir: String,
    hash: String,
    r#ref: String,
    repo_sum: String,
}

/// The metadata of a version as Go 1.`go` writes it. A value that Go would write
/// in another way than the proxy is refused.
pub(super) fn info(text: &[u8], version: &str, go: u32) -> Result<String, String> {
    let info: Info =
        serde_json::from_slice(text).map_err(|_| "is not the metadata of a module".to_owned())?;
    if info.version != version {
        return Err(format!("is not for version {version}"));
    }
    let time = info.time.as_deref().unwrap_or("0001-01-01T00:00:00Z");
    if !is_time(time) {
        return Err("has an unsupported time".to_owned());
    }
    let mut out = format!("{{\"Version\":\"{version}\",\"Time\":\"{time}\"");
    // Go 1.19 was the first that kept the origin.
    if let Some(origin) = info.origin
        && go >= 19
    {
        // It is not kept for a version with a commit in its name.
        let r#ref = if is_pseudo_version(version) {
            ""
        } else {
            &origin.r#ref
        };
        let repo_sum = if go >= 26 { "" } else { &origin.repo_sum };
        let (hash, r#ref) = (("Hash", origin.hash.as_str()), ("Ref", r#ref));
        // The order of the fields changed.
        let last = if go >= 22 {
            [hash, r#ref]
        } else {
            [r#ref, hash]
        };
        let mut fields = vec![
            ("VCS", origin.vcs.as_str()),
            ("URL", &origin.url),
            ("Subdir", &origin.subdir),
        ];
        fields.extend(last);
        fields.push(("RepoSum", repo_sum));
        fields.retain(|(_, value)| !value.is_empty());
        let mut texts = Vec::new();
        for (key, value) in fields {
            // What Go's encoder leaves as it is.
            let plain = |b: u8| (b' '..=b'~').contains(&b) && !b"\"\\<>&".contains(&b);
            if !value.bytes().all(plain) {
                return Err(format!("has an unsupported {key}"));
            }
            texts.push(format!("\"{key}\":\"{value}\""));
        }
        out += &format!(",\"Origin\":{{{}}}", texts.join(","));
    }
    out.push('}');
    Ok(out)
}

/// A time in UTC as Go writes it, without zeros at the end of a fraction.
fn is_time(time: &str) -> bool {
    let Some((seconds, fraction)) = time
        .strip_suffix('Z')
        .and_then(|time| time.split_at_checked("0000-00-00T00:00:00".len()))
    else {
        return false;
    };
    let shape = |(a, b): (u8, u8)| {
        if b == b'0' {
            a.is_ascii_digit()
        } else {
            a == b
        }
    };
    let shaped = seconds.bytes().zip(*b"0000-00-00T00:00:00").all(shape);
    let fraction = fraction.is_empty()
        || fraction.strip_prefix('.').is_some_and(|digits| {
            (1..=9).contains(&digits.len())
                && digits.bytes().all(|b| b.is_ascii_digit())
                && !digits.ends_with('0')
        });
    shaped && fraction
}

/// See <https://go.dev/ref/mod#pseudo-versions>.
fn is_pseudo_version(version: &str) -> bool {
    let version = version.split('+').next().unwrap_or_default();
    let Some((rest, revision)) = version.rsplit_once('-') else {
        return false;
    };
    let Some((core, prerelease)) = rest.split_once('-') else {
        return false;
    };
    let (before, time) = prerelease.rsplit_once('.').unwrap_or(("", prerelease));
    !revision.is_empty()
        && revision.bytes().all(|b| b.is_ascii_alphanumeric())
        && time.len() == 14
        && time.bytes().all(|b| b.is_ascii_digit())
        && if prerelease.contains('.') {
            before == "0" || before.ends_with(".0")
        } else {
            core.ends_with(".0.0")
        }
}
