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
use super::store::{MAX_FILE, REFUSALS, canonical_root, file_name, read_project, rfc3339_utc, sys};
use super::{Entry, Error, ProjectGrants, Result, TrustStore, project_id};
use serde_json::{Map, Value};
use std::path::Path;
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
    /// Only exact contents are trusted. Ask [TrustStore::contents_trusted].
    Contents,
    /// Never trust it and never ask. Only an explicit yes changes that.
    Declined,
    /// An earlier yes was taken back. Older records of a yes, in whatever
    /// tool, no longer count, but the user may be asked again.
    Revoked,
}

impl Answer {
    /// The `answer` in a refusal file; only a no has one.
    fn refusal_name(self) -> Option<&'static str> {
        match self {
            Self::Declined => Some("declined"),
            Self::Revoked => Some("revoked"),
            Self::Trusted | Self::Contents => None,
        }
    }
}

/// An [Answer] with what is recorded beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    answer: Answer,
    granted: Option<String>,
    via: Option<String>,
}

impl Answered {
    pub fn answer(&self) -> Answer {
        self.answer
    }

    /// The tool and version that recorded the answer. For
    /// [Answer::Contents], the entry recorded last.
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

    /// The no that a record which can't be understood stands for.
    fn unclear() -> Self {
        Self {
            answer: Answer::Revoked,
            granted: None,
            via: None,
        }
    }

    fn from_entry(answer: Answer, entry: &Entry) -> Self {
        Self {
            answer,
            granted: entry.granted().map(str::to_owned),
            via: entry.via().map(str::to_owned),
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
    /// Takes no lock and can be called at each use. Don't keep the answer in
    /// a cache on disk. On any error the project is not trusted; see
    /// [Error::is_unreadable_record].
    pub fn answer(&self, root: &Path) -> Result<Option<Answer>> {
        Ok(self.answered(root)?.map(|a| a.answer))
    }

    /// [TrustStore::answer] with when and by what it was recorded.
    pub fn answered(&self, root: &Path) -> Result<Option<Answered>> {
        let project = match self.find(root)? {
            Found::Refused(no) => return Ok(Some(no)),
            Found::Open(None) => return Ok(None),
            Found::Open(Some(project)) => project,
        };
        Ok(match project.yes() {
            Yes::Nothing => None,
            Yes::Trusted(entry) => Some(Answered::from_entry(Answer::Trusted, entry)),
            Yes::Contents(entry) => Some(Answered::from_entry(Answer::Contents, entry)),
            Yes::Broken => Some(Answered::unclear()),
        })
    }

    /// Record an answer, with the current time as `granted` and `via` (such as
    /// `jdix 1.4.0`). Creates the store as needed. Returns false, writing
    /// nothing, when it was recorded already.
    ///
    /// - [Answer::Trusted] also records the `project` grant. Beside a standing
    ///   `project` grant it leaves other grants as they are. Without one they
    ///   counted for nothing, and are removed rather than brought back. It ends
    ///   a refusal, and grants from before that don't come back either. `via`
    ///   must not be `jdix trust`, which older releases write.
    /// - [Answer::Declined] and [Answer::Revoked] delete the project file, and
    ///   with it every grant, unknown kinds included. On an error the refusal
    ///   may be recorded already, but no yes was.
    /// - [Answer::Contents] is an error; see [TrustStore::trust_contents].
    ///
    /// Whether the user said so is the caller's job. Record a yes only from an
    /// explicit command, a prompt or a command typed on a terminal, never from
    /// CI or a setting, and not for another account's project unless asked.
    pub fn set_answer(&self, root: &Path, answer: Answer, via: &str) -> Result<bool> {
        match (answer, answer.refusal_name()) {
            (Answer::Trusted, _) => {
                self.record_yes(root, via, |project, granted| project.trust(granted, via))
            }
            (_, Some(name)) => self.record_no(root, answer, name, via),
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
    pub fn clear_revoked(&self, root: &Path) -> Result<bool> {
        let root = canonical_root(root)?;
        let name = file_name(&project_id(&root)?);
        // A refusal can stand in a store without a projects directory.
        let create = self.read_refusal(&root)?.is_some();
        let Some(locked) = sys::lock(self, create)? else {
            return Ok(false);
        };
        if let Some(refusals) = locked.refusals(self, false)?
            && let Some(bytes) = sys::read_in(&refusals, &name, MAX_REFUSAL)?
        {
            if parse_refusal(&root, &bytes).is_none_or(|no| no.answer != Answer::Revoked) {
                return Ok(false);
            }
            // Finish the no first, if a crash kept it from deleting the yes.
            sys::remove(&locked.projects, &name)?;
            step()?;
            return sys::remove(&refusals, &name);
        }
        let Some(mut project) = read_project(&locked, &name, &root)? else {
            return Ok(false);
        };
        if !project.clear_broken() {
            return Ok(false);
        }
        sys::replace(&locked.projects, &name, &project.to_bytes()?, MAX_FILE)?;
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
    pub fn refusal(&self, root: &Path) -> Result<Option<Answer>> {
        let root = canonical_root(root)?;
        let name = file_name(&project_id(&root)?);
        let bytes = sys::read_unowned(self, &name, MAX_REFUSAL)?;
        Ok(bytes.map(|bytes| refusal_or_unclear(&root, &bytes).answer))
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
        let root = canonical_root(root)?;
        // A yes that a crash left beside a refusal never counts, not even for
        // a reader that sees the refusal go because of a new answer.
        if let Some(no) = self.read_refusal(&root)? {
            return Ok(Found::Refused(no));
        }
        let project = self.show(&root);
        step()?;
        if let Some(no) = self.read_refusal(&root)? {
            return Ok(Found::Refused(no));
        }
        Ok(Found::Open(project?))
    }

    fn read_refusal(&self, root: &Path) -> Result<Option<Answered>> {
        let name = file_name(&project_id(root)?);
        let bytes = sys::read(self, REFUSALS, &name)?;
        Ok(bytes.map(|bytes| refusal_or_unclear(root, &bytes)))
    }

    /// `record` changes the project's grants, and returns false when the yes
    /// is there already.
    fn record_yes(
        &self,
        root: &Path,
        via: &str,
        record: impl FnOnce(&mut ProjectGrants, &str) -> bool,
    ) -> Result<bool> {
        if via == OLD_VIA {
            return Err(Error::invalid(format!(
                "a yes can't be recorded via {OLD_VIA:?}: older releases write that"
            )));
        }
        let root = canonical_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = sys::lock(self, true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        let refusals = match locked.refusals(self, false)? {
            Some(refusals) if sys::exists(&refusals, &name)? => Some(refusals),
            _ => None,
        };
        // Nothing in the file counted beside a refusal, and it must not start
        // to when the refusal goes.
        let old = match refusals {
            Some(_) => None,
            None => read_project(&locked, &name, &root)?,
        };
        let mut project = old.unwrap_or_else(|| ProjectGrants::empty(&root));
        if project.has_unknown_fields() {
            return Err(Error::malformed(
                locked.projects.path.join(&name),
                "it has a field this version does not know, so no yes in it would count",
            ));
        }
        if !record(&mut project, &rfc3339_utc(SystemTime::now())) && refusals.is_none() {
            return Ok(false);
        }
        sys::replace(&locked.projects, &name, &project.to_bytes()?, MAX_FILE)?;
        step()?;
        if let Some(refusals) = refusals {
            sys::remove(&refusals, &name)?;
        }
        Ok(true)
    }

    fn record_no(&self, root: &Path, answer: Answer, answer_name: &str, via: &str) -> Result<bool> {
        let root = canonical_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = sys::lock(self, true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        let Some(refusals) = locked.refusals(self, true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        // One that can't be read is replaced.
        let recorded = sys::read_in(&refusals, &name, MAX_REFUSAL)
            .ok()
            .flatten()
            .and_then(|bytes| parse_refusal(&root, &bytes))
            .is_some_and(|no| no.answer == answer);
        if !recorded {
            let bytes = refusal_bytes(&root, answer_name, via)?;
            sys::replace(&refusals, &name, &bytes, MAX_REFUSAL)?;
        }
        step()?;
        let removed = sys::remove(&locked.projects, &name)?;
        Ok(!recorded || removed)
    }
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
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(top))
        .map_err(|e| Error::invalid(e.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Any file in the refusal's place is a no.
fn refusal_or_unclear(root: &Path, bytes: &[u8]) -> Answered {
    parse_refusal(root, bytes).unwrap_or_else(Answered::unclear)
}

/// The refusal in `bytes`, or `None` for anything but one that this version
/// understands completely.
fn parse_refusal(root: &Path, bytes: &[u8]) -> Option<Answered> {
    if bytes.len() as u64 > MAX_REFUSAL {
        return None;
    }
    let Ok(Value::Object(top)) = serde_json::from_slice(bytes) else {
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
