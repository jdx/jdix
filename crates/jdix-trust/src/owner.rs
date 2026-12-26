//! Whether a project's files belong to the user.
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Why a project must not be trusted without asking; see [check_owner].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotOwned {
    path: PathBuf,
    why: Why,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Why {
    /// Another account, by its number or SID.
    Owner(String),
    #[cfg(not(target_os = "windows"))]
    Writable,
    Home,
    Unknown(String),
}

impl NotOwned {
    /// The file or directory that is the reason.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn new(path: &Path, why: Why) -> Self {
        Self {
            path: path.to_owned(),
            why,
        }
    }
}

/// The reason as a clause, such as `/src/app/flake.nix belongs to another
/// account (uid 1002)`. A path can have control characters: escape them before
/// this goes to a terminal.
impl fmt::Display for NotOwned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        match &self.why {
            Why::Owner(owner) => write!(f, "{path} belongs to another account ({owner})"),
            #[cfg(not(target_os = "windows"))]
            Why::Writable => write!(f, "other accounts can write to {path}"),
            Why::Home => write!(f, "{path} is or holds your home directory"),
            Why::Unknown(why) => write!(f, "nobody can tell whose {path} is ({why})"),
        }
    }
}

impl std::error::Error for NotOwned {}

/// Whether the project at `root` is the user's own. Call this before a yes that
/// nobody gave in so many words, as for a command typed in the project. An error
/// means: don't trust it, ask or refuse. It is no reason to ignore a yes that
/// the user did give.
///
/// It looks at `root`, its `.git` and `files`, which are paths below `root` or
/// absolute ones: all that the tool reads from the project before it runs its
/// code. For each it looks at every directory between `root` and the file. A
/// file that doesn't exist is skipped, so that a caller can name those that it
/// would read.
///
/// - Each must belong to the effective user, and no other account may write to
///   it. The user's private group may: their primary group, with their name and
///   without another member.
/// - A link must belong to the user as well as its target and every link on the
///   way there. Directories on the way that are outside of `root` may also
///   belong to the system's root account, and be sticky.
/// - Being sticky doesn't help if the file is missing behind a link: neither its
///   directory nor another one on the way there may let other accounts add
///   entries.
/// - A link that leads to nothing is skipped like a missing file if the first
///   name that is missing would be in `root` or in a directory below it, no
///   `..` follows, and the way there never leaves `root`, not even to come back.
///   Any other one is refused, as somebody else may be able to create its target.
/// - `root` must not be `/`, the `home` directory or one above it: a project
///   there, such as dotfiles in Git, would cover everything the user has.
/// - What can't be determined counts as another account's.
///
/// The directories above `root` are not looked at, except one that a link leads
/// to and that lacks the file. Nor are access control lists. On Windows, a file
/// must belong to the user or the administrators, links count as another
/// account's, and who else may write is not looked at.
///
/// This is about the files at this moment. A yes that was recorded because of
/// it says nothing about files that another account puts there later.
///
/// `root` must be a canonical root, as [super::canonical_root] gives it. Any
/// other spelling of it, such as a link, is refused.
///
/// These are not looked at, so check them yourself or don't rely on them:
///
/// - what is in `.git`, such as its configuration, hooks and objects;
/// - where a `.git` file points, as in a linked worktree or a submodule: that
///   repository can belong to another account;
/// - local inputs of a flake outside of `root`, unless `files` has them.
pub fn check_owner<P: AsRef<Path>>(
    root: &Path,
    home: Option<&Path>,
    files: impl IntoIterator<Item = P>,
) -> std::result::Result<(), NotOwned> {
    Check::new(sys::Accounts::current(), root).run(home, files)
}

type Checked<T = ()> = std::result::Result<T, NotOwned>;

struct Check<'a, A> {
    accounts: A,
    root: &'a Path,
    /// Directories looked at already.
    dirs: HashMap<PathBuf, Checked>,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// `root` or something in it, or what is read in the end.
    Project,
    /// A directory or link on the way to a target elsewhere.
    Way,
    /// The same if the file is missing, so that whoever can add an entry matters.
    Missing,
}

enum Node {
    Absent,
    Link(PathBuf),
    Other,
}

/// What the check needs from the system.
trait Look {
    fn node(&self, path: &Path) -> io::Result<Node> {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => Ok(Node::Link(path.read_link()?)),
            Ok(_) => Ok(Node::Other),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Node::Absent),
            Err(err) => Err(err),
        }
    }
    /// Whether the file or directory itself, not what a link points at, is one
    /// that only the user can change.
    fn own(&self, path: &Path, place: Place) -> Checked;
}

// As in the kernels.
const MAX_LINKS: usize = 40;

impl<'a, A: Look> Check<'a, A> {
    fn new(accounts: A, root: &'a Path) -> Self {
        Self {
            accounts,
            root,
            dirs: HashMap::new(),
        }
    }

    fn run<P: AsRef<Path>>(
        mut self,
        home: Option<&Path>,
        files: impl IntoIterator<Item = P>,
    ) -> Checked {
        if self.root.parent().is_none() {
            return Err(NotOwned::new(self.root, Why::Home));
        }
        if let Some(home) = home {
            let real = super::canonical_root(home).unwrap_or_else(|_| home.to_owned());
            if real.starts_with(self.root) || home.starts_with(self.root) {
                return Err(NotOwned::new(self.root, Why::Home));
            }
        }
        // Only the owner of a link would be looked at, and a second spelling has
        // no answer of its own.
        match super::canonical_root(self.root) {
            Ok(real) if real.as_os_str() == self.root.as_os_str() => {}
            Ok(_) => {
                let why = Why::Unknown("this is not its canonical path".into());
                return Err(NotOwned::new(self.root, why));
            }
            Err(err) => return Err(NotOwned::new(self.root, Why::Unknown(err.to_string()))),
        }
        self.dir(self.root)?;
        self.file(Path::new(".git"))?;
        for file in files {
            self.file(file.as_ref())?;
        }
        Ok(())
    }

    /// Whether nobody else can replace an entry of `dir`.
    fn dir(&mut self, dir: &Path) -> Checked {
        if dir != self.root && self.root.starts_with(dir) {
            return Ok(());
        }
        if let Some(known) = self.dirs.get(dir) {
            return known.clone();
        }
        let place = match dir.starts_with(self.root) {
            true => Place::Project,
            false => Place::Way,
        };
        let own = self.accounts.own(dir, place);
        self.dirs.insert(dir.to_owned(), own.clone());
        own
    }

    /// Follow `file` as the system does, one name after the other.
    fn file(&mut self, file: &Path) -> Checked {
        let (mut current, rest) = match file.strip_prefix(self.root) {
            Ok(rest) => (self.root.to_owned(), rest),
            Err(_) if file.is_absolute() => (PathBuf::new(), file),
            Err(_) => (self.root.to_owned(), file),
        };
        let mut pending: VecDeque<OsString> = names(rest);
        let mut links = 0;
        // How many of the pending names are from a link.
        let mut linked = 0usize;
        // Whether the way so far has never left the project.
        let mut inside = true;
        // Why a missing file can't be skipped: a directory on the way elsewhere.
        let mut shared = Ok(());
        while let Some(name) = pending.pop_front() {
            inside &= current.starts_with(self.root);
            let from_link = linked > 0;
            linked = linked.saturating_sub(1);
            if Path::new(&name).is_absolute() || Path::new(&name).has_root() {
                current.push(name);
                continue;
            }
            if current.as_os_str().is_empty() {
                // `C:` before its `\`.
                current.push(name);
                continue;
            }
            self.dir(&current)?;
            let elsewhere = !current.starts_with(self.root);
            if elsewhere && shared.is_ok() && !self.root.starts_with(&current) {
                shared = self.accounts.own(&current, Place::Missing);
            }
            if name == ".." {
                current.pop();
                continue;
            }
            let next = current.join(&name);
            let unknown =
                |why: &dyn fmt::Display| NotOwned::new(&next, Why::Unknown(why.to_string()));
            match self.accounts.node(&next).map_err(|err| unknown(&err))? {
                Node::Absent if !from_link => {
                    if links > 0 {
                        shared?;
                        // It can be a directory above the root.
                        if elsewhere {
                            self.accounts.own(&current, Place::Missing)?;
                        }
                    }
                    return Ok(());
                }
                // Only the user can create it: every directory from the root to
                // here is theirs alone, as for a missing file without a link.
                // What a `..` after it would lead to can't be told now, and a way
                // through other directories can lead elsewhere later.
                Node::Absent if inside && pending.iter().all(|name| name != "..") => {
                    return Ok(());
                }
                Node::Absent => return Err(unknown(&"a link leads to nothing")),
                Node::Link(target) => {
                    links += 1;
                    if links > MAX_LINKS {
                        return Err(unknown(&"too many links"));
                    }
                    let place = match next.starts_with(self.root) {
                        true => Place::Project,
                        false => Place::Way,
                    };
                    self.accounts.own(&next, place)?;
                    for name in names(&target).into_iter().rev() {
                        linked += 1;
                        pending.push_front(name);
                    }
                }
                Node::Other => current = next,
            }
        }
        // What is read in the end, wherever it is.
        self.accounts.own(&current, Place::Project)
    }
}

fn names(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter(|part| *part != Component::CurDir)
        .map(|part| part.as_os_str().to_owned())
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use super::{Checked, Look, NotOwned, Place, Why};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    #[derive(Clone, Copy)]
    pub(super) struct Accounts {
        pub(super) uid: u32,
        /// The group that holds only the user.
        pub(super) private: Option<u32>,
    }

    impl Accounts {
        pub(super) fn current() -> Self {
            let uid = rustix::process::geteuid().as_raw();
            let read = |path| std::fs::read_to_string(path).unwrap_or_default();
            Self {
                uid,
                private: private_group(uid, &read("/etc/passwd"), &read("/etc/group")),
            }
        }

        pub(super) fn judge(
            self,
            path: &Path,
            place: Place,
            uid: u32,
            gid: u32,
            mode: u32,
        ) -> Checked {
            let way = place != Place::Project;
            if uid != self.uid && !(way && uid == 0) {
                return Err(NotOwned::new(path, Why::Owner(format!("uid {uid}"))));
            }
            // The mode of a link means nothing.
            let others = mode & 0o002 != 0 || mode & 0o020 != 0 && self.private != Some(gid);
            if mode & 0o170_000 != 0o120_000
                && others
                && !(place == Place::Way && mode & 0o1000 != 0)
            {
                return Err(NotOwned::new(path, Why::Writable));
            }
            Ok(())
        }
    }

    impl Look for Accounts {
        fn own(&self, path: &Path, place: Place) -> Checked {
            let meta = path
                .symlink_metadata()
                .map_err(|err| NotOwned::new(path, Why::Unknown(err.to_string())))?;
            self.judge(path, place, meta.uid(), meta.gid(), meta.mode())
        }
    }

    /// The primary group of `uid`, if it has the user's name and no other
    /// member. Accounts that are not in these files have none.
    pub(super) fn private_group(uid: u32, passwd: &str, group: &str) -> Option<u32> {
        let fields = |line: &str| line.split(':').map(str::to_owned).collect::<Vec<_>>();
        let users: Vec<(String, u32, u32)> = passwd
            .lines()
            .map(fields)
            .filter_map(|user| {
                Some((
                    user.first()?.clone(),
                    user.get(2)?.parse().ok()?,
                    user.get(3)?.parse().ok()?,
                ))
            })
            .collect();
        let (name, _, gid) = users.iter().find(|(_, id, _)| *id == uid)?;
        if users
            .iter()
            .any(|(_, id, group)| id != &uid && group == gid)
        {
            return None;
        }
        let mut found = false;
        for group in group.lines().map(fields) {
            if group.get(2).and_then(|id| id.parse::<u32>().ok()) != Some(*gid) {
                continue;
            }
            let members = group.get(3).map_or("", String::as_str);
            let others = members.split(',').any(|m| !m.is_empty() && m != name);
            if group.first() != Some(name) || others {
                return None;
            }
            found = true;
        }
        found.then_some(*gid)
    }
}

#[cfg(target_os = "windows")]
mod sys {
    use super::{Checked, Look, NotOwned, Place, Why};
    use std::path::Path;

    pub(super) struct Accounts;

    impl Accounts {
        pub(super) fn current() -> Self {
            Self
        }
    }

    impl Look for Accounts {
        fn own(&self, path: &Path, _: Place) -> Checked {
            crate::store::sys::own(path).map_err(|err| {
                let why = match &err {
                    crate::Error::Insecure { reason, .. } => reason.clone(),
                    err => err.to_string(),
                };
                match why.strip_prefix(crate::FOREIGN_OWNER) {
                    Some(owner) => NotOwned::new(path, Why::Owner(owner.to_owned())),
                    None => NotOwned::new(path, Why::Unknown(why)),
                }
            })
        }
    }
}

#[cfg(all(test, unix))]
#[path = "tests/owner.rs"]
mod tests;
