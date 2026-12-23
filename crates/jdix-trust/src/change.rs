//! Changes that depend on what is recorded already, each in one step.
use super::store::{checked_root, file_name};
use super::{Answer, Contents, Error, Grant, Result, Revoke, TrustStore, project_id};
use std::path::{Path, PathBuf};

/// A change to what is recorded for a project; see [TrustStore::change].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// Trust the project. Like [TrustStore::set_answer] with [Answer::Trusted],
    /// but grants that were recorded for a project without an answer count from
    /// then on. After a no, nothing from before returns. It replaces a record that
    /// is damaged or can't be opened, but not one in a newer format.
    Trust,
    /// The same for a yes that nobody gave by naming the project, such as the
    /// answer to a question or a command typed in it: it ends [Answer::Revoked]
    /// but never [Answer::Declined].
    AllowAll,
    /// Record a single grant. This is no yes to the project. After
    /// [Answer::Revoked] it ends that no and starts anew with only this grant.
    /// It never ends [Answer::Declined]. After an error, a no still stands.
    Allow(Grant),
    /// Trust exactly these contents, like [TrustStore::trust_contents]. This
    /// ends any no, so it is for a user who names the project, and replaces a
    /// damaged record as [Change::Trust] does.
    Contents(Contents),
    /// The same for the answer to a question: it ends [Answer::Revoked] but
    /// never [Answer::Declined].
    AllowContents(Contents),
    /// Remove the grants this matches. To revoke the `project` grant of a
    /// project with a yes takes the whole answer back, as [Change::Untrust].
    Revoke(Revoke),
    /// Record [Answer::Revoked] and remove every grant.
    Untrust,
    /// Record [Answer::Declined] and remove every grant.
    Ignore,
}

/// What became of a [Change].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    Done(Changed),
    /// Nothing changed, since the project with this root is [Answer::Declined].
    Declined(PathBuf),
    /// Nothing changed, since the project has a no that this version doesn't
    /// understand, which might be [Answer::Declined].
    Unclear,
}

/// What a [Change] found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changed {
    before: Option<Answer>,
    had_file: bool,
    changed: bool,
    removed: usize,
}

impl Changed {
    /// The answer that stood just before. `None` also when the change replaced a
    /// record that can't be read.
    pub fn before(&self) -> Option<Answer> {
        self.before
    }

    /// Whether the project had a file with grants or a yes, readable or not.
    pub fn had_grants(&self) -> bool {
        self.had_file
    }

    /// Whether anything was written.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// How many grants [Change::Revoke] matched and removed.
    pub fn removed(&self) -> usize {
        self.removed
    }
}

impl TrustStore {
    /// Look at what is recorded for a project and change it, all while no
    /// other writer can. Use this rather than [TrustStore::answer] and another
    /// call: in between, another process can record a no, which the second call
    /// would undo.
    ///
    /// `around` is the root of a project whose [Answer::Declined] also stops a yes
    /// or a grant here, such as the Git repository around a source. `via` is as in
    /// [TrustStore::allow] for [Change::Allow], and as in
    /// [TrustStore::set_answer] otherwise.
    ///
    /// After an error the project is not trusted with more than before, and a
    /// no that stood still does. The one exception is a disk that fails after a
    /// file was replaced and then doesn't let it be put back. An earlier yes may
    /// still stand after a no that failed, as with [TrustStore::set_answer].
    ///
    /// Both roots are canonical, as [super::canonical_root] gives them, and need
    /// not exist any more. All but [Change::Revoke] create the store as needed.
    pub fn change(
        &self,
        root: &Path,
        around: Option<&Path>,
        change: Change,
        via: &str,
    ) -> Result<Outcome> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        // Before anything is written.
        let change = match change {
            Change::Allow(grant) => Change::Allow(grant.validate()?),
            change => change,
        };
        let create = !matches!(change, Change::Revoke(_));
        let Some(locked) = self.locked(create)? else {
            if create {
                return Err(Error::invalid("trust store could not be created"));
            }
            return Ok(Outcome::Done(Changed {
                before: None,
                had_file: false,
                changed: false,
                removed: 0,
            }));
        };
        // Readers take no lock, so they can be used here. What they find stays
        // so, as every writer of every release takes it.
        let no = matches!(change, Change::Untrust | Change::Ignore);
        let mut damaged = false;
        let before = match self.answer(&root) {
            // A no replaces whatever is there.
            Err(_) if no => None,
            // So does a yes in so many words, unless a newer version wrote it.
            // After this no, nothing from before can count.
            Err(e)
                if matches!(change, Change::Trust | Change::Contents(_))
                    && e.is_unreadable_record()
                    && !matches!(e, Error::UnknownFormat { .. }) =>
            {
                damaged = true;
                None
            }
            before => before?,
        };
        let yes_or_grant = matches!(
            change,
            Change::Trust
                | Change::AllowAll
                | Change::Allow(_)
                | Change::Contents(_)
                | Change::AllowContents(_)
        );
        if yes_or_grant
            && let Some(around) = around
            && self.answer(around)? == Some(Answer::Declined)
        {
            return Ok(Outcome::Declined(around.to_owned()));
        }
        if damaged {
            self.replace_damaged_in(&locked, &name, &root, via)?;
        }
        let mut done = Changed {
            before,
            had_file: locked.has_project(&name)?,
            changed: false,
            removed: 0,
        };
        let yes = matches!(before, Some(Answer::Trusted | Answer::ContentsOnly));
        done.changed = match change {
            Change::Trust => self.trust_in(&locked, &name, &root, via)?,
            Change::AllowAll => {
                if before == Some(Answer::Declined) {
                    return Ok(Outcome::Declined(root.into_owned()));
                }
                if before == Some(Answer::Revoked) && !self.clear_no_in(&locked, &name, &root)? {
                    return Ok(Outcome::Unclear);
                }
                self.trust_in(&locked, &name, &root, via)?
            }
            Change::Allow(grant) => match before {
                Some(Answer::Declined) => return Ok(Outcome::Declined(root.into_owned())),
                Some(Answer::Revoked) => {
                    if !self.allow_anew_in(&locked, &name, &root, grant, via)? {
                        return Ok(Outcome::Unclear);
                    }
                    true
                }
                _ => self.allow_in(&locked, &name, &root, grant, via)?,
            },
            Change::Contents(new) => self.trust_contents_in(&locked, &name, &root, &new, via)?,
            Change::AllowContents(new) => {
                if before == Some(Answer::Declined) {
                    return Ok(Outcome::Declined(root.into_owned()));
                }
                if before == Some(Answer::Revoked) && !self.clear_no_in(&locked, &name, &root)? {
                    return Ok(Outcome::Unclear);
                }
                self.trust_contents_in(&locked, &name, &root, &new, via)?
            }
            Change::Revoke(Revoke::Grant(Grant::Project)) if yes => {
                done.removed = 1;
                self.record_no_in(&locked, &name, &root, Answer::Revoked, via)?
            }
            Change::Revoke(revoke) => {
                done.removed = self.revoke_in(&locked, &name, &root, &revoke)?;
                done.removed > 0
            }
            Change::Untrust => self.record_no_in(&locked, &name, &root, Answer::Revoked, via)?,
            Change::Ignore => self.record_no_in(&locked, &name, &root, Answer::Declined, via)?,
        };
        Ok(Outcome::Done(done))
    }
}
