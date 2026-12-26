//! Locking a local Git input uses the verdict of the evaluation (see [crate::checkout]), but
//! always hashes what is committed. Measured with Nix 2.36.1.
use super::*;
use crate::sources::fetch::{FetchedSources, cache::Disabled};
use sha2::{Digest, Sha256};

const COMMITTED: &[u8] = b"one\ntwo\n";
const CONVERTED: &[u8] = b"one\r\ntwo\r\n";
const TIME: u64 = 1_797_707_685;

struct Input(GitRepo);

impl Input {
    /// A repository with `f`, which Git would check out as `attributes` say.
    fn new(attributes: &str) -> Self {
        let repo = GitRepo::new();
        let files = [
            (".gitattributes", attributes.as_bytes()),
            ("f", COMMITTED),
            ("flake.nix", LEAF),
        ];
        repo.commit(&files, TIME);
        Self(repo)
    }

    /// The same, checked out with CRLF.
    fn converted() -> Self {
        let this = Self::new("f text eol=crlf\n");
        this.checkout(CONVERTED);
        this
    }

    /// Put `contents` there as Git would, so that the index has the size of the file.
    fn checkout(&self, contents: &[u8]) {
        let file = self.0.path().join("f");
        std::fs::write(&file, contents).unwrap();
        self.edit_index(|entry| entry.stat.size = contents.len() as u32);
    }

    fn edit_index(&self, edit: impl Fn(&mut gix::index::Entry)) {
        let repo = gix::open_opts(self.0.path(), gix::open::Options::isolated()).unwrap();
        let mut index = gix::index::File::at(
            repo.index_path(),
            gix::hash::Kind::Sha1,
            false,
            Default::default(),
        )
        .unwrap();
        let (entries, paths) = index.entries_mut_and_pathbacking();
        for entry in entries {
            if entry.path_in(paths) == "f" {
                edit(entry);
            }
        }
        index.write(Default::default(), Default::default()).unwrap();
    }

    fn lock(&self) -> Result<String, String> {
        let url = self.0.path().display().to_string();
        let flake = format!(r#"{{ inputs.dep.url = "git+file://{url}"; outputs = _: {{ }}; }}"#);
        FlakeLocker::new(&flake, None)
            .resolve(offline)
            .map(|outcome| outcome.lock().to_owned())
            .map_err(|err| err.to_string())
    }
}

fn nar_with(f: &[u8]) -> String {
    sri(&flat_nar(&[
        (".gitattributes", b"f text eol=crlf\n"),
        ("f", f),
        ("flake.nix", LEAF),
    ]))
}

fn fetch(lock: &str) -> Result<(), String> {
    let digest = Sha256::digest(lock).into();
    FetchedSources::fetch_with(lock, digest, &Disabled, offline)
        .map(drop)
        .map_err(|err| err.to_string())
}

#[test]
fn a_converted_checkout_is_locked_with_the_committed_hash() {
    let input = Input::converted();
    let lock = input.lock().unwrap();
    let value: Value = serde_json::from_str(&lock).unwrap();
    let locked = &value["nodes"]["dep"]["locked"];
    assert_eq!(locked["narHash"], nar_with(COMMITTED));
    fetch(&lock).unwrap();

    // The lock doesn't depend on the checkout, so it also holds where nothing is converted.
    input.checkout(COMMITTED);
    fetch(&lock).unwrap();
}

#[test]
fn a_lock_with_the_hash_of_the_converted_files_is_refused() {
    let input = Input::converted();
    let (committed, converted) = (nar_with(COMMITTED), nar_with(CONVERTED));
    let lock = input.lock().unwrap().replace(&committed, &converted);
    for contents in [CONVERTED, COMMITTED] {
        input.checkout(contents);
        let err = fetch(&lock).unwrap_err();
        assert!(
            err.contains("source node \"dep\": NAR hash mismatch"),
            "{err}"
        );
        assert!(err.contains(&format!("expected {converted}")), "{err}");
        assert!(err.contains(&format!("got {committed}")), "{err}");
    }
}

#[test]
fn a_file_that_git_would_convert_otherwise_is_dirty() {
    // Without `text`, CRLF is a change.
    let input = Input::new("f -text\n");
    input.checkout(CONVERTED);
    let err = input.lock().unwrap_err();
    assert!(err.contains("cannot lock the dirty Git tree"), "{err}");
    input.checkout(COMMITTED);
    input.lock().unwrap();
}

#[test]
fn an_assumed_unchanged_file_does_not_count() {
    let input = Input::new("");
    std::fs::write(input.0.path().join("f"), "changed\n").unwrap();
    input.lock().unwrap_err();
    input.edit_index(|entry| entry.flags |= gix::index::entry::Flags::ASSUME_VALID);
    let lock = input.lock().unwrap();
    fetch(&lock).unwrap();
}

#[test]
fn an_error_about_the_configuration_does_not_quote_it() {
    let input = Input::converted();
    let config = input.0.path().join(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    let line = text.lines().count() + 1;
    text.push_str("[secret-value\n");
    std::fs::write(&config, text).unwrap();
    let err = input.lock().unwrap_err();
    assert!(err.contains(&format!("line {line} of ")), "{err}");
    assert!(!err.contains("secret-value"), "{err}");
}
