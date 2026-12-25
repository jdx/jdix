//! A project's trust file and matching against its grants.
use super::grant::{check_attribute, module_matches, normalize_flake, same_env_name, sha256_pin};
use super::{Error, Grant, NixConfig, Result, Revoke, json};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The only format this version reads and writes.
const FORMAT: u64 = 1;

/// The entry kind of a yes to the whole project, and its only answer.
const TRUST: &str = "trust";
const TRUSTED: &str = "trusted";
/// The entry kind of a yes to exact contents.
const CONTENTS: &str = "contents";
/// What jdix up to 1.3.0 writes as `via`, whatever it records. No yes may
/// have it, or such a release could give a yes its partner back.
pub(super) const OLD_VIA: &str = "jdix trust";

/// The yes in a project file.
pub(super) enum Yes<'a> {
    Nothing,
    /// To the whole project, by this `trust` entry.
    Trusted(&'a Entry),
    /// Only to exact contents; this is the entry recorded last.
    ContentsOnly(&'a Entry),
    /// A `trust` or `contents` entry that lost its partner, or a `trust` entry
    /// that isn't understood: the yes was taken back, or can't be told from
    /// that.
    Broken,
}

/// What a yes to exact contents is for, in normalized form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contents {
    flake: String,
    attribute: String,
    sha256: String,
}

impl Contents {
    /// The arguments are those of [super::TrustStore::trust_contents].
    pub fn new(flake: &str, attribute: &str, sha256: &str) -> Result<Self> {
        check_attribute(attribute)?;
        Ok(Self {
            flake: normalize_flake(flake)?,
            attribute: attribute.to_owned(),
            sha256: sha256_pin(sha256)?,
        })
    }
}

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

    fn of_kind(kind: &str, fields: &[(&str, &str)]) -> Self {
        let mut raw = Map::new();
        raw.insert("kind".into(), kind.into());
        for (key, value) in fields {
            raw.insert((*key).into(), (*value).into());
        }
        Self {
            kind: kind.to_owned(),
            grant: None,
            raw,
        }
    }

    /// Whether the entry has exactly these fields beside `kind`, all text.
    fn has_exactly(&self, fields: &[&str]) -> bool {
        self.raw.len() == fields.len() + 1
            && fields
                .iter()
                .all(|f| self.raw.get(*f).is_some_and(Value::is_string))
    }

    /// Whether this is a `trust` entry this version fully understands. It
    /// counts only with its partner.
    fn is_plain_yes(&self) -> bool {
        self.kind == TRUST
            && self.has_exactly(&["answer", "granted", "via"])
            && self.raw.get("answer").and_then(Value::as_str) == Some(TRUSTED)
    }

    /// What a `contents` entry this version fully understands approves.
    fn contents(&self) -> Option<Contents> {
        if self.kind != CONTENTS
            || !self.has_exactly(&["flake", "attribute", "sha256", "granted", "via"])
        {
            return None;
        }
        let text = |key: &str| self.raw.get(key).and_then(Value::as_str).unwrap_or("");
        let found = Contents::new(text("flake"), text("attribute"), text("sha256")).ok()?;
        // Not in normalized form: not written by this store.
        (found.flake == text("flake") && found.sha256 == text("sha256")).then_some(found)
    }

    /// The `kind` as written, known or not.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The grant, or `None` for a kind this version does not know. Unknown
    /// kinds match nothing. The kinds `trust` and `contents` are not grants
    /// either: [super::TrustStore::answer] reads them.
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
///
/// None of them knows whether the project is refused, since that is not in this
/// file. Ask [super::TrustStore::answer] first: grants can stand beside a no
/// when an older release recorded them after it.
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

    /// The `env:<VAR>` grant for `name`, compared as in [Grant::same_pin].
    pub fn env(&self, name: &str) -> Option<&Grant> {
        self.project()?;
        self.grants()
            .find(|g| matches!(g, Grant::Env { name: n } if same_env_name(n, name)))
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

    /// The yes this file holds. Whether it counts also depends on the refusal
    /// file.
    pub(super) fn yes(&self) -> Yes<'_> {
        let mut trusts = self.entries.iter().filter(|e| e.kind == TRUST);
        if let Some(trust) = trusts.next() {
            // More than one, or a field this version doesn't know, may mean
            // less than a yes.
            return if trusts.next().is_none() && self.extra.is_empty() && self.is_paired(trust) {
                Yes::Trusted(trust)
            } else {
                Yes::Broken
            };
        }
        if !self.contents_have_partner() {
            return Yes::Broken;
        }
        if !self.extra.is_empty() {
            return Yes::Nothing;
        }
        self.entries
            .iter()
            .rfind(|e| e.contents().is_some())
            .map_or(Yes::Nothing, Yes::ContentsOnly)
    }

    /// Whether `trust` is a yes with its partner: a `project` entry with the
    /// same `granted` and `via`. Releases before this entry kind can remove
    /// only the partner, and what they add in its place has [OLD_VIA].
    fn is_paired(&self, trust: &Entry) -> bool {
        trust.is_plain_yes()
            && trust.via() != Some(OLD_VIA)
            && self.entries.iter().any(|e| {
                e.grant == Some(Grant::Project)
                    && e.granted() == trust.granted()
                    && e.via() == trust.via()
            })
    }

    /// The place of the first `project` entry that isn't from an older release.
    fn new_project(&self) -> Option<usize> {
        self.entries.iter().position(|e| {
            e.grant == Some(Grant::Project)
                && e.granted().is_some()
                && e.via().is_some_and(|via| via != OLD_VIA)
        })
    }

    /// Whether the `contents` entries, if any, have their partner: one such
    /// `project` entry before all of them. They share it, so that a new
    /// approval doesn't end the others. Every release adds entries at the end,
    /// so a `project` grant given after the partner was taken back stands
    /// behind them. They stay then, as the trace of what was taken back.
    fn contents_have_partner(&self) -> bool {
        let first = self.entries.iter().position(|e| e.kind == CONTENTS);
        first.is_none_or(|first| self.new_project().is_some_and(|partner| partner < first))
    }

    /// Remove what a new yes or grant would bring back to life: a yes that was
    /// taken back, with every grant beside it, and grants that count for nothing
    /// because the `project` grant was taken back. A `project` grant that an
    /// older release added later doesn't tell which grants are from before.
    /// Entries of unknown kinds stay.
    fn drop_taken_back(&mut self) {
        let broken = matches!(self.yes(), Yes::Broken);
        if broken {
            self.entries
                .retain(|e| e.kind != TRUST && e.kind != CONTENTS);
        }
        if broken || self.project().is_none() {
            self.entries.retain(|e| e.grant.is_none());
        }
    }

    /// Whether a `project` entry with these values would be the partner of a
    /// `trust` entry.
    pub(super) fn would_pair(&self, granted: &str, via: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind == TRUST && e.granted() == Some(granted) && e.via() == Some(via))
    }

    /// Whether the file has a field this version doesn't know, so that no yes
    /// in it counts.
    pub(super) fn has_unknown_fields(&self) -> bool {
        !self.extra.is_empty()
    }

    /// Record a yes: a `trust` entry and its partner. Returns false when there
    /// is one already.
    pub(super) fn trust(&mut self, granted: &str, via: &str) -> bool {
        if matches!(self.yes(), Yes::Trusted(_)) {
            return false;
        }
        self.drop_taken_back();
        self.entries.retain(|e| e.grant != Some(Grant::Project));
        // First, since it is the partner of `contents` entries too.
        self.entries
            .insert(0, Entry::new(Grant::Project, granted.to_owned(), via));
        self.entries.push(Entry::of_kind(
            TRUST,
            &[("answer", TRUSTED), ("granted", granted), ("via", via)],
        ));
        true
    }

    /// Whether these exact contents have a yes.
    pub(super) fn has_contents(&self, wanted: &Contents) -> bool {
        self.extra.is_empty()
            && !matches!(self.yes(), Yes::Broken)
            && self
                .entries
                .iter()
                .any(|e| e.contents().as_ref() == Some(wanted))
    }

    /// Record a yes to exact contents, in place of an older one for the same
    /// flake and attribute, and the `project` entry it needs unless there is
    /// one. Returns false when nothing changed.
    pub(super) fn trust_contents(&mut self, new: &Contents, granted: &str, via: &str) -> bool {
        if self.has_contents(new) {
            return false;
        }
        self.drop_taken_back();
        self.entries.retain(|e| {
            e.contents()
                .is_none_or(|old| old.flake != new.flake || old.attribute != new.attribute)
        });
        if self.new_project().is_none() {
            self.entries.retain(|e| e.grant != Some(Grant::Project));
            self.entries
                .push(Entry::new(Grant::Project, granted.to_owned(), via));
        }
        self.entries.push(Entry::of_kind(
            CONTENTS,
            &[
                ("flake", &new.flake),
                ("attribute", &new.attribute),
                ("sha256", &new.sha256),
                ("granted", granted),
                ("via", via),
            ],
        ));
        true
    }

    /// Whether this version knows every field that can limit a yes.
    pub(super) fn is_understood(&self) -> bool {
        let unclear = |e: &Entry| e.kind == TRUST && !e.is_plain_yes();
        self.extra.is_empty() && !self.entries.iter().any(unclear)
    }

    /// Forget a yes that was taken back, with every grant beside it. When one `trust` entry does not count, none does, so none may be
    /// left to count alone, nor a `contents` entry beside it. A `trust` entry
    /// this version doesn't understand stays, and then everything does.
    /// Returns whether there was one to forget.
    pub(super) fn clear_broken(&mut self) -> bool {
        if !matches!(self.yes(), Yes::Broken) || !self.is_understood() {
            return false;
        }
        self.drop_taken_back();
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
        let value = json::parse(bytes).map_err(|e| malformed(e.to_string()))?;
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
        let mut top = Value::Object(top);
        // Sorted also if a crate of the program enables `preserve_order`.
        top.sort_all_objects();
        let mut bytes =
            serde_json::to_vec_pretty(&top).map_err(|e| Error::invalid(e.to_string()))?;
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
