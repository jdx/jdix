//! The answer to "is this project trusted?", which mise and jdix share.
//!
//! A yes is in the project file, where the `--untrust` of an older release
//! deletes it. A no is in a file of its own, where such a release doesn't. The
//! crate documentation has the format and its rules.
//!
//! Both files change under `v1/lock`. A no writes the refusal and then deletes
//! the project file; a yes writes the project file and then deletes the
//! refusal. A crash in between leaves the refusal, which wins. Readers take no
//! lock and look at the refusal last, so they can't miss a no that overtook
//! the yes they read.
use super::file::{Contents, OLD_VIA, Yes};
use super::store::{
    MAX_FILE, REFUSALS, checked_root, file_name, read_project, remove_refusal, replace_or_restore,
    rfc3339_utc, sys,
};
use super::{Entry, Error, Grant, ProjectGrants, Result, TrustStore, json, project_id};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The largest refusal file read or written.
const MAX_REFUSAL: u64 = 64 << 10;
const FORMAT: u64 = 1;

/// The recorded answer to whether a project is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Answer {
    /// The project's code may run, now and after it changes.
    Trusted,
    /// Not a yes to the project: only exact contents are trusted. Ask
    /// [TrustStore::contents_trusted].
    ContentsOnly,
    /// Never trust it and never ask. Only an explicit yes changes that.
    Declined,
    /// An earlier yes was taken back. Older records of a yes, in whatever
    /// tool, no longer count, but the user may be asked again.
    Revoked,
}

impl Answer {
    /// Whether the project's code may run whatever it is now. True only for
    /// [Answer::Trusted].
    pub fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }

    /// The `answer` in a refusal file; only a no has one.
    fn refusal_name(self) -> Option<&'static str> {
        match self {
            Self::Declined => Some("declined"),
            Self::Revoked => Some("revoked"),
            Self::Trusted | Self::ContentsOnly => None,
        }
    }
}

/// An [Answer] with what is recorded beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    answer: Answer,
    granted: Option<String>,
    via: Option<String>,
    not_understood: Option<PathBuf>,
}

impl Answered {
    pub fn answer(&self) -> Answer {
        self.answer
    }

    /// The tool and version that recorded the answer. For
    /// [Answer::ContentsOnly], the entry recorded last.
    ///
    /// `None` only for an [Answer::Revoked] that nobody recorded as such: it
    /// follows from a yes that lost its partner, or from a record that is
    /// damaged or not understood.
    pub fn via(&self) -> Option<&str> {
        self.via.as_deref()
    }

    /// When it was recorded (RFC 3339, UTC). `None` exactly when
    /// [Answered::via] is. Never compare it to decide which answer wins.
    pub fn granted(&self) -> Option<&str> {
        self.granted.as_deref()
    }

    /// The file with the record, if this version can't understand it: it is
    /// damaged, or a newer version wrote it. The answer is [Answer::Revoked]
    /// then, but it may have been [Answer::Declined]. So nothing but an explicit
    /// yes may trust the project: no typed command, no CI and no question.
    ///
    /// A record that can't even be opened is an error instead; see
    /// [Error::is_unreadable_record].
    pub fn not_understood(&self) -> Option<&Path> {
        self.not_understood.as_deref()
    }

    /// The no for a yes that isn't one any more.
    fn unclear() -> Self {
        Self {
            answer: Answer::Revoked,
            granted: None,
            via: None,
            not_understood: None,
        }
    }

    /// The no that a record which can't be understood stands for.
    fn from_damaged(file: PathBuf) -> Self {
        Self {
            not_understood: Some(file),
            ..Self::unclear()
        }
    }

    fn from_entry(answer: Answer, entry: &Entry) -> Self {
        Self {
            answer,
            granted: entry.granted().map(str::to_owned),
            via: entry.via().map(str::to_owned),
            not_understood: None,
        }
    }
}

/// What a reader found.
enum Found {
    /// A refusal. Nothing in the project file counts.
    Refused(Answered),
    Open(Option<ProjectGrants>),
}

impl TrustStore {
    /// The answer recorded for the project in exactly this directory, or
    /// `None` when there is none. A parent's or child's answer never counts.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    ///
    /// Takes no lock and can be called at each use. Don't keep the answer in
    /// a cache on disk. On any error the project is not trusted; see
    /// [Error::is_unreadable_record].
    pub fn answer(&self, root: &Path) -> Result<Option<Answer>> {
        Ok(self.answered(root)?.map(|a| a.answer))
    }

    /// [TrustStore::answer] with when and by what it was recorded.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    pub fn answered(&self, root: &Path) -> Result<Option<Answered>> {
        let project = match self.find(root)? {
            Found::Refused(no) => return Ok(Some(no)),
            Found::Open(None) => return Ok(None),
            Found::Open(Some(project)) => project,
        };
        Ok(match project.yes() {
            Yes::Nothing => None,
            Yes::Trusted(entry) => Some(Answered::from_entry(Answer::Trusted, entry)),
            Yes::ContentsOnly(entry) => Some(Answered::from_entry(Answer::ContentsOnly, entry)),
            Yes::Broken if project.is_understood() => Some(Answered::unclear()),
            Yes::Broken => Some(Answered::from_damaged(self.project_file(root)?)),
        })
    }

    /// Record an answer, with the current time as `granted` and `via` (such as
    /// `jdix 1.4.0`). Creates the store as needed. Returns false, writing
    /// nothing, when it was recorded already.
    ///
    /// - [Answer::Trusted] also records the `project` grant. Beside a standing
    ///   `project` grant it leaves other grants as they are. Without one, or
    ///   when the file shows a yes that was taken back, they counted for
    ///   nothing, and are removed rather than brought back. It ends
    ///   a refusal, and then starts from an empty project file, so that nothing
    ///   from before comes back; entries of unknown kinds go as well. `via`
    ///   must not be `jdix trust`, which older releases write.
    /// - [Answer::ContentsOnly] is an error; see [TrustStore::trust_contents].
    /// - [Answer::Declined] and [Answer::Revoked] delete the project file, and
    ///   with it every grant, unknown kinds included. When the refusal can't be
    ///   written, as on a full disk, the project file is deleted all the same,
    ///   unless it already shows a yes that was taken back.
    ///
    /// An error leaves no more trusted than before: a no that a yes would have
    /// ended still stands. The one exception is a disk that fails after a file
    /// was replaced and then doesn't let it be put back. But **an earlier yes may still stand** after a
    /// no that failed. Report the error, and don't tell the user that the
    /// project is no longer trusted. Calling this again is safe.
    /// Whether the user said so is the caller's job. Record a yes only from an
    /// explicit command, a prompt or a command typed on a terminal, never from
    /// CI or a setting, and not for another account's project unless asked.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. To take
    /// trust back from a project that is gone, pass the canonical path it had:
    /// no function of the store looks at the project itself.
    pub fn set_answer(&self, root: &Path, answer: Answer, via: &str) -> Result<bool> {
        match (answer, answer.refusal_name()) {
            (Answer::Trusted, _) => {
                self.record_yes(root, via, |project, granted| project.trust(granted, via))
            }
            (_, Some(_)) => {
                let root = checked_root(root)?;
                let name = file_name(&project_id(&root)?);
                let Some(locked) = self.locked(true)? else {
                    return Err(Error::invalid("trust store could not be created"));
                };
                self.record_no_in(&locked, &name, &root, answer, via)
            }
            (_, None) => Err(Error::invalid(
                "a yes to exact contents needs those contents; use trust_contents",
            )),
        }
    }

    /// Forget that the project is [Answer::Revoked], so that it has no answer.
    /// This is for a caller whose own trust, not recorded here, follows a
    /// revocation. Returns whether there was something to forget.
    ///
    /// Never clears [Answer::Declined], nor a record this version doesn't
    /// understand: that might be one. Grants that the revocation took along go
    /// as well, and there is no answer afterwards.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    pub fn clear_revoked(&self, root: &Path) -> Result<bool> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        // A refusal can stand in a store without a projects directory.
        let create = self.read_refusal(&root)?.is_some();
        let Some(locked) = self.locked(create)? else {
            return Ok(false);
        };
        self.clear_revoked_in(&locked, &name, &root)
    }

    /// [TrustStore::clear_revoked] with the lock held.
    pub(super) fn clear_revoked_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
    ) -> Result<bool> {
        if let Some(refusals) = locked.refusals(self, false)?
            && let Some(bytes) = sys::read_in(&refusals, name, MAX_REFUSAL)?
        {
            if parse_refusal(root, &bytes).is_none_or(|no| no.answer != Answer::Revoked) {
                return Ok(false);
            }
            // Finish the no first, if a crash kept it from deleting the yes.
            sys::remove(&locked.projects, name)?;
            step()?;
            return remove_refusal(&refusals, name, MAX_REFUSAL);
        }
        let Some(mut project) = read_project(locked, name, root)? else {
            self.settle(locked)?;
            return Ok(false);
        };
        if !project.clear_broken() {
            self.settle(locked)?;
            return Ok(false);
        }
        replace_or_restore(&locked.projects, name, &project.to_bytes()?, MAX_FILE)?;
        Ok(true)
    }

    /// End [Answer::Revoked] with a single grant, with the lock held, and
    /// without anything from before. The grant is on disk before the no goes.
    /// Returns false, changing nothing, for a no that
    /// [TrustStore::clear_revoked] doesn't clear either.
    pub(super) fn allow_anew_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        grant: Grant,
        via: &str,
    ) -> Result<bool> {
        let refusals = match locked.refusals(self, false)? {
            Some(refusals) => sys::read_in(&refusals, name, MAX_REFUSAL)?.map(|no| (refusals, no)),
            None => None,
        };
        let mut project = match &refusals {
            Some((_, no)) => {
                if parse_refusal(root, no).is_none_or(|no| no.answer != Answer::Revoked) {
                    return Ok(false);
                }
                ProjectGrants::empty(root)
            }
            None => {
                let Some(mut project) = read_project(locked, name, root)? else {
                    return Ok(false);
                };
                if !project.clear_broken() {
                    return Ok(false);
                }
                project
            }
        };
        project.add(grant, rfc3339_utc(SystemTime::now()), via);
        replace_or_restore(&locked.projects, name, &project.to_bytes()?, MAX_FILE)?;
        step()?;
        if let Some((refusals, _)) = refusals {
            remove_refusal(&refusals, name, MAX_REFUSAL)?;
        }
        Ok(true)
    }

    /// [Answer::Declined] or [Answer::Revoked] when the project has a refusal
    /// file, without checking whose store this is. It can only say no.
    ///
    /// This is for a caller that can't use the store because another account
    /// owns it, such as root under `sudo -E`, and that has records of its own.
    /// `None` never means yes. On an error the caller can't tell whether there
    /// is a refusal, so it must trust nothing. A yes that a tool took back only
    /// by deleting it from the project file is not a refusal and isn't seen.
    ///
    /// The other account may control every component of the path. None from the
    /// trust directory down may be a link, only a regular file is read, up to
    /// 64 KiB, and an error names the path but nothing from the file. On
    /// Windows, see the crate documentation.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    pub fn refusal(&self, root: &Path) -> Result<Option<Answer>> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let bytes = sys::read_unowned(self, &name, MAX_REFUSAL)?;
        Ok(bytes.map(|bytes| parse_refusal(&root, &bytes).map_or(Answer::Revoked, |no| no.answer)))
    }

    /// Record a yes to exact contents: `flake` is its directory relative to
    /// the root (`.` for the root) and `sha256` the digest of what would run,
    /// as the caller defines it. It replaces the digest recorded for the same
    /// flake and attribute and leaves those of others. Like
    /// [Answer::Trusted], it records the `project` grant if needed, ends a
    /// refusal and brings nothing back that was taken back before.
    /// Returns false, writing nothing, when it was recorded already. The rules
    /// for `via` and for whose yes counts are those of
    /// [TrustStore::set_answer].
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    pub fn trust_contents(
        &self,
        root: &Path,
        flake: &str,
        attribute: &str,
        sha256: &str,
        via: &str,
    ) -> Result<bool> {
        let new = Contents::new(flake, attribute, sha256)?;
        self.record_yes(root, via, |project, granted| {
            project.trust_contents(&new, granted, via)
        })
    }

    /// Whether these exact contents have a yes, and the project has no
    /// refusal. A yes to the whole project doesn't count here.
    ///
    /// `root` is a canonical root, as [super::canonical_root] gives it. It need
    /// not exist any more.
    pub fn contents_trusted(
        &self,
        root: &Path,
        flake: &str,
        attribute: &str,
        sha256: &str,
    ) -> Result<bool> {
        let wanted = Contents::new(flake, attribute, sha256)?;
        Ok(match self.find(root)? {
            Found::Open(Some(project)) => project.has_contents(&wanted),
            Found::Open(None) | Found::Refused(_) => false,
        })
    }

    fn find(&self, root: &Path) -> Result<Found> {
        let root = checked_root(root)?;
        // A yes that a crash left beside a refusal never counts, not even for
        // a reader that sees the refusal go because of a new answer.
        let refusal = self.read_refusal(&root);
        if refusal.as_ref().is_err_and(Error::is_foreign_owner)
            && let Err(e) = self.show(&root)
            && !e.is_foreign_owner()
        {
            // Not only the owner is wrong.
            return Err(e);
        }
        if let Some(no) = refusal? {
            return Ok(Found::Refused(no));
        }
        let mut project = self.show(&root);
        step()?;
        if let Some(no) = self.read_refusal(&root)? {
            return Ok(Found::Refused(no));
        }
        if matches!(project, Ok(None)) {
            // A no that removed the file and a yes that ended the no can both
            // have come since the first look, and then something was recorded
            // all the time.
            project = self.show(&root);
            if let Some(no) = self.read_refusal(&root)? {
                return Ok(Found::Refused(no));
            }
        }
        Ok(Found::Open(project?))
    }

    fn read_refusal(&self, root: &Path) -> Result<Option<Answered>> {
        let name = file_name(&project_id(root)?);
        let bytes = sys::read(self, REFUSALS, &name)?;
        // Any file in the refusal's place is a no.
        Ok(bytes.map(|bytes| {
            parse_refusal(root, &bytes).unwrap_or_else(|| {
                Answered::from_damaged(self.dir().join("v1").join(REFUSALS).join(name))
            })
        }))
    }

    /// `record` changes the project's grants, and returns false when the yes
    /// is there already.
    fn record_yes(
        &self,
        root: &Path,
        via: &str,
        record: impl FnOnce(&mut ProjectGrants, &str) -> bool,
    ) -> Result<bool> {
        check_via(via)?;
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = self.locked(true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        self.record_yes_in(&locked, &name, &root, false, record)
    }

    /// Trust the project with the lock held, and let grants count that no
    /// `project` grant stood beside, unless there was a no.
    pub(super) fn trust_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        via: &str,
        anew: bool,
    ) -> Result<bool> {
        check_via(via)?;
        self.record_yes_in(locked, name, root, anew, |project, granted| {
            if matches!(project.yes(), Yes::Nothing) {
                // Gives way to the one of the yes.
                project.add(Grant::Project, granted.to_owned(), OLD_VIA);
            }
            project.trust(granted, via)
        })
    }

    /// Trust exact contents with the lock held.
    pub(super) fn trust_contents_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        new: &Contents,
        via: &str,
        anew: bool,
    ) -> Result<bool> {
        check_via(via)?;
        self.record_yes_in(locked, name, root, anew, |project, granted| {
            project.trust_contents(new, granted, via)
        })
    }

    /// Whether the [Answer::Revoked] that stands is one that this version
    /// understands, from its refusal file or from the project's own.
    pub(super) fn clear_no_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
    ) -> Result<bool> {
        let no = match locked.refusals(self, false)? {
            Some(refusals) => sys::read_in(&refusals, name, MAX_REFUSAL)?,
            None => None,
        };
        if let Some(no) = no {
            return Ok(parse_refusal(root, &no).is_some_and(|no| no.answer == Answer::Revoked));
        }
        // As in [Self::allow_anew_in].
        Ok(read_project(locked, name, root)?.is_some_and(|mut project| project.clear_broken()))
    }

    /// `anew` is for an explicit yes where the record can't be read: nothing in
    /// the project file counts then, and the yes replaces it in one step. Until
    /// then the damaged file stays, as nothing else says that there may have been
    /// a lasting no.
    fn record_yes_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        anew: bool,
        record: impl FnOnce(&mut ProjectGrants, &str) -> bool,
    ) -> Result<bool> {
        let refusals = match locked.refusals(self, false)? {
            Some(refusals) if sys::exists(&refusals, name)? => Some(refusals),
            _ => None,
        };
        // Nothing in the file counted beside a refusal, and it must not start
        // to when the refusal goes.
        let old = match refusals {
            Some(_) => None,
            None if anew => None,
            None => read_project(locked, name, root)?,
        };
        let mut project = old.unwrap_or_else(|| ProjectGrants::empty(root));
        if project.has_unknown_fields() {
            return Err(Error::malformed(
                locked.projects.path.join(name),
                "it has a field this version does not know, so no yes in it would count",
            ));
        }
        if !record(&mut project, &rfc3339_utc(SystemTime::now())) && refusals.is_none() {
            self.settle(locked)?;
            return Ok(false);
        }
        replace_or_restore(&locked.projects, name, &project.to_bytes()?, MAX_FILE)?;
        step()?;
        if let Some(refusals) = refusals {
            remove_refusal(&refusals, name, MAX_REFUSAL)?;
        }
        Ok(true)
    }

    /// Record a no with the lock held.
    pub(super) fn record_no_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        answer: Answer,
        via: &str,
    ) -> Result<bool> {
        let Some(answer_name) = answer.refusal_name() else {
            return Err(Error::invalid("a yes is not a refusal"));
        };
        // Beside a no nothing in the project file counts, so it goes first:
        // when that fails, the stricter of two noes must still stand.
        let cleaned = match locked.refusals(self, false) {
            Ok(Some(refusals)) if sys::exists(&refusals, name).unwrap_or(false) => {
                Some(sys::remove(&locked.projects, name)?)
            }
            _ => None,
        };
        let written = match self.write_refusal(locked, name, root, answer, answer_name, via) {
            Ok(written) => written,
            Err(e) => return Err(self.take_back_only(locked, name, root, e)),
        };
        step()?;
        let removed = match cleaned {
            Some(removed) => removed,
            None => sys::remove(&locked.projects, name)?,
        };
        Ok(written || removed)
    }

    /// Returns false when that refusal is there already. It is on disk either
    /// way, also when an earlier call failed to make sure of that.
    fn write_refusal(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        answer: Answer,
        answer_name: &str,
        via: &str,
    ) -> Result<bool> {
        let Some(refusals) = locked.refusals(self, true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        // One that can't be read is replaced.
        let recorded = sys::read_in(&refusals, name, MAX_REFUSAL)
            .ok()
            .flatten()
            .and_then(|bytes| parse_refusal(root, &bytes))
            .is_some_and(|no| no.answer == answer);
        if recorded {
            sys::sync(&refusals)?;
        } else {
            let bytes = refusal_bytes(root, answer_name, via)?;
            if sys::exists(&refusals, name)? {
                replace_or_restore(&refusals, name, &bytes, MAX_REFUSAL)?;
            } else {
                // A new one stays, whatever fails.
                sys::replace(&refusals, name, &bytes, MAX_REFUSAL)?;
            }
        }
        Ok(!recorded)
    }

    /// Take a yes back although `failed` kept the refusal from being written.
    /// Returns the error to report.
    fn take_back_only(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        failed: Error,
    ) -> Error {
        match read_project(locked, name, root) {
            // Without a refusal, a project file that shows a yes taken back is
            // the only no there is.
            Ok(Some(project)) if matches!(project.yes(), Yes::Broken) => return failed,
            // Nor does anything else show then that nobody may trust it unasked.
            Err(e) if e.is_unreadable_record() => {
                let path = locked.projects.path.join(name);
                let text = format!(
                    "it can't be read and stays as it is, as no refusal was recorded: {failed}"
                );
                return Error::io(path, std::io::Error::other(text));
            }
            _ => {}
        }
        let Err(e) = sys::remove(&locked.projects, name) else {
            return failed;
        };
        if matches!(self.read_refusal(root), Ok(Some(_))) {
            // An older no stands, so the yes doesn't.
            return failed;
        }
        let path = locked.projects.path.join(name);
        let text =
            format!("an earlier yes may still stand: {e}; and no refusal was recorded: {failed}");
        Error::io(path, std::io::Error::other(text))
    }

    /// [TrustStore::untrust] with the lock held.
    pub(super) fn delete_project(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
    ) -> Result<bool> {
        let taken_back = read_project(locked, name, root)
            .is_ok_and(|p| p.is_some_and(|p| matches!(p.yes(), Yes::Broken)));
        if taken_back && self.read_refusal(root)?.is_none() {
            let (answer, via) = (
                Answer::Revoked,
                concat!("jdix-trust ", env!("CARGO_PKG_VERSION")),
            );
            self.write_refusal(locked, name, root, answer, "revoked", via)?;
        }
        sys::remove(&locked.projects, name)
    }

    /// Make sure of what an earlier call changed, before this one says that
    /// there is nothing to do: that call may have failed to.
    fn settle(&self, locked: &sys::Locked) -> Result<()> {
        sys::sync(&locked.projects)?;
        if let Some(refusals) = locked.refusals(self, false)? {
            sys::sync(&refusals)?;
        }
        Ok(())
    }
}

/// Refuse the `via` of older releases for a yes.
fn check_via(via: &str) -> Result<()> {
    if via == OLD_VIA {
        return Err(Error::invalid(format!(
            "a yes can't be recorded via {OLD_VIA:?}: older releases write that"
        )));
    }
    Ok(())
}

fn refusal_bytes(root: &Path, answer: &str, via: &str) -> Result<Vec<u8>> {
    let root = root
        .to_str()
        .ok_or_else(|| Error::invalid("project root is not UTF-8"))?;
    let mut top = Map::new();
    top.insert("format".into(), FORMAT.into());
    top.insert("root".into(), root.into());
    top.insert("answer".into(), answer.into());
    top.insert("granted".into(), rfc3339_utc(SystemTime::now()).into());
    top.insert("via".into(), via.into());
    let mut top = Value::Object(top);
    // Sorted also if a crate of the program enables `preserve_order`.
    top.sort_all_objects();
    let mut bytes = serde_json::to_vec_pretty(&top).map_err(|e| Error::invalid(e.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// The refusal in `bytes`, or `None` for anything but one that this version
/// understands completely.
fn parse_refusal(root: &Path, bytes: &[u8]) -> Option<Answered> {
    if bytes.len() as u64 > MAX_REFUSAL {
        return None;
    }
    let Ok(Value::Object(top)) = json::parse(bytes) else {
        return None;
    };
    let text = |key: &str| top.get(key).and_then(Value::as_str);
    let answer = match text("answer")? {
        "declined" => Answer::Declined,
        "revoked" => Answer::Revoked,
        _ => return None,
    };
    let understood = top.len() == 5
        && top.get("format").and_then(Value::as_u64) == Some(FORMAT)
        && text("root") == root.to_str();
    understood.then_some(Answered {
        answer,
        granted: Some(text("granted")?.to_owned()),
        via: Some(text("via")?.to_owned()),
        not_understood: None,
    })
}

#[cfg(test)]
type Step = Box<dyn FnOnce() -> Result<()>>;

#[cfg(test)]
thread_local! {
    /// What a test puts between two steps of the next call on this thread: a
    /// crash, or another process that comes in between.
    pub(super) static STEP: std::cell::RefCell<Option<Step>> =
        const { std::cell::RefCell::new(None) };
}

/// The point between the two files that a call reads or writes.
fn step() -> Result<()> {
    #[cfg(test)]
    if let Some(step) = STEP.take() {
        return step();
    }
    Ok(())
}
