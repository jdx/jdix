//! A project's trust file and matching against its grants.
use super::grant::{module_matches, normalize_flake, sha256_pin};
use super::{Error, Grant, NixConfig, Result, Revoke};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The only format this version reads and writes.
const FORMAT: u64 = 1;

/// One recorded grant with its `granted` time and `via`, or a grant of a kind
/// this version does not know, kept as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    kind: String,
    grant: Option<Grant>,
    raw: Map<String, Value>,
}

impl Entry {
    fn new(grant: Grant, granted: String, via: &str) -> Self {
        let mut raw = grant.to_json();
        raw.insert("granted".into(), granted.into());
        raw.insert("via".into(), via.into());
        Self {
            kind: grant.kind().to_owned(),
            grant: Some(grant),
            raw,
        }
    }

    /// The `kind` as written, known or not.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The grant, or `None` for a kind this version does not know. Unknown
    /// kinds match nothing.
    pub fn grant(&self) -> Option<&Grant> {
        self.grant.as_ref()
    }

    /// When the grant was recorded (RFC 3339, UTC). Informational only.
    pub fn granted(&self) -> Option<&str> {
        self.raw.get("granted").and_then(Value::as_str)
    }

    /// The tool and version that recorded it. Informational only.
    pub fn via(&self) -> Option<&str> {
        self.raw.get("via").and_then(Value::as_str)
    }

    /// The entry's JSON object as stored, for showing unknown kinds.
    pub fn raw(&self) -> &Map<String, Value> {
        &self.raw
    }
}

/// A project's grants, as read from its trust file.
///
/// The matchers return the grants a request relies on, for
/// [super::grants_digest]; add [ProjectGrants::project] to them. Every
/// matcher except `project` returns nothing unless the project has an
/// explicit `project` grant.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectGrants {
    root: PathBuf,
    /// Top-level fields other than `format`, `root` and `grants`, kept on
    /// rewrite.
    extra: Map<String, Value>,
    entries: Vec<Entry>,
}

impl ProjectGrants {
    pub(super) fn empty(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            extra: Map::new(),
            entries: Vec::new(),
        }
    }

    /// The canonical project root the grants cover.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every entry in file order, unknown kinds included.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The grants of known kinds.
    pub fn grants(&self) -> impl Iterator<Item = &Grant> {
        self.entries.iter().filter_map(Entry::grant)
    }

    /// The explicit `project` grant. mise's implicit trust is not one.
    pub fn project(&self) -> Option<&Grant> {
        self.grants().find(|g| matches!(g, Grant::Project))
    }

    /// The grant for running the hook of `flake`'s `attribute` whose text has
    /// SHA-256 `sha256`. `flake` is relative to the root (`.` for the root)
    /// and is normalized like a recorded grant's.
    pub fn hook(&self, flake: &str, attribute: &str, sha256: &str) -> Option<&Grant> {
        self.project()?;
        let flake = normalize_flake(flake).ok()?;
        let sha256 = sha256_pin(sha256).ok()?;
        self.grants().find(|g| {
            matches!(g, Grant::Hook { flake: f, attribute: a, sha256: s }
                if *f == flake && a == attribute && *s == sha256)
        })
    }

    /// The `nix-config` grant that holds every substituter and key in
    /// `requested`.
    pub fn nix_config(&self, requested: &NixConfig) -> Option<&Grant> {
        self.project()?;
        self.grants()
            .find(|g| matches!(g, Grant::NixConfig(set) if set.covers(requested)))
    }

    /// The grants that allow a Go proxy fetch: the grant for
    /// `go_sum_sha256` when there is one, else a granted pattern for each of
    /// `modules` (which must not be empty). Write a module as `path@version`:
    /// a grant for one version does not match a path alone. The caller still checks each
    /// `module@version` against the list before fetching.
    pub fn go_proxy<S: AsRef<str>>(
        &self,
        go_sum_sha256: Option<&str>,
        modules: &[S],
    ) -> Option<Vec<&Grant>> {
        self.project()?;
        if let Some(digest) = go_sum_sha256.and_then(|d| sha256_pin(d).ok()) {
            let by_sum = self.grants().find(
                |g| matches!(g, Grant::GoProxySum { go_sum_sha256 } if *go_sum_sha256 == digest),
            );
            if let Some(grant) = by_sum {
                return Some(vec![grant]);
            }
        }
        if modules.is_empty() {
            return None;
        }
        let mut used: Vec<&Grant> = Vec::new();
        for module in modules {
            let grant = self.grants().find(|g| {
                matches!(g, Grant::GoProxyModule { pattern } if module_matches(pattern, module.as_ref()))
            })?;
            if !used.contains(&grant) {
                used.push(grant);
            }
        }
        Some(used)
    }

    /// The `env:<VAR>` grant for `name`, compared ASCII case-insensitively.
    pub fn env(&self, name: &str) -> Option<&Grant> {
        self.project()?;
        self.grants()
            .find(|g| matches!(g, Grant::Env { name: n } if n.eq_ignore_ascii_case(name)))
    }

    /// The names of every `env:<VAR>` grant, as recorded; empty without a
    /// `project` grant.
    pub fn env_names(&self) -> Vec<&str> {
        if self.project().is_none() {
            return Vec::new();
        }
        self.grants()
            .filter_map(|g| match g {
                Grant::Env { name } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Record a validated grant. Returns false, leaving the file as it is,
    /// when a grant with the same pin is already recorded. Otherwise the
    /// grants it replaces are removed (see [Grant::replaces]).
    pub(super) fn add(&mut self, grant: Grant, granted: String, via: &str) -> bool {
        if self.grants().any(|g| g.same_pin(&grant)) {
            return false;
        }
        self.entries
            .retain(|e| e.grant.as_ref().is_none_or(|old| !grant.replaces(old)));
        self.entries.push(Entry::new(grant, granted, via));
        true
    }

    /// Remove the known grants `revoke` matches. Returns how many.
    pub(super) fn remove(&mut self, revoke: &Revoke) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.grant.as_ref().is_none_or(|g| !revoke.matches(g)));
        before - self.entries.len()
    }

    /// Read a project file for `root` from `bytes`; `path` names it in
    /// errors.
    pub(super) fn parse(root: &Path, path: &Path, bytes: &[u8]) -> Result<Self> {
        let malformed = |reason: String| Error::malformed(path, reason);
        let value: Value = serde_json::from_slice(bytes).map_err(|e| malformed(e.to_string()))?;
        let Value::Object(mut top) = value else {
            return Err(malformed("not a JSON object".into()));
        };
        match top.get("format") {
            Some(Value::Number(n)) if n.as_u64() == Some(FORMAT) => {}
            other => {
                return Err(Error::UnknownFormat {
                    path: path.to_path_buf(),
                    format: other.map_or_else(|| "missing".to_owned(), Value::to_string),
                    written_by: writers(top.get("grants")),
                });
            }
        }
        top.remove("format");
        match top.remove("root") {
            Some(Value::String(r)) if root.to_str() == Some(r.as_str()) => {}
            Some(Value::String(r)) => {
                return Err(malformed(format!("it is for {r}, not {}", root.display())));
            }
            _ => return Err(malformed("missing root".into())),
        }
        let Some(Value::Array(grants)) = top.remove("grants") else {
            return Err(malformed("missing grants list".into()));
        };
        let mut entries = Vec::with_capacity(grants.len());
        for item in grants {
            let Value::Object(raw) = item else {
                return Err(malformed("a grant is not a JSON object".into()));
            };
            let Some(kind) = raw.get("kind").and_then(Value::as_str).map(str::to_owned) else {
                return Err(malformed("a grant has no kind".into()));
            };
            let grant = Grant::from_json(&kind, &raw).map_err(|e| malformed(e.to_string()))?;
            entries.push(Entry { kind, grant, raw });
        }
        Ok(Self {
            root: root.to_path_buf(),
            extra: top,
            entries,
        })
    }

    /// The file's bytes: pretty JSON with a trailing newline. Entries read
    /// from disk, unknown kinds included, are written back as they were.
    pub(super) fn to_bytes(&self) -> Result<Vec<u8>> {
        let root = self
            .root
            .to_str()
            .ok_or_else(|| Error::invalid("project root is not UTF-8"))?;
        let mut top = self.extra.clone();
        top.insert("format".into(), FORMAT.into());
        top.insert("root".into(), root.into());
        top.insert(
            "grants".into(),
            Value::Array(
                self.entries
                    .iter()
                    .map(|e| Value::Object(e.raw.clone()))
                    .collect(),
            ),
        );
        let mut bytes = serde_json::to_vec_pretty(&Value::Object(top))
            .map_err(|e| Error::invalid(e.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// The distinct `via` values in a grants list, for naming the writer of a
/// file in an unknown format.
fn writers(grants: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for via in grants
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("via").and_then(Value::as_str))
    {
        if !out.iter().any(|v| v == via) {
            out.push(via.to_owned());
        }
    }
    out
}
