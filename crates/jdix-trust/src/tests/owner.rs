use super::sys::{Accounts, private_group};
use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

/// The real files, some with another owner, group or mode.
struct Pretend {
    me: Accounts,
    other: BTreeMap<PathBuf, (u32, u32, u32)>,
}

impl Look for Pretend {
    fn node(&self, path: &Path) -> io::Result<Node> {
        self.me.node(path)
    }

    fn own(&self, path: &Path, place: Place) -> Checked {
        match self.other.get(path) {
            Some((uid, gid, mode)) => self.me.judge(path, place, *uid, *gid, *mode),
            None => self.me.own(path, place),
        }
    }
}

/// An account that isn't the one these tests run as.
fn other() -> u32 {
    rustix::process::geteuid().as_raw() ^ 1
}

const FILES: [&str; 3] = ["sub/flake.nix", "sub/flake.lock", "jdix.toml"];

struct Project {
    _dir: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    me: Accounts,
}

impl Project {
    /// A flake in `sub` of a repository. It has no `jdix.toml`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("app");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        for file in &FILES[..2] {
            fs::write(root.join(file), "").unwrap();
            mode(&root.join(file), 0o644);
        }
        for path in ["", ".git", "sub"] {
            mode(&root.join(path), 0o755);
        }
        let uid = root.metadata().unwrap().uid();
        Self {
            _dir: dir,
            base,
            root,
            me: Accounts { uid, private: None },
        }
    }

    fn check_with(&self, other: &[(&Path, (u32, u32, u32))]) -> Checked {
        let other = other
            .iter()
            .map(|(path, as_if)| (path.to_path_buf(), *as_if));
        let accounts = Pretend {
            me: self.me,
            other: other.collect(),
        };
        Check::new(accounts, &self.root).run(None, FILES)
    }

    fn check(&self) -> Checked {
        self.check_with(&[])
    }
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn reason(checked: Checked) -> String {
    checked.unwrap_err().to_string()
}

#[test]
fn every_file_and_directory_must_be_the_users() {
    let p = Project::new();
    assert_eq!(p.check(), Ok(()));
    for path in ["", ".git", "sub", "sub/flake.nix", "sub/flake.lock"] {
        // `join("")` ends in a slash.
        let path: PathBuf = p.root.join(path).components().collect();
        let theirs = p.check_with(&[(&path, (other(), 0, 0o100_644))]);
        assert_eq!(
            reason(theirs),
            format!(
                "{} belongs to another account (uid {})",
                path.display(),
                other()
            )
        );
        for bits in [0o002, 0o020] {
            let shared = p.check_with(&[(&path, (p.me.uid, other(), 0o100_644 | bits))]);
            assert_eq!(shared.unwrap_err().why, Why::Writable, "{path:?} {bits:o}");
            // The real mode, too.
            let before = path.metadata().unwrap().mode();
            mode(&path, before | bits);
            assert_eq!(p.check().unwrap_err().path(), path);
            mode(&path, before);
        }
    }
    // Being sticky helps on the way to a target, but not in the project, where
    // others could add a file that the tool reads.
    let sub = p.root.join("sub");
    let sticky = p.check_with(&[(&sub, (p.me.uid, 0, 0o041_777))]);
    assert_eq!(sticky.unwrap_err().why, Why::Writable);
    // Root's files are another account's.
    let flake = p.root.join("sub/flake.nix");
    if p.me.uid != 0 {
        assert!(p.check_with(&[(&flake, (0, 0, 0o100_644))]).is_err());
    }
    // Above the project nothing is looked at.
    let above = [(p.base.as_path(), (other(), 0, 0o040_777))];
    assert_eq!(p.check_with(&above), Ok(()));
    assert_eq!(p.check(), Ok(()));
}

#[test]
fn the_private_group_may_write() {
    let mut p = Project::new();
    let sub = p.root.join("sub");
    let shared = (p.me.uid, 1000, 0o040_775);
    assert!(p.check_with(&[(&sub, shared)]).is_err());
    p.me.private = Some(1000);
    assert_eq!(p.check_with(&[(&sub, shared)]), Ok(()));
    assert!(
        p.check_with(&[(&sub, (p.me.uid, 1001, 0o040_775))])
            .is_err()
    );
    assert!(
        p.check_with(&[(&sub, (p.me.uid, 1000, 0o040_777))])
            .is_err()
    );
}

#[test]
fn a_private_group_has_the_users_name_and_nobody_else() {
    let passwd =
        "root:x:0:0::/root:/bin/sh\nme:x:1000:1000::/home/me:/bin/sh\nyou:x:1001:1001::/:/\n";
    let group = "root:x:0:\nme:x:1000:\nyou:x:1001:\nstaff:x:20:me,you\n";
    assert_eq!(private_group(1000, passwd, group), Some(1000));
    assert_eq!(private_group(0, passwd, group), Some(0));
    let with = |line: &str| group.replace("me:x:1000:", line);
    assert_eq!(
        private_group(1000, passwd, &with("me:x:1000:me")),
        Some(1000)
    );
    for line in [
        "me:x:1000:you",
        "me:x:1000:me,you",
        "team:x:1000:",
        "me:x:1000:\nteam:x:1000:you",
        "",
    ] {
        assert_eq!(private_group(1000, passwd, &with(line)), None, "{line}");
    }
    // Another account with the same primary group is in no list.
    let shared = passwd.replace("you:x:1001:1001", "you:x:1001:1000");
    assert_eq!(private_group(1000, &shared, group), None);
    // An account from elsewhere, or files that can't be read.
    assert_eq!(private_group(1002, passwd, group), None);
    assert_eq!(private_group(1000, "", ""), None);
}

#[test]
fn a_link_and_all_it_leads_through_must_be_the_users() {
    let p = Project::new();
    let flake = p.root.join("sub/flake.nix");
    let away = p.base.join("away");
    let target = away.join("flake.nix");
    fs::create_dir(&away).unwrap();
    mode(&away, 0o755);
    mode(&p.base, 0o755);
    fs::write(&target, "").unwrap();
    mode(&target, 0o644);
    let hop = p.base.join("hop");
    symlink("away", &hop).unwrap();
    fs::remove_file(&flake).unwrap();
    for to in [
        target.clone(),
        hop.join("flake.nix"),
        "../../hop/../away/flake.nix".into(),
    ] {
        symlink(&to, &flake).unwrap();
        assert_eq!(p.check(), Ok(()), "{to:?}");
        let through = to != target;
        for (path, matters) in [
            (&flake, true),
            (&target, true),
            (&away, true),
            (&hop, through),
        ] {
            let link = path == &flake || path == &hop;
            let mode = if link { 0o120_777 } else { 0o100_644 };
            let theirs = p.check_with(&[(path, (other(), 0, mode))]);
            assert_eq!(theirs.is_err(), matters, "{to:?} {path:?}");
        }
        // Root may own the way, but not what is read.
        assert_eq!(p.check_with(&[(&away, (0, 0, 0o040_755))]), Ok(()));
        assert_eq!(p.check_with(&[(&away, (0, 0, 0o041_777))]), Ok(()));
        assert!(p.check_with(&[(&away, (0, 0, 0o040_777))]).is_err());
        if p.me.uid != 0 {
            assert!(p.check_with(&[(&target, (0, 0, 0o100_644))]).is_err());
            assert!(p.check_with(&[(&flake, (0, 0, 0o120_777))]).is_err());
        }
        fs::remove_file(&flake).unwrap();
    }
    // Nothing certain can be said about these.
    for to in ["../../nowhere", "flake.nix"] {
        symlink(to, &flake).unwrap();
        let err = p.check().unwrap_err();
        assert!(matches!(err.why, Why::Unknown(_)), "{err}");
        fs::remove_file(&flake).unwrap();
    }
    // A repository that is a link.
    let git = p.root.join(".git");
    fs::remove_dir(&git).unwrap();
    symlink(&away, &git).unwrap();
    assert_eq!(p.check(), Ok(()));
    assert!(p.check_with(&[(&away, (other(), 0, 0o040_755))]).is_err());
}

#[test]
fn what_cannot_be_looked_at_is_another_accounts() {
    let p = Project::new();
    let sub = p.root.join("sub");
    mode(&sub, 0o000);
    let checked = p.check();
    mode(&sub, 0o755);
    if p.me.uid != 0 {
        assert!(matches!(checked.unwrap_err().why, Why::Unknown(_)));
    }
    let gone = check_owner(&p.base.join("gone"), None, [""; 0]);
    assert!(matches!(gone.unwrap_err().why, Why::Unknown(_)));
    // A file where a directory should be.
    fs::remove_file(sub.join("flake.nix")).unwrap();
    fs::remove_file(sub.join("flake.lock")).unwrap();
    fs::remove_dir(&sub).unwrap();
    fs::write(&sub, "").unwrap();
    assert!(p.check().is_err());
}

#[test]
fn the_home_directory_is_no_project() {
    let p = Project::new();
    let home = |home: &Path| check_owner(&p.root, Some(home), FILES);
    assert_eq!(home(&p.root).unwrap_err().why, Why::Home);
    assert_eq!(home(&p.root.join("sub")).unwrap_err().why, Why::Home);
    let link = p.base.join("link");
    symlink(&p.root, &link).unwrap();
    assert_eq!(home(&link).unwrap_err().why, Why::Home);
    let top = check_owner(Path::new("/"), None, [""; 0]);
    assert_eq!(top.unwrap_err().why, Why::Home);
    // A project in it is one.
    assert_ne!(home(&p.base).err().map(|err| err.why), Some(Why::Home));
}

/// The user's own link says nothing about the directory behind it.
#[test]
fn a_root_with_another_spelling_is_refused() {
    let p = Project::new();
    let link = p.base.join("link");
    symlink(Path::new("/tmp"), &link).unwrap();
    let app = p.base.join("link-to-app");
    symlink(&p.root, &app).unwrap();
    let dots = p.root.join("sub/..");
    let slash = PathBuf::from(format!("{}/", p.root.display()));
    for root in [&link, &app, &dots, &slash, &PathBuf::from(".")] {
        let err = Check::new(p.me, root).run(None, [""; 0]).unwrap_err();
        assert!(matches!(err.why, Why::Unknown(_)), "{err}");
        assert_eq!(err.path(), root);
    }
    p.check().unwrap();
}

/// `/tmp` belongs to root and everybody may write there, so a `.git` in it says
/// nothing about who asks.
#[test]
fn a_repository_in_a_shared_directory_is_no_project() {
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let err = check_owner(&tmp, None, ["app/flake.nix"]).unwrap_err();
    assert_eq!(err.path(), tmp);
}

/// A file that a tool would read, but that isn't there, is no reason, with or
/// without a link on the way.
#[test]
fn a_missing_file_in_the_project_is_skipped() {
    let p = Project::new();
    let real = p.root.join("sub/real");
    fs::create_dir(&real).unwrap();
    mode(&real, 0o755);
    symlink("sub/real", p.root.join("settings")).unwrap();
    symlink("settings", p.root.join("again")).unwrap();
    let check = |file: &str| Check::new(p.me, &p.root).run(None, [file]);
    for file in [
        "settings/none.toml",
        "again/none/none.toml",
        "none/none.toml",
    ] {
        assert_eq!(check(file), Ok(()), "{file}");
    }
    for (link, target) in [
        ("sub/same", "gone".to_owned()),
        ("sub/dot", "./gone".into()),
        ("top", "gone".into()),
        ("sub/up", "../gone".into()),
        ("other", "sub/real/gone".into()),
        ("deep", "sub/gone/deep".into()),
        ("through", "settings/gone".into()),
        ("second", "through".into()),
    ] {
        symlink(&target, p.root.join(link)).unwrap();
        for file in [link.to_owned(), format!("{link}/x.toml")] {
            assert_eq!(check(&file), Ok(()), "{file} -> {target}");
        }
    }
    // What is there is looked at, also when the file isn't: each link, and the
    // directory that the target would be in.
    let theirs = |path: &str, as_if| {
        let other = BTreeMap::from([(p.root.join(path), as_if)]);
        let accounts = Pretend { me: p.me, other };
        let err = Check::new(accounts, &p.root).run(None, ["second"]);
        assert_eq!(err.unwrap_err().path(), p.root.join(path));
    };
    for link in ["second", "through", "settings"] {
        theirs(link, (other(), 0, 0o120_777));
    }
    for dir in ["sub", "sub/real"] {
        theirs(dir, (other(), 0, 0o040_755));
        theirs(dir, (p.me.uid, 0, 0o040_777));
        theirs(dir, (p.me.uid, 0, 0o041_777));
    }
    mode(&real, 0o777);
    for file in ["again/none.toml", "other", "through", "second"] {
        assert_eq!(check(file).unwrap_err().why, Why::Writable, "{file}");
    }
}

/// Whoever can add files to the directory behind a link can add the missing one.
#[test]
fn the_directory_of_a_missing_file_behind_a_link_is_looked_at() {
    let p = Project::new();
    let way = p.base.join("way");
    let away = way.join("away");
    fs::create_dir_all(&away).unwrap();
    let conf = p.root.join("conf");
    fs::create_dir(&conf).unwrap();
    for dir in [&p.base, &way, &away, &conf] {
        mode(dir, 0o755);
    }
    symlink("away", way.join("hop")).unwrap();
    symlink(&conf, way.join("back")).unwrap();
    let link = p.root.join("sub/link");
    let me = p.me.uid;
    let root_owns = |mode| (0, 0, mode);
    let check = |file: &str, other: &[(&Path, (u32, u32, u32))]| {
        let other = other
            .iter()
            .map(|(path, as_if)| (path.to_path_buf(), *as_if));
        let accounts = Pretend {
            me: p.me,
            other: other.collect(),
        };
        Check::new(accounts, &p.root).run(None, [file])
    };
    for target in [
        away.clone(),
        way.join("hop"),
        way.join("back"),
        "../../way/away".into(),
    ] {
        symlink(&target, &link).unwrap();
        let last = if target.ends_with("back") {
            &conf
        } else {
            &away
        };
        for file in ["sub/link/none", "sub/link/none/none"] {
            // The user's own directories, or root's.
            assert_eq!(check(file, &[]), Ok(()), "{target:?}");
            assert_eq!(check(file, &[(&way, root_owns(0o040_755))]), Ok(()));
            if last == &away {
                assert_eq!(check(file, &[(&away, root_owns(0o040_555))]), Ok(()));
            }
            for dir in [&way, last] {
                for as_if in [
                    (other(), 0, 0o040_755),
                    (me, other(), 0o040_775),
                    (me, other(), 0o041_775),
                    (me, 0, 0o040_777),
                    (me, 0, 0o041_777),
                    root_owns(0o041_777),
                ] {
                    let err = check(file, &[(dir, as_if)]).unwrap_err();
                    assert_eq!(err.path(), dir, "{target:?} {as_if:?}");
                }
            }
        }
        // One that is there can be in a sticky directory, but not belong to root.
        let there = last.join("there");
        fs::write(&there, "").unwrap();
        mode(&there, 0o644);
        let sticky = [(way.as_path(), root_owns(0o041_777))];
        assert_eq!(check("sub/link/there", &sticky), Ok(()));
        if me != 0 {
            assert!(check("sub/link/there", &[(&there, root_owns(0o100_644))]).is_err());
        }
        fs::remove_file(&there).unwrap();
        fs::remove_file(&link).unwrap();
    }
    // The directory above the project.
    symlink("../..", &link).unwrap();
    assert_eq!(check("sub/link/none", &[]), Ok(()));
    let err = check("sub/link/none", &[(&p.base, root_owns(0o041_777))]);
    assert_eq!(err.unwrap_err().path(), p.base);
    // On the way only, it is no more looked at than for the project itself.
    fs::remove_file(&link).unwrap();
    symlink("../../way/away", &link).unwrap();
    let above = [(p.base.as_path(), root_owns(0o041_777))];
    assert_eq!(check("sub/link/none", &above), Ok(()));
}

/// Another account may be able to create what such a link leads to.
#[test]
fn a_link_to_a_missing_file_elsewhere_is_refused() {
    let p = Project::new();
    mode(&p.base, 0o755);
    let away = p.base.join("away");
    fs::create_dir(&away).unwrap();
    mode(&away, 0o755);
    symlink(&away, p.root.join("away")).unwrap();
    // Its name starts like that of the project.
    fs::create_dir(p.base.join("app2")).unwrap();
    mode(&p.base.join("app2"), 0o755);
    fs::write(p.root.join("file"), "").unwrap();
    mode(&p.root.join("file"), 0o644);
    let missing = p.base.file_name().unwrap().to_str().unwrap().to_owned() + "-gone";
    let link = p.root.join("sub/link");
    // The user's own links elsewhere that lead back into the project.
    symlink(&p.root, away.join("back")).unwrap();
    symlink(p.root.join("sub/gone"), away.join("gone-in-project")).unwrap();
    for target in [
        Path::new("/tmp").join(&missing),
        Path::new("/").join(&missing),
        away.join("gone"),
        "../away/gone".into(),
        "../../gone".into(),
        "../../app2/gone".into(),
        "../../app-gone".into(),
        // The way to it leaves the project and comes back.
        away.join("back/gone"),
        away.join("back/sub/gone"),
        away.join("gone-in-project"),
        "../away/back/gone".into(),
        "../away/../app/gone".into(),
        "../../app/sub/gone".into(),
        p.root.join("sub/gone"),
        // Behind the missing name.
        "gone/../../..".into(),
        "gone/../../../away/x".into(),
        "../gone/../away/x".into(),
        "gone/../real".into(),
        // No missing name.
        "../file/gone".into(),
        "link".into(),
    ] {
        symlink(&target, &link).unwrap();
        for file in ["sub/link", "sub/link/x.toml"] {
            let err = Check::new(p.me, &p.root).run(None, [file]).unwrap_err();
            assert!(matches!(err.why, Why::Unknown(_)), "{target:?}: {err}");
        }
        fs::remove_file(&link).unwrap();
    }
    // Two that lead to each other.
    symlink("../sub/link", p.root.join("sub/back")).unwrap();
    symlink("back", &link).unwrap();
    let err = Check::new(p.me, &p.root).run(None, ["sub/link"]);
    assert!(matches!(err.unwrap_err().why, Why::Unknown(_)));
}
