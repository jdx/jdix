//! Errors about a lock name the file and the input. They are about no derivation,
//! although [BuildError] has no variant of their own for them.
use super::*;
use crate::FlakeSources;
use crate::sources::fetch::authenticated_pins;
use jdix_nix_eval::locked_inputs;
use jdix_store::source::{nar_from_files, nar_hash};
use serde_json::json;

const HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

// A lock with the input `dep` in the node `dep_2`, and its input `sub` in `sub_9`.
fn lock(sub: Value) -> String {
    json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "dep": "dep_2" } },
            "dep_2": {
                "inputs": { "sub": "sub_9" },
                "locked": { "type": "github", "owner": "o", "repo": "r", "rev": REV_A, "narHash": HASH },
                "original": { "type": "github", "owner": "o", "repo": "r" },
            },
            "sub_9": sub,
        },
    })
    .to_string()
}

fn parse_error(text: &str) -> BuildError {
    Graph::parse(text).err().unwrap()
}

fn pin_error(lock: &str) -> BuildError {
    let digest = Sha256::digest(lock).into();
    authenticated_pins(lock, digest, None).err().unwrap()
}

#[test]
fn a_broken_lock_is_named() {
    let version = parse_error(r#"{"version":8}"#);
    assert!(matches!(version, BuildError::Unsupported(_)));
    assert_eq!(
        version.to_string(),
        "flake.lock has version 8, but jdix reads versions 5 to 7"
    );
    assert_eq!(parse_error("{}").to_string(), "flake.lock has no version");
    let broken = parse_error("{");
    assert!(matches!(broken, BuildError::Invalid(_)));
    assert!(
        broken.to_string().starts_with("flake.lock: EOF"),
        "{broken}"
    );
    let original = json!({ "type": "github", "owner": "o", "repo": "r" });
    for (sub, message) in [
        (json!(1), "not an object"),
        (json!({ "original": original }), "not locked"),
        (json!({ "locked": 1 }), "bad 'locked'"),
        (json!({ "flake": 1 }), "bad 'flake'"),
        (json!({ "inputs": 1 }), "bad inputs"),
        (json!({ "inputs": { "x": 1 } }), "bad value of 'x'"),
        (json!({ "inputs": { "x": [1] } }), "bad follows path of 'x'"),
        (
            json!({ "inputs": { "x": "a\u{1b}b" } }),
            "'x' refers to a missing node 'a\\u{1b}b'",
        ),
    ] {
        assert_eq!(
            parse_error(&lock(sub)).to_string(),
            format!("flake.lock: input 'dep/sub' (node 'sub_9'): {message}")
        );
    }
}

#[test]
fn the_lock_of_an_input_is_named() {
    let path = ["dep".to_owned(), "sub".to_owned()];
    assert_eq!(
        in_lock_of(&path, parse_error(r#"{"version":8}"#)).to_string(),
        "flake.lock of input 'dep/sub' has version 8, but jdix reads versions 5 to 7"
    );
    let broken = in_lock_of(&path, parse_error("{")).to_string();
    assert!(
        broken.starts_with("flake.lock of input 'dep/sub': EOF"),
        "{broken}"
    );
}

#[test]
fn a_source_that_cannot_be_fetched_is_named() {
    let source = |locked: Value| lock(json!({ "locked": locked, "original": locked }));
    let hg = pin_error(&source(json!({
        "type": "hg", "url": "https://example.com/r", "rev": REV_A, "narHash": HASH
    })));
    assert!(matches!(hg, BuildError::Unsupported(_)), "{hg:?}");
    assert_eq!(
        hg.to_string(),
        r#"flake.lock: input 'dep/sub' (node 'sub_9'): unsupported input type "hg""#
    );
    let rev = pin_error(&source(json!({
        "type": "git", "url": "https://example.com/r", "rev": "bad", "narHash": HASH
    })));
    assert!(matches!(rev, BuildError::Invalid(_)), "{rev:?}");
    assert_eq!(
        rev.to_string(),
        "flake.lock: input 'dep/sub' (node 'sub_9'): invalid locked source"
    );
}

// jdix asks the evaluator about one entry in a lock of its own, with labels that the
// user does not know.
#[test]
fn an_error_about_one_entry_names_the_input_once() {
    let entry = |changes: Value| {
        let mut locked = json!({
            "type": "github", "owner": "o", "repo": "r", "rev": REV_A, "narHash": HASH
        });
        let locked = locked.as_object_mut().unwrap();
        locked.extend(changes.as_object().unwrap().clone());
        // `null` leaves an attribute out.
        locked.retain(|_, value| !value.is_null());
        downloaded::fetch_pin("dep/sub", locked).err().unwrap()
    };
    let long = "a".repeat(2 << 20);
    for (changes, reason) in [
        // Without a label in the evaluator's error.
        (json!({ "rev": {} }), "invalid flake lock structure"),
        (json!({ "owner": long }), "flake lock exceeds a limit: "),
        // With one.
        (json!({ "type": "hg" }), r#"unsupported input type "hg""#),
        (json!({ "rev": "bad" }), "invalid locked source"),
        (
            json!({ "narHash": null }),
            "missing narHash or other source pin",
        ),
        (json!({ "x": 1 }), "unsupported locked source"),
        (
            json!({ "type": "git", "owner": null, "repo": null, "verifyCommit": true }),
            "unsupported locked source: git commit",
        ),
    ] {
        let err = entry(changes).to_string();
        assert!(
            err.starts_with(&format!("flake.lock: input 'dep/sub': {reason}")),
            "{err}"
        );
        assert_eq!(err.matches("dep/sub").count(), 1, "{err}");
        assert!(!err.contains("source\""), "{err}");
    }
}

#[test]
fn an_error_about_the_whole_lock_names_no_input() {
    for (lock, message) in [
        ("{", "flake.lock: invalid flake lock structure"),
        (
            r#"{"version":8,"root":"root","nodes":{}}"#,
            "flake.lock: unsupported flake lock version 8",
        ),
    ] {
        assert_eq!(pin_error(lock).to_string(), message);
    }
}

// A name that would change what a terminal shows, or end the quotes around it.
const NAME: &str = "a\u{1b}[2J\nerror: \u{202e}b'";
const SHOWN: &str = r"a\u{1b}[2J\u{a}error: \u{202e}b'";

fn assert_clean(text: &str) {
    assert!(
        !text.contains(|c: char| c.is_control() || c == '\u{202e}'),
        "{text:?}"
    );
    // JSON has its own escape.
    let escapes = [r"\u{1b}", r"\u001b", r"\u{202e}"];
    assert!(
        escapes.iter().any(|escape| text.contains(escape)),
        "{text:?}"
    );
    // Escaped once. A second escape would double the backslash.
    assert!(!text.contains(r"\\"), "{text:?}");
}

#[test]
fn names_from_a_lock_cannot_change_the_terminal() {
    let path = [NAME.to_owned()];
    let nodes = |nodes: Value| json!({ "version": 7, "root": "root", "nodes": nodes }).to_string();
    let good = json!({
        "type": "github", "owner": "o", "repo": "r", "rev": REV_A, "narHash": HASH
    });
    let with = |key: &str, value: &str| {
        let mut locked = good.as_object().unwrap().clone();
        locked.insert(key.to_owned(), value.into());
        locked
    };
    let root = json!({ "inputs": { NAME: NAME } });
    // The evaluator refuses control characters in the names of a lock, but not this mark.
    let mark = "a\u{202e}b'";
    let marked = |locked: Attrs| {
        nodes(
            json!({ "root": { "inputs": { mark: mark } }, mark: { "locked": locked, "original": good } }),
        )
    };
    let unlocked = marked(with("rev", "bad"));
    let texts = [
        parse_error(&json!({ "version": NAME }).to_string()),
        parse_error(&json!({ "version": 7, "root": NAME, "nodes": {} }).to_string()),
        parse_error(&nodes(json!({ "root": root }))),
        parse_error(&nodes(json!({ "root": root, NAME: { "locked": 1 } }))),
        parse_error(&nodes(json!({ "root": { "inputs": { NAME: 1 } } }))),
        parse_error(&nodes(json!({ "root": { "inputs": { NAME: [1] } } }))),
        Graph::parse(&nodes(json!({ "root": { "inputs": { NAME: [NAME] } } })))
            .and_then(|graph| graph.check_follows())
            .unwrap_err(),
        in_lock_of(&path, parse_error("{")),
        in_input(&path, parse_error("{")),
        downloaded::fetch_pin(NAME, &with("rev", "bad"))
            .err()
            .unwrap(),
        downloaded::fetch_pin("x", &with("type", NAME))
            .err()
            .unwrap(),
        downloaded::refuse(&[NAME], &with("type", "path")),
        pin_error(&unlocked),
        pin_error(&marked(with("type", mark))),
        FlakeSources::verify(
            &unlocked,
            Sha256::digest(&unlocked).into(),
            &BTreeMap::new(),
        )
        .err()
        .unwrap(),
        BuildError::fetch(
            &format!("https://example.com/{NAME}"),
            io::Error::other(NAME),
        ),
    ];
    for error in texts {
        let text = error.to_string();
        assert_clean(&text);
        assert!(
            !text.contains("derivation") && !text.contains("build input"),
            "{text}"
        );
    }
}

#[test]
fn names_from_a_flake_cannot_change_the_terminal() {
    let nix =
        r#""a${builtins.fromJSON "\"\\u001b\""}[2J\nerror: ${builtins.fromJSON "\"\\u202e\""}b'""#;
    for input in [
        "1",
        "{ url = 1; }",
        "{ url = \"github:o/r\"; x = { }; }",
        "{ url = \"github:o/r\"; follows = \"y\"; }",
        "{ type = \"unknown\"; }",
        "{ type = \"github\"; owner = 1; }",
        "{ url = \"unknown+x:y\"; }",
        "{ url = \"git+ssh://example.com/r\"; }",
        "{ url = \"path:../x\"; }",
        "{ url = \"nixpkgs\"; }",
    ] {
        let flake = format!("{{ inputs = {{ ${{{nix}}} = {input}; }}; outputs = _: {{ }}; }}");
        let error = FlakeLocker::new(&flake, None)
            .resolve(|_| -> io::Result<io::Empty> { Err(io::Error::other(NAME)) })
            .err()
            .unwrap_or_else(|| panic!("{input}"));
        let text = error.to_string();
        assert_clean(&text);
        assert!(
            !text.contains("derivation") && !text.contains("build input"),
            "{text}"
        );
    }
}

#[test]
fn the_list_of_changes_shows_names_escaped() {
    let to = || LockTarget::Follows(NAME.into());
    let locked = LockTarget::Locked {
        url: format!("https://example.com/{NAME}"),
        last_modified: None,
    };
    assert_eq!(locked.to_string(), format!("'https://example.com/{SHOWN}'"));
    let input = || NAME.to_owned();
    for (change, text) in [
        (
            LockChange::Added {
                input: input(),
                to: to(),
            },
            format!("• Added input '{SHOWN}':\n    follows '{SHOWN}'"),
        ),
        (
            LockChange::Updated {
                input: input(),
                from: to(),
                to: to(),
            },
            format!("• Updated input '{SHOWN}':\n    follows '{SHOWN}'\n  → follows '{SHOWN}'"),
        ),
        (
            LockChange::Removed { input: input() },
            format!("• Removed input '{SHOWN}'"),
        ),
    ] {
        assert_eq!(change.to_string(), text);
    }
}

// A lock with 9,999 inputs below each other. All their paths together have 8 GB.
fn chain(last: Value) -> (Value, String) {
    const LEN: usize = 9_999;
    let name = |at: usize| format!("{at:05}{}", "x".repeat(155));
    let github = json!({ "type": "github", "owner": "o", "repo": "r" });
    let mut nodes = serde_json::Map::new();
    nodes.insert("root".into(), json!({ "inputs": { name(1): "1" } }));
    for at in 1..LEN {
        let inputs = json!({ name(at + 1): (at + 1).to_string() });
        let node = json!({ "inputs": inputs, "locked": github, "original": github });
        nodes.insert(at.to_string(), node);
    }
    nodes.insert(LEN.to_string(), last);
    let lock = json!({ "version": 7, "root": "root", "nodes": nodes });
    let start = |at| name(at)[..60].to_owned();
    let path = format!(
        "{}…/{}…/…/{}…/{}…",
        start(1),
        start(2),
        start(LEN - 1),
        start(LEN)
    );
    (lock, path)
}

// The most memory that this process has had so far, other tests in it included.
// So a test that uses it needs [crate::test_support::alone].
#[cfg(target_os = "linux")]
fn peak() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = line.unwrap().trim().trim_end_matches(" kB");
    kib.parse::<usize>().unwrap() << 10
}

#[cfg(target_os = "linux")]
#[test]
fn deep_locks_need_little_memory() {
    // Other tests in this process would add theirs.
    if !crate::test_support::alone() {
        return;
    }
    const LIMIT: usize = 512 << 20;
    let local = json!({ "type": "path", "path": "/x" });
    let (lock, path) = chain(json!({ "locked": local, "original": local }));
    let text = lock.to_string();
    let before = peak();
    let refused = downloaded::check_lock(&text).unwrap_err().to_string();
    assert!(
        refused.starts_with(&format!("input '{path}': the local path '")),
        "{refused}"
    );
    assert!(
        refused.contains(" --override-input INPUT REFERENCE "),
        "{refused}"
    );
    assert!(peak() - before < LIMIT);
    let error = parse_error(&chain(json!({ "locked": 1 })).0.to_string()).to_string();
    assert_eq!(
        error,
        format!("flake.lock: input '{path}' (node '9999'): bad 'locked'")
    );
    assert!(peak() - before < LIMIT);
    let error = Graph::parse(&text)
        .unwrap()
        .flatten()
        .unwrap_err()
        .to_string();
    assert_eq!(error, "flake.lock: its inputs are nested too deeply");
    assert!(peak() - before < LIMIT);
}

// `count` inputs, each `value`.
fn many(count: usize, value: &str) -> String {
    (0..count).map(|i| format!("a{i} = {value}; ")).collect()
}

const TOO_LONG: &str =
    "flake.nix: the names of its inputs and of the overrides below them are too long";

#[test]
fn long_names_of_overrides_are_bounded() {
    let flake = |name: usize, count: usize, value: &str| {
        let (name, below) = ("n".repeat(name), many(count, value));
        format!("{{ inputs.{name}.inputs = {{ {below}}}; outputs = _: {{ }}; }}")
    };
    let resolve = |flake: &str| {
        let locker = FlakeLocker::new(flake, None);
        let outcome = locker.resolve(|_| -> io::Result<io::Empty> { panic!("asked") });
        outcome.unwrap_err().to_string()
    };
    let overrides = |flake: &str| declare::overrides(flake, "", &PathBudget::new());
    let references = |flake: &str| declare::references(flake, "", &PathBudget::new());
    let long = flake(100_000, 1_000, "{ }");
    assert_eq!(resolve(&long), TOO_LONG);
    assert_eq!(overrides(&long).unwrap_err().to_string(), TOO_LONG);
    assert_eq!(references(&long).unwrap_err().to_string(), TOO_LONG);

    let target = "t/".repeat(7_000);
    let long = flake(1, 400, "{ follows = f; }").replacen(
        "{ inputs",
        &format!("let f = \"{target}t\"; in {{ inputs"),
        1,
    );
    assert_eq!(resolve(&long), TOO_LONG);
    assert_eq!(overrides(&long).unwrap_err().to_string(), TOO_LONG);
    assert_eq!(references(&long).unwrap_err().to_string(), TOO_LONG);
    let named = own::names_input(&long, "", &["x".into()], &reference::Attrs::new());
    let error = named.unwrap_err();
    assert_eq!(error.to_string(), TOO_LONG);
    // The root is no input.
    assert_eq!(in_input(&[], error).to_string(), TOO_LONG);

    let small = "{ inputs.a.url = \"path:./sub\"; outputs = _: { }; }";
    let source = |root: &str| {
        let files = [("flake.nix", root), ("sub/flake.nix", long.as_str())];
        nar_from_files(files.map(|(name, text)| (name, text.as_bytes(), false))).unwrap()
    };
    let nar = source(&long);
    let files = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let root = own::Place::of_root(&files, "", &long).unwrap();
    let error = own::OwnFlakes::of_root(&root, &long, &PathBudget::new()).err();
    assert_eq!(error.unwrap().to_string(), TOO_LONG);

    let nar = source(small);
    let files = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let root = own::Place::of_root(&files, "", small).unwrap();
    let paths = PathBudget::new();
    let mut flakes = own::OwnFlakes::of_root(&root, small, &paths).unwrap();
    let relative = json!({ "type": "path", "path": "./sub" });
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "a": "a" } },
        "a": { "locked": relative, "original": relative, "parent": [] } } });
    let lock = Graph::parse(&lock.to_string()).unwrap();
    let node = lock.nodes.iter().find(|node| !node.original.is_empty());
    let error = flakes.read_relative(&["a".into()], &[], node.unwrap(), &paths);
    assert_eq!(error.unwrap_err().to_string(), TOO_LONG);

    let large = flake(200, 5_000, "{ follows = \"\"; }");
    let error = resolve(&large);
    assert!(error.starts_with("not supported: input 'nnn"), "{error}");
    assert_eq!(overrides(&large).unwrap().len(), 5_000);
}

// A flake with one input by a long name, whose flake is `below`.
#[cfg(target_os = "linux")]
fn long_input(below: &str, lock: Option<&Value>) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), below).unwrap();
    if let Some(lock) = lock {
        std::fs::write(dir.path().join("flake.lock"), lock.to_string()).unwrap();
    }
    let (name, url) = ("n".repeat(100_000), dir.path().display());
    let flake = format!("{{ inputs.{name}.url = \"path:{url}\"; outputs = _: {{ }}; }}");
    (dir, flake)
}

#[cfg(target_os = "linux")]
#[test]
fn inputs_below_a_long_name_need_little_memory() {
    // Other tests in this process would add theirs.
    if !crate::test_support::alone() {
        return;
    }
    const LIMIT: usize = 512 << 20;
    let resolve = |flake: &str| {
        let locker = FlakeLocker::new(flake, None);
        let outcome = locker.resolve(|_| -> io::Result<io::Empty> { panic!("asked") });
        outcome.unwrap_err().to_string()
    };
    let before = peak();
    let names: Vec<_> = (0..15_000).map(|i| format!("a{i}")).collect();
    let below = format!("{{ outputs = {{ {}, ... }}: {{ }}; }}", names.join(", "));
    let (_dir, flake) = long_input(&below, None);
    let error = resolve(&flake);
    assert!(peak() - before < LIMIT, "{}", peak() - before);
    assert_eq!(error, TOO_LONG);

    let below = many(15_000, "{ }");
    let below = format!("{{ inputs = {{ {below}}}; outputs = _: {{ }}; }}");
    let (_dir, flake) = long_input(&below, None);
    let error = resolve(&flake);
    assert!(peak() - before < LIMIT, "{}", peak() - before);
    assert!(error.ends_with("such as 'github:NixOS/nixpkgs/nixos-unstable'"));

    let follows = (0..15_000).map(|i| (format!("a{i}"), json!(["b"])));
    let inputs: serde_json::Map<_, _> = follows.chain([("b".into(), json!("b"))]).collect();
    let local = json!({ "type": "path", "path": "/x" });
    let lock = json!({
        "nodes": { "root": { "inputs": { "c": "c" } }, "c": { "inputs": inputs,
            "locked": local, "original": local }, "b": { "locked": local, "original": local } },
        "root": "root", "version": 7
    });
    let below = "{ inputs.c.url = \"path:/x\"; outputs = _: { }; }";
    let (_dir, flake) = long_input(below, Some(&lock));
    let error = resolve(&flake);
    assert_eq!(error, "flake.lock: its inputs are nested too deeply");
    assert!(peak() - before < LIMIT, "{}", peak() - before);
}

#[test]
fn an_old_lock_that_is_too_large_only_costs_the_list_of_changes() {
    let github = json!({ "type": "github", "owner": "o", "repo": "r" });
    let old = chain(json!({ "locked": github, "original": github })).0;
    let old = old.to_string();
    let flake = "{ outputs = _: { }; }";
    let resolve =
        |locker: FlakeLocker| locker.resolve(|_| -> io::Result<io::Empty> { unreachable!() });
    let outcome = resolve(FlakeLocker::new(flake, Some(&old)).update_all()).unwrap();
    assert!(outcome.should_write() && !outcome.created());
    let new = resolve(FlakeLocker::new(flake, None)).unwrap();
    assert_eq!(outcome.lock(), new.lock());
    assert!(outcome.changes().is_empty());
    assert_eq!(
        outcome.warnings(),
        ["cannot list the changes, because the previous lock file is too large"]
    );
    // Any other update starts from the old lock.
    for locker in [
        FlakeLocker::new(flake, Some(&old)),
        FlakeLocker::new(flake, Some(&old)).update_inputs(["x"]),
    ] {
        let error = resolve(locker).unwrap_err().to_string();
        assert_eq!(error, "flake.lock: its inputs are nested too deeply");
    }
}

// An error in a binding of a file whose name has a line break.
fn at(error: jdix_nix_eval::Error) -> jdix_nix_eval::Error {
    jdix_nix_eval::Error::At {
        file: "f\nerror: x".into(),
        line: 1,
        column: 2,
        error: Box::new(error),
    }
}

#[test]
fn a_throw_keeps_its_lines() {
    use crate::{FetchedSources, Installable};
    use jdix_nix_eval::Error;
    let throw = || Error::Throw("Too old.\nerror: \u{1b}[2Jrun x\r\n\n\ty\rz\u{202e}\n".into());
    let shown = "Too old.\n    error: \\u{1b}[2Jrun x\n    \n    \ty\\u{d}z\\u{202e}";
    let position = "\n  while evaluating the binding at f\\u{a}error: x:1:2";
    let select = |err| FetchedSources::selection_error(Installable::Package("x"), err).to_string();
    let start = "invalid build input: flake package: ";
    assert_eq!(select(throw()), format!("{start}{shown}"));
    assert_eq!(select(at(throw())), format!("{start}{shown}{position}"));
    // While the declarations of an input are compared with the lock.
    let checking = Error::Inputs(Box::new(locked_inputs::Error::AtNode {
        node: "a\nb".into(),
        error: Box::new(locked_inputs::Error::Flake(throw())),
    }));
    assert_eq!(
        select(checking),
        format!(
            "flake.lock: checking flake inputs: flake node \"a\\nb\": checking flake \
             declarations: {shown}"
        )
    );
    // Other text from a flake has no line breaks.
    let missing = Error::MissingAttribute(vec!["a\nb".into()]);
    let text = crate::sources::fetch::evaluation_text(&missing);
    assert_eq!(text, "does not provide attribute 'a\\u{a}b'");

    let flake = r#"{ inputs = throw "Too old.\nerror: run x"; outputs = _: { }; }"#;
    let locking = FlakeLocker::new(flake, None)
        .resolve(|_| -> io::Result<io::Empty> { unreachable!() })
        .err()
        .unwrap()
        .to_string();
    assert!(
        locking.starts_with("flake.nix: error: Too old.\n    error: run x"),
        "{locking}"
    );
}

// Every way out of this crate for a message with text from outside.
#[test]
fn one_name_through_every_way_out() {
    use crate::sources::fetch::failure::Failure;
    use jdix_nix_eval::Error;
    let raw = |error: &BuildError| match error {
        BuildError::Invalid(text) | BuildError::Unsupported(text) => text.clone(),
        _ => unreachable!(),
    };
    for error in [
        BuildError::Invalid(NAME.into()),
        BuildError::Unsupported(NAME.into()),
    ] {
        // A caller can match the text itself, which stays as it is.
        assert_eq!(raw(&error), NAME);
        assert_eq!(error.reason().unwrap(), SHOWN);
        assert_clean(&format!("{error:?}"));
        let reason = match error {
            BuildError::Invalid(_) => Failure::limit(error),
            _ => error.into(),
        };
        assert_eq!(reason.reason().unwrap(), SHOWN);
    }
    let fetch = || BuildError::fetch("https://example.com/x", io::Error::other(NAME));
    for failure in [fetch().into(), Failure::limit(fetch())] {
        let reason = failure.reason().unwrap();
        assert_eq!(reason, format!("fetching https://example.com/x: {SHOWN}"));
        // As for an input that is needed after all.
        let needed = BuildError::Unsupported(format!("source node \"x\": {reason}"));
        assert_eq!(
            needed.to_string(),
            format!("not supported: {}", raw(&needed))
        );
        let needed = BuildError::Eval(Error::UnavailableInput {
            input: "x".into(),
            reason: reason.clone(),
        });
        assert!(needed.to_string().ends_with(&reason), "{needed}");
    }

    let show = |error| BuildError::Eval(error).to_string();
    let missing = || Error::MissingAttribute(vec![NAME.into()]);
    let text = format!("does not provide attribute '{SHOWN}'");
    assert_eq!(show(missing()), text);
    assert_eq!(
        show(at(missing())),
        format!("{text}\n  while evaluating the binding at f\\u{{a}}error: x:1:2")
    );
    assert_clean(&format!("{:?}", BuildError::Eval(missing())));
    let untracked = |path: &str, repository: &str| Error::UntrackedSource {
        path: path.into(),
        repository: repository.into(),
        ignored: true,
    };
    let text = show(untracked(NAME, NAME));
    let start = format!("Path '{SHOWN}' in the repository \"{SHOWN}\" is not tracked");
    assert!(text.starts_with(&start), "{text:?}");
    let word = jdix_core::printable::shell_quoted(NAME);
    let command = format!("\n\ngit -C {word} --literal-pathspecs add -f -N -- {word}");
    assert!(text.ends_with(&command), "{text:?}");
    // Ordinary texts stay the same, with the command to copy and the lines of a throw.
    for ordinary in [
        || Error::UntrackedSource {
            path: "dir/é x.nix".into(),
            repository: "/home/a b/r".into(),
            ignored: false,
        },
        || Error::Throw("Too old.\n\n\trun 'x' “now”\n".into()),
        || Error::Undefined("x".into()),
    ] {
        assert_eq!(show(ordinary()), ordinary().to_string());
    }
    assert_eq!(
        show(Error::Throw("a\r\n\u{1b}[2J".into())),
        "a\r\n\\u{1b}[2J"
    );
}

// A caller that prints the chain of causes gets each step escaped, too.
#[test]
fn every_cause_of_an_evaluation_error_is_escaped() {
    use jdix_nix_eval::Error;
    let missing = Error::MissingAttribute(vec![NAME.into()]);
    let inner = Error::Inputs(Box::new(locked_inputs::Error::AtNode {
        node: NAME.into(),
        error: Box::new(locked_inputs::Error::Flake(at(missing))),
    }));
    let error = BuildError::Eval(at(inner));
    let mut texts = vec![error.to_string()];
    let mut cause = std::error::Error::source(&error);
    while let Some(error) = cause {
        texts.push(error.to_string());
        cause = error.source();
    }
    // At, Inputs, AtNode, Flake, At and MissingAttribute.
    assert_eq!(texts.len(), 6, "{texts:?}");
    for text in &texts {
        // Only jdix's own line break before a position is left.
        assert_clean(&text.replace("\n  while evaluating", " while evaluating"));
    }
    assert_eq!(
        texts.last().unwrap(),
        &format!("does not provide attribute '{SHOWN}'")
    );
}

// The start of a message picks the prefix, and a flake chooses names and what it throws.
#[test]
fn a_flake_cannot_choose_the_prefix() {
    use crate::{FetchedSources, Installable};
    use jdix_nix_eval::Error;
    let error = |err| FetchedSources::selection_error(Installable::Package("x"), err).to_string();
    for text in ["checking flake inputs: x", "flake.lock: x", "input 'x': y"] {
        assert_eq!(
            error(Error::Throw(text.into())),
            format!("invalid build input: flake package: {text}")
        );
    }
    let mismatch = locked_inputs::Error::DeclarationMismatch(NAME.into());
    let text = error(Error::Inputs(Box::new(mismatch)));
    assert!(
        text.starts_with("flake.lock: checking flake inputs: "),
        "{text}"
    );
    assert_clean(&text);
    // Not in an expression: there it is about the lock that `builtins.getFlake` reads.
    let other = locked_inputs::Error::AtNode {
        node: "github:o/r/x".into(),
        error: Box::new(locked_inputs::Error::InvalidLock),
    };
    assert_eq!(
        error(at(Error::Inputs(Box::new(other)))),
        "invalid build input: flake package: checking flake inputs: flake node \"github:o/r/x\": \
         invalid flake lock structure\n  while evaluating the binding at f\\u{a}error: x:1:2"
    );
    // Only the output of a shell's setup keeps its lines.
    let setup = "development shell setup failed (exit status: 1): a";
    for (text, shown) in [(setup, "\n\t\\u{1b}[0m"), ("a", r"\u{a}\u{9}\u{1b}[0m")] {
        assert_eq!(
            BuildError::Invalid(text.to_owned() + "\n\t\u{1b}[0m").to_string(),
            format!("invalid build input: {text}{shown}")
        );
    }
    // The label of a repository is not the start of the message.
    let limits = TarballLimits {
        nar_bytes: 1,
        entries: 1,
    };
    let (none, head) = (Path::new("/nonexistent"), git::local::Selector::Head);
    let failure = git::local::read(none, head, false, limits, NAME)
        .err()
        .unwrap();
    let text = BuildError::from(failure).to_string();
    assert!(text.starts_with("source node \"a"), "{text}");
    assert_clean(&text);
}

#[test]
fn only_errors_about_a_flake_lose_the_derivation() {
    for (message, invalid, unsupported) in [
        ("flake.lock: x", "flake.lock: x", "flake.lock: x"),
        (
            "input 'a': x",
            "input 'a': x",
            "not supported: input 'a': x",
        ),
        (
            "flake.nix: x",
            "flake.nix: x",
            "not supported: flake.nix: x",
        ),
        (
            "source node \"a\": x",
            "source node \"a\": x",
            "not supported: source node \"a\": x",
        ),
        (
            "flake package: x",
            "invalid build input: flake package: x",
            "unsupported derivation: flake package: x",
        ),
        (
            "builder x",
            "invalid build input: builder x",
            "unsupported derivation: builder x",
        ),
    ] {
        assert_eq!(BuildError::Invalid(message.into()).to_string(), invalid);
        assert_eq!(
            BuildError::Unsupported(message.into()).to_string(),
            unsupported
        );
    }
}
