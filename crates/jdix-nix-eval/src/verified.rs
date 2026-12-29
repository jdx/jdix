//! Plan from verified full source archives. Callers must independently
//! authenticate the root and the exact lock text. These APIs check each
//! non-root archive against the lock and derive every selected file from
//! that same archive. They never read the host filesystem.
//!
//! [flake_closure] evaluates a locked flake package with the archive
//! evaluator, including nixpkgs-sized inputs, and reports every derivation
//! needed to build it. [check_declarations] only compares declarations,
//! across at most 64 MiB of NAR data, 100,000 entries and 8 MiB of indexed
//! paths, with the file and text limits of [crate::plan_locked_package_bundle].

mod attribute;
mod fetch_tree;
mod fetcher;
mod import;
mod plan;
mod references;
mod relative;
pub use attribute::{
    Attribute, AttributeRequest, EvaluatedAttribute, evaluate_attribute,
    evaluate_attribute_with_available,
};
pub(crate) use fetch_tree::TreePin;
pub use fetch_tree::{AvailableInputs, FetchTree, SourceOptions};
pub use fetcher::{FetchedArchive, LockedFetch, LockedFetcher};
pub use import::{ImportRequest, ImportedOutput, OutputRealizer};
pub(crate) use import::{Realize, on_worker_realizing};
pub(crate) use plan::producer;
pub use plan::{EvaluationStep, plan_installable_at, plan_installable_with_available};
pub(crate) use references::References;

pub use crate::archive::ClosureProfile;
use crate::archive::on_worker;
use crate::bundle::{Bundle, TreeId};
use crate::eval::closure::{self, LockedNode, Meta};
use crate::locked_inputs::{self, FlakeInput, Prepared};
use crate::{Error, Result};
use jdix_store::source::{Contents, Entry, LargeSource, VerifiedSource};
use std::collections::{BTreeMap, BTreeSet};

type Files = BTreeMap<String, String>;

/// Caller-authenticated metadata for a local Git snapshot.
/// The caller must check HEAD and the contents of the exact snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalGitRevision {
    revision: String,
    last_modified: u64,
    rev_count: Option<u64>,
    dirty: bool,
    expanded_hash: Option<String>,
}

impl LocalGitRevision {
    /// Describe a clean snapshot of HEAD. Supply the commit's Unix timestamp
    /// and, if known, the number of commits reachable from HEAD.
    pub fn clean(revision: &str, last_modified: u64, rev_count: Option<u64>) -> Result<Self> {
        Self::new(revision, last_modified, rev_count, false)
    }

    /// Describe a tracked working tree snapshot with changes from HEAD.
    /// The revision and timestamp identify HEAD, even for a dirty tree.
    pub fn dirty(revision: &str, last_modified: u64) -> Result<Self> {
        Self::new(revision, last_modified, None, true)
    }

    fn new(
        revision: &str,
        last_modified: u64,
        rev_count: Option<u64>,
        dirty: bool,
    ) -> Result<Self> {
        if revision.len() != 40
            || !revision
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || revision.bytes().all(|b| b == b'0')
            || i64::try_from(last_modified).is_err()
            || rev_count.is_some_and(|count| count == 0 || i64::try_from(count).is_err())
        {
            return Err(Error::InvalidPackage("invalid local Git metadata"));
        }
        Ok(Self {
            revision: revision.to_owned(),
            last_modified,
            rev_count,
            dirty,
            expanded_hash: None,
        })
    }

    /// Describe a clean Git root with recursively checked submodules.
    /// The caller must authenticate HEAD, every gitlink commit and its
    /// tracked tree, and supply an independent NAR hash of that selection.
    /// No repository is opened and no Git command is run by this API.
    pub fn clean_with_submodules(
        revision: &str,
        last_modified: u64,
        rev_count: Option<u64>,
        expected_hash: &str,
    ) -> Result<Self> {
        if !locked_inputs::valid_nar_hash(expected_hash) {
            return Err(Error::InvalidPackage("invalid expanded source hash"));
        }
        let mut git = Self::clean(revision, last_modified, rev_count)?;
        git.expanded_hash = Some(expected_hash.to_owned());
        Ok(git)
    }

    /// The HEAD revision, as a full lowercase hexadecimal SHA-1.
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// The HEAD commit's Unix timestamp.
    pub fn last_modified(&self) -> u64 {
        self.last_modified
    }

    /// The number of commits reachable from HEAD, when known and clean.
    pub fn rev_count(&self) -> Option<u64> {
        self.rev_count
    }

    /// Whether the snapshot has tracked changes from HEAD.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether this metadata requires a separately authenticated, expanded
    /// Git snapshot. Check the snapshot binding before using its files.
    pub fn has_submodules(&self) -> bool {
        self.expanded_hash.is_some()
    }

    // Nix describes submodules only for a tree that it fetched with Git.
    fn source_fields(&self, archive: bool) -> Vec<(&'static str, Meta)> {
        let short = &self.revision[..7];
        let mut info = Vec::from(modified_fields(self.last_modified));
        if !archive {
            info.push(("submodules", Meta::Bool(self.has_submodules())));
        }
        if self.dirty {
            info.push(("dirtyRev", Meta::Text(format!("{}-dirty", self.revision))));
            info.push(("dirtyShortRev", Meta::Text(format!("{short}-dirty"))));
        } else {
            info.push(("rev", Meta::Text(self.revision.clone())));
            info.push(("shortRev", Meta::Text(short.to_owned())));
            if let Some(count) = self.rev_count {
                info.push(("revCount", Meta::Int(count as i64)));
            }
        }
        info
    }
}

/// Inspect the literal `inputs.self.submodules` flag in a selected root
/// manifest under the same parser limits as closure evaluation. Absence
/// means false. This does not evaluate outputs, inspect the lock or grant
/// permission to collect any files.
pub fn requests_submodules(
    root: &LargeSource<'_>,
    root_dir: &str,
    profile: ClosureProfile,
) -> Result<bool> {
    let (resolved, entry) = root
        .resolve(root_dir)
        .map_err(|_| Error::InvalidSourcePath)?;
    if resolved != root_dir || !matches!(entry, Entry::Directory) {
        return Err(Error::InvalidSourcePath);
    }
    let path = if root_dir.is_empty() {
        "flake.nix".to_owned()
    } else {
        format!("{root_dir}/flake.nix")
    };
    // Require the manifest itself, never a flake.nix/default.nix fallback.
    root.file_contents(&path)
        .map_err(|_| Error::InvalidSourcePath)?;
    let limits = profile.limits();
    on_worker(&limits, || {
        let (bundle, _) = Bundle::from_archives("null", &[root], &limits)?;
        let (_, expr) = bundle.load(TreeId::archive(0), &path)?;
        locked_inputs::requests_submodules(expr).map_err(|err| Error::Inputs(Box::new(err)))
    })
}

/// Check all declarations and archive bindings without evaluating outputs.
/// The caller must independently authenticate the exact lock text and root map.
pub fn check_declarations(
    root: &Files,
    lock: &str,
    archives: &BTreeMap<String, &VerifiedSource<'_>>,
) -> Result<()> {
    with_graph(root, lock, archives, |_| Ok(()))
}

/// Which derivation to select from a locked flake. Supply a decoded
/// attribute path without the leading `#`. A leading dot bypasses the
/// system prefixes. Quote a whole component to include literal dots.
/// Output specifiers and paths longer than 4096 bytes are unsupported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Installable<'a> {
    /// A `nix build` output. An empty fragment tries `packages.<system>.default`
    /// then `defaultPackage.<system>`. An explicit name tries `packages` and
    /// `legacyPackages` for this system, then the root outputs.
    Package(&'a str),
    /// A `nix develop` output. An omitted or empty fragment tries
    /// `devShells.<system>.default`, `devShell.<system>`,
    /// `packages.<system>.default`, then `defaultPackage.<system>`.
    /// An explicit name (including `default`) tries `devShells`, `packages`
    /// and `legacyPackages` for the system, then the root outputs.
    DevShell(Option<&'a str>),
    /// A `nix run` output. Search as for [Self::DevShell], replacing
    /// `devShells` and `devShell` with `apps` and `defaultApp`.
    /// [resolve_installable] also returns the declared program path.
    App(Option<&'a str>),
}

/// An evaluated installable. This describes a build and never executes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInstallable {
    /// The selected derivation and its complete build graph.
    pub closure: FlakeClosure,
    /// Only present for [Installable::App]. An untrusted logical store path,
    /// with no guarantee that the file exists or is safe to run.
    pub program: Option<String>,
    /// Untrusted settings in `nixConfig` across the locked flakes.
    /// Only recognized setting names are reported, once each in sorted order.
    /// The values are never applied. Callers may warn about the ignored names.
    pub ignored_nix_config: Vec<&'static str>,
}

/// One derivation in a [FlakeClosure].
#[derive(Debug, Clone, PartialEq)]
pub struct ClosureDerivation {
    /// Output names and their full store paths, including fixed outputs.
    pub outputs: BTreeMap<String, String>,
    /// The derivation as `nix derivation show` (version 4) prints it.
    pub json: serde_json::Value,
}

/// A text store object generated by `builtins.toFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedText {
    /// Raw UTF-8 contents of the text object.
    pub contents: Vec<u8>,
    /// Direct store path references carried by the text object's string context.
    pub references: BTreeSet<String>,
}

/// A flake derivation and its complete build closure, as official Nix 2.36
/// computes it. A deep `.drvPath` dependency includes the referenced
/// recipes, all their outputs and their transitive sources. A reference
/// converted by `unsafeDiscardOutputDependency` lists the recipe as a
/// source without requesting its outputs. Recipes referenced as sources carry
/// their ATerms in [Self::source_derivations]; these logical identities do
/// not realise outputs or authorize a builder.
#[derive(Debug, Clone, PartialEq)]
pub struct FlakeClosure {
    /// The selected attribute, such as `packages.x86_64-linux.default`,
    /// or `<drv-path>^<output>` for an intermediate import producer.
    pub attribute: String,
    /// The package's `.drv` store path.
    pub drv_path: String,
    /// The output `nix build` selects: the package's `outputName`, `out`
    /// when it has none, or for an app the output that holds its program.
    /// `None` when `outputName` is not a string or throws, so only a caller
    /// that names the output itself can use the package, as with Nix's
    /// `^out`. Also `None` for a development shell, which never reads it.
    pub output_name: Option<String>,
    /// Every derivation in the closure, including the package, by full
    /// `.drv` store path.
    pub derivations: BTreeMap<String, ClosureDerivation>,
    /// Every source store path an input derivation references, such as
    /// copied files, `builtins.toFile` text and whole flake inputs.
    pub sources: BTreeSet<String>,
    /// Canonical NARs from filtered sources, root flake subpaths and copies
    /// of locked inputs or imported outputs, keyed by their referenced store
    /// paths. A copy of a whole input has the input's archive, except that one
    /// over [LargeSource::MAX_NAR] is only in [Self::sources], under whatever
    /// name: take it from the input itself, which has the same NAR hash. A copy's
    /// links can leave its root, so stage it with
    /// [jdix_store::install_source_verbatim]. An imported
    /// symlink cannot be used as a standalone source. Use `builtins.path`
    /// to copy its target inside the verified output.
    pub generated_sources: BTreeMap<String, Vec<u8>>,
    /// Text store objects generated by `builtins.toFile`, keyed by their full
    /// store path. Kept separate from [Self::generated_sources] because text
    /// objects use the `text:` store-path hash domain rather than NAR hashes.
    pub generated_texts: BTreeMap<String, GeneratedText>,
    /// Real `.drv` recipe references carried by generated text sources
    /// (such as `builtins.toFile`), keyed by the generated source's full
    /// store path. Filtered copies and input copies are absent because they
    /// are reference-free even if their file contents mention a `.drv` path.
    pub generated_text_references: BTreeMap<String, BTreeSet<String>>,
    /// Evaluated ATerm text for `.drv` recipes referenced as plain sources
    /// (such as via `builtins.unsafeDiscardOutputDependency x.drvPath`), plus
    /// their recursive input `.drv` files, keyed by full `.drv` store path.
    /// Empty when no derivation references a `.drv` recipe among its sources.
    pub source_derivations: BTreeMap<String, String>,
    /// Logical output store paths read during evaluation, and the objects of
    /// their closures that it consulted, mapped to the `sha256:<base32>` NAR
    /// digest of the verified contents.
    /// Any build, substitution or runtime closure that requires one of these
    /// paths must match its evaluated digest. This is evaluation evidence,
    /// never part of a derivation hash.
    pub imported_outputs: BTreeMap<String, String>,
}

impl FlakeClosure {
    /// Construct a [FlakeClosure] with empty optional maps and sets.
    #[must_use]
    pub fn new(
        attribute: impl Into<String>,
        drv_path: impl Into<String>,
        derivations: BTreeMap<String, ClosureDerivation>,
    ) -> Self {
        Self {
            attribute: attribute.into(),
            drv_path: drv_path.into(),
            output_name: None,
            derivations,
            sources: BTreeSet::new(),
            generated_sources: BTreeMap::new(),
            generated_texts: BTreeMap::new(),
            generated_text_references: BTreeMap::new(),
            source_derivations: BTreeMap::new(),
            imported_outputs: BTreeMap::new(),
        }
    }

    /// Set [Self::output_name].
    #[must_use]
    pub fn with_output_name(mut self, output_name: Option<String>) -> Self {
        self.output_name = output_name;
        self
    }

    /// Set [Self::sources].
    #[must_use]
    pub fn with_sources(mut self, sources: BTreeSet<String>) -> Self {
        self.sources = sources;
        self
    }

    /// Set [Self::generated_sources].
    #[must_use]
    pub fn with_generated_sources(mut self, generated_sources: BTreeMap<String, Vec<u8>>) -> Self {
        self.generated_sources = generated_sources;
        self
    }

    /// Set [Self::generated_texts].
    #[must_use]
    pub fn with_generated_texts(
        mut self,
        generated_texts: BTreeMap<String, GeneratedText>,
    ) -> Self {
        self.generated_texts = generated_texts;
        self
    }

    /// Set [Self::generated_text_references].
    #[must_use]
    pub fn with_generated_text_references(
        mut self,
        generated_text_references: BTreeMap<String, BTreeSet<String>>,
    ) -> Self {
        self.generated_text_references = generated_text_references;
        self
    }

    /// Set [Self::source_derivations].
    #[must_use]
    pub fn with_source_derivations(mut self, source_derivations: BTreeMap<String, String>) -> Self {
        self.source_derivations = source_derivations;
        self
    }

    /// Set [Self::imported_outputs].
    #[must_use]
    pub fn with_imported_outputs(mut self, imported_outputs: BTreeMap<String, String>) -> Self {
        self.imported_outputs = imported_outputs;
        self
    }

    /// The package's own output paths.
    pub fn outputs(&self) -> &BTreeMap<String, String> {
        &self.derivations[&self.drv_path].outputs
    }

    /// A version 4 derivation graph document, keyed by `.drv` base names,
    /// as `nix derivation show --recursive` prints it. It covers the whole
    /// closure, including fixed-output and structured-attribute
    /// derivations that a local build graph may not accept.
    pub fn to_json(&self) -> serde_json::Value {
        let derivations = self
            .derivations
            .iter()
            .map(|(path, drv)| {
                let name = path.strip_prefix("/nix/store/").unwrap_or(path);
                (name.to_owned(), drv.json.clone())
            })
            .collect();
        // Passing the map to json! would serialize every cloned derivation again.
        let mut graph = serde_json::json!({ "version": 4 });
        graph["derivations"] = serde_json::Value::Object(derivations);
        graph.sort_all_objects();
        graph
    }
}

/// Evaluate the [Installable::Package] fragment of a locked flake and
/// return its complete derivation closure. Pass the empty string to
/// request the implicit default.
///
/// `root` is the root flake's directory as a verified archive, which Nix
/// would copy to the store. Its `flake.lock` must be exactly `lock`, as
/// Nix reads the lock from the root. Only a lock without inputs may be
/// absent from the root. Check this before downloading inputs. `inputs`
/// holds one archive per non-root lock label; each must match its node's
/// `narHash` and covers the whole repository even when `dir` selects a
/// subdirectory. As in Nix, `dir` only selects the entrypoint: code can
/// read any file of a verified archive through its `outPath`, but never
/// the host or an archive outside the lock. The caller must authenticate
/// the lock and root independently. Every flake's input declarations are
/// checked against the lock before any output is evaluated.
///
/// Each input is called as Nix's call-flake does: a flake is its outputs
/// updated with its `sourceInfo` (`outPath`, `narHash`, `rev`, `shortRev`,
/// `lastModified`, `lastModifiedDate` and `revCount` when locked) and with
/// `outPath`, `inputs`, `outputs`, `sourceInfo` and `_type`. A
/// `flake = false` input is its `sourceInfo` with `outPath`. The root has
/// only `outPath` and `narHash`, like a `path:` flake without
/// modification time. `import`, `builtins.readFile`, `pathExists` and
/// `readDir` accept an input, its `outPath` or a string below it.
/// When `lib.fileset` walks up to `/` with `dirOf`, appending the exact
/// original archive root restores the typed path. A literal `/.` or an
/// ancestor of another archive cannot grant access to that root.
/// `builtins.path` can also compute the store identity of a regular file
/// from its exact logical path in a verified archive. Such plain strings
/// support no filters, links, directory copies, reads or imports.
///
/// `builtins.fetchTree` can reuse a verified GitHub input by exact `owner`,
/// `repo` and full `rev` with `type = "github"`. An optional `narHash` must
/// match. The locked archive must have a timestamp and no revision count.
/// Missing or conflicting inputs and other fetch options fail without I/O.
/// Unlocked `fetchTree` and `fetchTarball` calls fail with Nix's pure
/// evaluation error. [resolve_installable_at_with_sources] can supply a
/// [LockedFetcher] for the locked ones.
///
/// `builtins.getFlake` accepts `github:OWNER/REPO/REV` with a full commit
/// and finds its tree as `fetchTree` does. The flake is called like a
/// locked input. If it has inputs, its own `flake.lock` must match their
/// declarations and pin each one to a GitHub commit, HTTPS tarball or HTTPS
/// file by NAR hash. They are all fetched before the flake is called. Its
/// `nixConfig` is never applied. It also accepts
/// `https://HOST/PATH?narHash=HASH`, a tarball pinned by its SRI hash, under
/// the same rules. A tarball's server may report a commit and a time that are
/// not known here, so a result that depends on them fails. The last form is
/// `path:STORE_PATH?narHash=HASH`. It must name the root of a locked input or
/// of a tree fetched during this evaluation, and the hash must be that tree's.
/// As in Nix, its `sourceInfo` has only an `outPath`. All forms can have a
/// `dir` parameter. Other references fail without I/O.
///
/// Evaluation uses the [Nixpkgs](crate::ArchiveProfile::Nixpkgs) limits
/// with larger shared budgets of 2,048 files, 3,072 lookup paths, 12 MiB
/// of source, 1,048,576 tokens and 512 times the usual work budget
/// (capped at `usize::MAX`) across all trees on one scoped worker.
/// Each `fromJSON` document and ordinary imported module may use up to
/// 3 MiB. Up to two larger modules may end in a flat set of static bindings,
/// including inside a let expression or a function argument such as
/// `makeScope scope (self: { ... })`. A let around it may bind further large
/// flat sets, as node2nix does for shared sources. They don't count as wrapper.
/// One of these sets has to be flat, and any other set must fit in the wrapper.
/// A dotted binding may extend a field of a flat set, which forces that field.
/// Each module has a separate allowance of 20 MiB and 2,097,152 tokens. Up to
/// 32,768 fields, 8,192 tokens per field or wrapper, 131,072 additional
/// identifiers, 131,072 free variable references and 131,072 tokens across all
/// forced fields are supported, shared by all flat sets of a module.
/// Files with the same bytes, as in two inputs that lock one nixpkgs revision,
/// share all of these and count as one module. When the allowances run out,
/// each further copy spends the ordinary aggregate byte budget, and so does
/// reading a file as text.
///
/// A verified `readFile` can index one catalog larger than 3 MiB and up to
/// three subsequent catalogs of 64 KiB to 3 MiB each, up to 8 MiB combined
/// outside the ordinary byte budget. Identical files share a catalog across
/// paths and trees. Each is a JSON object of up to 32
/// tables, with up to 40,960 object or string records across all catalogs
/// including overwritten entries. Table and record names may use 512 bytes.
/// All records are validated at read time. `fromJSON` on the same text
/// decodes records on demand, with 8 KiB per record and 1 MiB across all
/// forced records. Other files retain ordinary limits. Large closures
/// can require over 1 GiB of memory. Bound concurrent calls independently.
/// Unsupported built-ins and features fail
/// with an error naming them, wrapped in [Error::At] with the position of
/// the innermost failing binding when one is known.
pub fn flake_closure(
    lock: &str,
    root: &LargeSource<'_>,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    package: &str,
) -> Result<FlakeClosure> {
    installable_closure(lock, root, inputs, system, Installable::Package(package))
}

/// Evaluate a package, development shell or app with the same archive, lock,
/// authentication and resource requirements as [flake_closure]. Only
/// derivations with known closures are supported. No builder or shell hook
/// runs. The returned environment and commands are untrusted data.
pub fn installable_closure(
    lock: &str,
    root: &LargeSource<'_>,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
) -> Result<FlakeClosure> {
    Ok(resolve_installable(lock, root, inputs, system, installable)?.closure)
}

/// Like [installable_closure], also report ignored `nixConfig` settings
/// and the program selected for an app.
/// The program string must refer to a single known derivation output.
/// For a package fallback, select `bin/<name>` under the primary output
/// using `meta.mainProgram`, `pname` or the unversioned derivation name.
/// The same authentication requirements as [flake_closure] apply.
pub fn resolve_installable(
    lock: &str,
    root: &LargeSource<'_>,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
) -> Result<ResolvedInstallable> {
    resolve_installable_at(lock, root, "", inputs, system, installable)
}

/// Like [resolve_installable], select a flake in `root_dir` inside the complete
/// verified source archive. `root_dir` must be a canonical slash-separated path
/// relative to the source root, or empty. Every component names a directory
/// in the archive. The lock is bound to the selected
/// directory, while source identities are computed over the entire archive.
pub fn resolve_installable_at(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
) -> Result<ResolvedInstallable> {
    resolve_installable_at_with_git(lock, root, root_dir, inputs, system, installable, None)
}

/// Like [resolve_installable_at], with optional caller-authenticated Git
/// metadata. Revision fields describe the whole root archive, including when
/// `root_dir` selects a nested flake. The NAR still determines its store identity.
pub fn resolve_installable_at_with_git(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
    git: Option<&LocalGitRevision>,
) -> Result<ResolvedInstallable> {
    resolve_installable_at_with_sources(
        lock,
        root,
        root_dir,
        inputs,
        system,
        installable,
        SourceOptions {
            git,
            ..Default::default()
        },
    )
}

/// Like [resolve_installable_at_with_git], with opt-in non-flake
/// archives. The caller must authenticate every [FetchTree] independently.
/// An exact `fetchTree` request can read its entire archive, including from
/// transitive code. Extra trees cannot replace lock inputs, overlap an
/// existing pin for the same fetcher, or be selected by a plain store path. The root,
/// locked nodes, additional trees and imported outputs together may number
/// at most 512. Supplying an [ImportedOutput] explicitly authorizes the
/// evaluator to read that output for an exact derivation reference. With
/// [ImportedOutput::with_closure], an evaluation that has read the output can
/// also use `readFile`, `readDir`, `readFileType`, `pathExists` and `hashFile`
/// on the other objects of its runtime closure, through links or by their
/// store path. It can't import code by such a path.
/// An object costs work for each byte of its NAR when an evaluation first uses it.
/// Every output and closure object actually read is recorded in [FlakeClosure::imported_outputs]
/// with its verified NAR digest so realization can bind any reused output to
/// the exact bytes evaluation read.
///
/// With [SourceOptions::fetcher], a forced `fetchTree` of a full GitHub
/// commit or of an HTTPS tarball with a `narHash`, or a `fetchTarball`
/// with a `sha256`, that no verified tree matches goes to the fetcher. So do
/// the GitHub commit or HTTPS tarball with a `narHash` that `getFlake` names
/// and the inputs its `flake.lock` pins. The evaluator requires the fetcher to
/// report any requested hash, checks the NAR bytes against the reported hash,
/// and mounts the tree as `source`. Up to 512 trees can be fetched. Like extra
/// trees, they are reachable only through the values that the fetch returned,
/// or by `getFlake` with both their store path and hash.
///
/// Set [SourceOptions::profile] to [ClosureProfile::Nixpkgs] only if the
/// caller has budgeted for a larger evaluation. The evaluator never retries
/// with higher limits or selects a profile based on flake contents.
pub fn resolve_installable_at_with_sources(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
    options: SourceOptions<'_>,
) -> Result<ResolvedInstallable> {
    let none = BTreeMap::new();
    let inputs = AvailableInputs::new(inputs, &none);
    resolve_installable_with_available(lock, root, root_dir, inputs, system, installable, options)
}

/// Like [resolve_installable_at_with_sources], but go on without the inputs
/// that [AvailableInputs::unavailable] names unless evaluation needs one.
pub fn resolve_installable_with_available(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: AvailableInputs<'_>,
    system: &str,
    installable: Installable<'_>,
    options: SourceOptions<'_>,
) -> Result<ResolvedInstallable> {
    match evaluate_at::<false>(lock, root, root_dir, inputs, system, installable, options)? {
        EvaluationStep::Resolved(found) => Ok(found),
        EvaluationStep::NeedsOutput { reason, .. } => Err(reason),
    }
}

fn evaluate_at<const PLAN_IMPORTS: bool>(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: AvailableInputs<'_>,
    system: &str,
    installable: Installable<'_>,
    options: SourceOptions<'_>,
) -> Result<EvaluationStep> {
    let job = Job::Closure {
        installable,
        plan_imports: PLAN_IMPORTS,
    };
    match run_locked(lock, root, root_dir, inputs, system, job, options)? {
        (Outcome::Closure(found, imported_outputs), ignored_nix_config) => Ok(
            EvaluationStep::from_selection(*found, ignored_nix_config, imported_outputs),
        ),
        (Outcome::Printed(..), _) => unreachable!("a closure job prints nothing"),
    }
}

// Evaluation work on a checked lock graph.
enum Job<'r> {
    Closure {
        installable: Installable<'r>,
        plan_imports: bool,
    },
    Print(AttributeRequest<'r>),
}

impl Job<'_> {
    /// What evaluating this job is called in progress.
    fn label(&self) -> String {
        let fragment = |name: &Option<&str>| match name {
            Some(name) if !name.is_empty() => format!(" {name}"),
            _ => String::new(),
        };
        match self {
            Job::Closure { installable, .. } => match installable {
                Installable::Package("") => "evaluating the default package".into(),
                Installable::Package(name) => format!("evaluating {name}"),
                Installable::DevShell(name) => format!("evaluating dev shell{}", fragment(name)),
                Installable::App(name) => format!("evaluating app{}", fragment(name)),
            },
            Job::Print(request) => match request.attribute {
                Attribute::Fragment("") => "evaluating the default package".into(),
                Attribute::Fragment(name) => format!("evaluating {name}"),
                Attribute::Outputs => "evaluating flake outputs".into(),
            },
        }
    }
}

enum Outcome {
    Closure(Box<closure::Selection>, BTreeMap<String, String>),
    Printed(Option<String>, crate::Printed),
}

// Check the lock against the root and inputs, then run one job on a
// scoped worker. Also returns the ignored nixConfig setting names.
fn run_locked(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: AvailableInputs<'_>,
    system: &str,
    job: Job<'_>,
    options: SourceOptions<'_>,
) -> Result<(Outcome, Vec<&'static str>)> {
    let (resolved, _) = root
        .resolve(root_dir)
        .map_err(|_| Error::InvalidSourcePath)?;
    if resolved != root_dir {
        return Err(Error::InvalidSourcePath);
    }
    let prefix = if root_dir.is_empty() {
        String::new()
    } else {
        format!("{root_dir}/")
    };
    // Look up the one name rather than listing the directory, so a read
    // trace does not depend on the flake directory's other entries.
    let has_lock = match root.resolve_metered(&format!("{prefix}flake.lock"), false, |_| Ok(())) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return Err(Error::InvalidSourcePath),
    };
    let invalid = |err| Error::Inputs(Box::new(err));
    let expanded = options.git.and_then(|git| git.expanded_hash.as_deref());
    if options.archive && expanded.is_some() {
        return Err(Error::InvalidPackage("an archive has no Git submodules"));
    }
    if expanded.is_some_and(|hash| hash != root.nar_hash()) {
        return Err(Error::InvalidPackage("expanded Git source hash mismatch"));
    }
    let AvailableInputs {
        sources: inputs,
        unavailable,
        accept_replaced,
        separate,
        suggestions,
    } = inputs;
    let graph = locked_inputs::resolve_without(lock, unavailable).map_err(invalid)?;
    let withheld = locked_inputs::withheld(lock, unavailable).map_err(invalid)?;
    let kept = locked_inputs::kept_hashes(lock, withheld.keys()).map_err(invalid)?;
    let locks = |label: &String| graph.nodes.get(label).is_some_and(|n| n.source.is_some());
    // An archive below an unavailable input may be left out, no other.
    let missing = |label: &String| !inputs.contains_key(label) && !withheld.contains_key(label);
    if inputs
        .keys()
        .any(|label| !locks(label) || unavailable.contains_key(label))
        || graph
            .nodes
            .keys()
            .any(|label| locks(label) && missing(label))
    {
        return Err(invalid(locked_inputs::Error::SourceSet));
    }
    if options.overridden_inputs.is_empty() {
        match root.file_contents(&format!("{prefix}flake.lock")) {
            Ok(text) if text == Contents::from(lock.as_bytes()) => {}
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && !has_lock
                    && graph.nodes.len() == 1 => {}
            _ => return Err(Error::InvalidPackage("root flake.lock must equal the lock")),
        }
    }
    options.check(&graph)?;
    // The root is the first tree. Inputs follow in label order.
    let mut sources = vec![root];
    let mut trees = BTreeMap::from([(
        graph.root.clone(),
        (TreeId::archive(0), format!("{prefix}flake.nix")),
    )]);
    for (label, node) in &graph.nodes {
        if unavailable.contains_key(label) {
            continue;
        }
        let Some(pin) = &node.source else { continue };
        let Some(archive) = inputs.get(label) else {
            continue;
        };
        let file = pin.forge.is_file();
        if archive.nar_hash() != pin.nar_hash
            || !matches!(
                (file, archive.resolve("").map(|(_, entry)| entry)),
                (
                    true,
                    Ok(Entry::Regular {
                        executable: false,
                        ..
                    })
                ) | (false, Ok(Entry::Directory))
            )
        {
            return Err(invalid(locked_inputs::Error::InvalidSource(label.clone())));
        }
        // Mounting a tree lets any expression reach it by its store path,
        // so one whose pin was never compared with a declaration stays out.
        if withheld.contains_key(label) {
            continue;
        }
        let path = match pin.directory() {
            dir if dir.is_empty() => "flake.nix".into(),
            dir => format!("{dir}/flake.nix"),
        };
        trees.insert(label.clone(), (TreeId::archive(sources.len()), path));
        sources.push(archive);
    }
    let relative =
        relative::bind(&graph, root_dir, &sources, &withheld, &mut trees).map_err(invalid)?;
    let limits = options.profile.limits();
    let task = jdix_core::progress::Task::start(job.label());
    // Each output counts like a caller-supplied source, as in the check above.
    let realizable = match options.realizer {
        Some(_) => options.sources_left(&graph),
        None => 0,
    };
    let result = on_worker_realizing(&limits, options.realizer, |realize| {
        // Narrow each output's lifetime to that of the bundle.
        let realize = realize.map(|ask| {
            move |producer: FlakeClosure| {
                let output: ImportedOutput<'_> = ask(producer)?;
                Some(output)
            }
        });
        let (bundle, expr) = Bundle::from_archives_with_extras(
            "null",
            &sources,
            options.fetch_trees.iter().map(|tree| tree.archive),
            options.imports,
            &limits,
            (options.fetcher.is_some(), realizable),
        )?;
        let checked = locked_inputs::check_archives(
            lock,
            &bundle,
            &trees,
            if options.archive {
                locked_inputs::RootTree::Archive
            } else {
                locked_inputs::RootTree::Git {
                    submodules: expanded.is_some(),
                }
            },
            locked_inputs::Replaced {
                all: accept_replaced,
                overridden: options.overridden_inputs,
                separate: separate.is_some(),
            },
            unavailable,
        )
        .map_err(invalid)?;
        if let Some(separate) = separate {
            separate.add(checked.separate);
        }
        let mut nodes = BTreeMap::new();
        for (label, node) in &graph.nodes {
            if withheld.contains_key(label) {
                continue;
            }
            let (tree, _) = trees[label];
            // Nix gives a relative input the sourceInfo of its whole tree.
            let place = relative.get(label);
            let source = &graph.nodes[place.map_or(label, |place| &place.source)].source;
            let (dir, info) = match source {
                Some(pin) => (pin.directory(), source_info(pin)),
                None => {
                    let mut info = vec![("narHash", Meta::Text(root.nar_hash().to_owned()))];
                    if let Some(git) = options.git {
                        info.extend(git.source_fields(options.archive));
                    } else if let Some(time) = options.last_modified {
                        info.extend(modified_fields(time));
                    }
                    (root_dir.to_owned(), info)
                }
            };
            let dir = place.map_or(dir, |place| place.dir.clone());
            let display = relative::display(&graph, label, &relative, root_dir, &checked.spellings)
                .map_err(invalid)?;
            nodes.insert(
                label.clone(),
                LockedNode {
                    tree,
                    display,
                    pin: node.source.as_ref(),
                    flake: node.flake,
                    dir,
                    inputs: &node.inputs,
                    info,
                },
            );
        }
        let closure_inputs = closure::Inputs {
            nodes: &nodes,
            root: &graph.root,
            unavailable: &withheld,
            kept: &kept,
            archives: sources.len(),
            extras: options.fetch_trees,
            fetcher: options.fetcher,
            realize: realize.as_ref().map(|realize| realize as Realize<'_>),
            environment: options.environment,
            suggestions,
        };
        let (installable, plan_imports) = match job {
            Job::Closure {
                installable,
                plan_imports,
            } => (installable, plan_imports),
            Job::Print(request) => {
                // Nix parses an --apply function as its own «string».
                let apply = request
                    .apply
                    .map(|text| bundle.parse_expression(text, "«string»"))
                    .transpose()?;
                let printing = closure::Printing {
                    attribute: request.attribute,
                    apply: apply.as_ref(),
                    environment: request.environment.or(options.environment),
                    output: request.output,
                };
                let (attribute, value) =
                    closure::print(&bundle, &expr, closure_inputs, system, printing, &limits)?;
                return Ok((Outcome::Printed(attribute, value), checked.ignored));
            }
        };
        let result = closure::evaluate(
            &bundle,
            &expr,
            closure_inputs,
            system,
            installable,
            &limits,
            plan_imports,
        )?;
        let imported_outputs = bundle.take_read_outputs()?;
        Ok((
            Outcome::Closure(Box::new(result), imported_outputs),
            checked.ignored,
        ))
    });
    if result.is_ok() {
        task.finish();
    }
    result
}

// Revision metadata for a locked input.
pub(crate) fn source_info(pin: &locked_inputs::Source) -> Vec<(&'static str, Meta)> {
    // Stock Nix exposes rev only when the lock supplies it. The hash
    // in a GitHub tarball URL identifies the archive, not a metadata field.
    let mut info = if pin.forge == locked_inputs::Forge::GithubTarball || pin.rev.is_empty() {
        vec![("narHash", Meta::Text(pin.nar_hash.clone()))]
    } else {
        revision_fields(&pin.rev, &pin.nar_hash)
    };
    if matches!(
        pin.forge,
        locked_inputs::Forge::GithubGit | locked_inputs::Forge::Git
    ) {
        info.push(("submodules", Meta::Bool(pin.submodules)));
    }
    if let Some(time) = pin.last_modified {
        info.extend(modified_fields(time));
    }
    if let Some(count) = pin.rev_count {
        info.push(("revCount", Meta::Int(count.try_into().unwrap_or(i64::MAX))));
    }
    info
}

pub(crate) fn revision_fields(rev: &str, hash: &str) -> Vec<(&'static str, Meta)> {
    vec![
        ("narHash", Meta::Text(hash.to_owned())),
        ("rev", Meta::Text(rev.to_owned())),
        ("shortRev", Meta::Text(rev.chars().take(7).collect())),
    ]
}

pub(crate) fn modified_fields(time: u64) -> [(&'static str, Meta); 2] {
    [
        (
            "lastModified",
            Meta::Int(time.try_into().unwrap_or(i64::MAX)),
        ),
        ("lastModifiedDate", Meta::Text(timestamp(time))),
    ]
}

// UTC as %Y%m%d%H%M%S, from days since the epoch with the proleptic
// Gregorian calendar (Howard Hinnant's civil_from_days).
fn timestamp(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

fn with_graph<T>(
    root: &Files,
    lock: &str,
    archives: &BTreeMap<String, &VerifiedSource<'_>>,
    run: impl FnOnce(&Prepared<'_>) -> Result<T>,
) -> Result<T> {
    let invalid = |err| Error::Inputs(Box::new(err));
    let graph = locked_inputs::resolve(lock).map_err(invalid)?;
    if archives.len() != graph.nodes.len() - 1 || graph.has_relative_inputs() {
        return Err(invalid(locked_inputs::Error::SourceSet));
    }
    let mut budget = Budget {
        files: crate::bundle::MAX_FILES
            .checked_sub(root.len())
            .ok_or(Error::Limit)?,
        bytes: crate::parse::MAX_SOURCE,
        entries: 100_000,
        paths: 8 << 20,
    };
    for text in root.values() {
        budget.bytes = budget.bytes.checked_sub(text.len()).ok_or(Error::Limit)?;
    }
    let mut remaining = 64usize << 20;
    let mut inputs = BTreeMap::new();
    for (label, node) in &graph.nodes {
        let Some(pin) = &node.source else { continue };
        let archive = archives
            .get(label)
            .ok_or_else(|| invalid(locked_inputs::Error::SourceSet))?;
        if archive.nar_hash() != pin.nar_hash {
            return Err(invalid(locked_inputs::Error::InvalidSource(label.clone())));
        }
        remaining = remaining
            .checked_sub(archive.nar_size())
            .ok_or(Error::Limit)?;
        let files = budget
            .collect(archive, &pin.directory(), pin.forge.is_file())
            .map_err(|reason| {
                invalid(locked_inputs::at_node(
                    label,
                    locked_inputs::Error::Flake(Error::Unsupported(reason)),
                ))
            })?;
        inputs.insert(label.clone(), FlakeInput { source: pin, files });
    }
    let mut sources = Prepared::new(root, lock, &inputs).map_err(invalid)?;
    for (label, archive) in archives {
        sources
            .nar_hashes
            .insert(sources.trees[label], archive.nar_hash().to_owned());
    }
    run(&sources)
}

// Share the evaluator's limits across the root and all selected trees.
// Charge each file before copying its path or contents.
struct Budget {
    entries: usize,
    paths: usize,
    files: usize,
    bytes: usize,
}

impl Budget {
    fn charge_text<'a>(
        &mut self,
        contents: Contents<'a>,
    ) -> std::result::Result<&'a str, &'static str> {
        if self.files == 0 || contents.len() > self.bytes {
            return Err("combined source trees exceed evaluator limits");
        }
        self.files -= 1;
        self.bytes -= contents.len();
        let bytes = contents
            .bytes()
            .map_err(|_| "unreadable verified flake source")?;
        std::str::from_utf8(bytes).map_err(|_| "non-UTF-8 flake source")
    }

    fn collect(
        &mut self,
        source: &VerifiedSource<'_>,
        dir: &str,
        file: bool,
    ) -> std::result::Result<Files, &'static str> {
        let mut files = BTreeMap::new();
        // Include the separator so selecting sub/ cannot admit submarine/.
        let mut prefix = dir.to_owned();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        let mut found = false;
        for (path, entry) in source.entries() {
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or("source indexes exceed limits")?;
            self.paths = self
                .paths
                .checked_sub(path.len())
                .ok_or("source indexes exceed limits")?;
            if file {
                // Declaration-only checks never need to expose a file as a
                // virtual directory. Still enforce the same text budgets.
                let Entry::Regular {
                    contents,
                    executable: false,
                } = entry
                else {
                    return Err("expected a regular file NAR");
                };
                self.charge_text(contents)?;
                return Ok(files);
            }
            if path == dir.as_bytes() && matches!(entry, Entry::Directory) {
                found = true;
            }
            let Some(relative) = path.strip_prefix(prefix.as_bytes()) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let path = std::str::from_utf8(relative).map_err(|_| "invalid source path")?;
            // The canonical NAR decoder already rejects empty, dot and parent components.
            if path.len() > crate::bundle::MAX_PATH
                || !path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-._/".contains(&byte))
            {
                return Err("invalid evaluator source path");
            }
            match entry {
                Entry::Directory => {}
                Entry::Symlink { .. } => return Err("symlink in flake source"),
                Entry::Regular { contents, .. } => {
                    let text = self.charge_text(contents)?;
                    files.insert(path.to_owned(), text.to_owned());
                }
            }
        }
        if !found {
            return Err("missing source directory");
        }
        Ok(files)
    }
}
