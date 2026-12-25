//! Inputs that only the arguments of `outputs` name. Nix 2.36.0 looks them up in a
//! registry, as if they were declared without a source, and otherwise treats them as
//! any other input.

use super::*;

const NIXPKGS: &str = r#"{ outputs = _: { value = "pinned"; }; }"#;

/// `github:NixOS/nixpkgs` at `REV_C`, as the entry `nixpkgs`, and the flakes `a`, `b`
/// and `sub`, which itself names `nixpkgs` only as an argument.
struct Setup {
    fake: Fake,
}

fn root(inputs: &str, arguments: &str) -> String {
    format!(
        r#"{{ {inputs} outputs = {{ self{arguments} }}@inputs: {{
          packages.x86_64-linux.default = derivation {{
            name = (inputs.nixpkgs or inputs.sub).value;
            system = "x86_64-linux"; builder = "/never";
          }};
        }}; }}"#
    )
}

fn input(name: &str) -> String {
    format!(r#"inputs.{name}.url = "github:o/{name}"; "#)
}

const SUB: &str = r#"{
  inputs.b.url = "github:o/b";
  outputs = { self, b, nixpkgs }: { value = nixpkgs.value; };
}"#;

impl Setup {
    fn new() -> Self {
        let mut fake = Fake::default();
        for name in ["a", "b"] {
            fake.head("o", name, REV_A);
            fake.github("o", name, REV_A, &[("flake.nix", LEAF)]);
            fake.github("o", name, REV_B, &[("flake.nix", LEAF)]);
        }
        fake.head("o", "sub", REV_A);
        fake.github("o", "sub", REV_A, &[("flake.nix", SUB.as_bytes())]);
        fake.github("o", "sub", REV_B, &[("flake.nix", SUB.as_bytes())]);
        let files: &[(&str, &[u8])] = &[("flake.nix", NIXPKGS.as_bytes())];
        fake.github("NixOS", "nixpkgs", REV_C, files);
        Self { fake }
    }

    fn moved(&mut self) {
        for name in ["a", "b", "sub"] {
            self.fake.head("o", name, REV_B);
        }
    }

    /// `lock` with the entry that Nix writes, for the root or for one of its inputs.
    fn with_entry(&self, lock: &str, flake: Option<&str>) -> String {
        let mut lock = json(lock);
        let nodes = lock["nodes"].as_object_mut().unwrap();
        nodes.insert("nixpkgs".into(), self.entry());
        nodes[flake.unwrap_or("root")]["inputs"]["nixpkgs"] = "nixpkgs".into();
        Graph::parse(&lock.to_string()).unwrap().serialize()
    }

    fn entry(&self) -> Value {
        let flake = r#"{ inputs.nixpkgs.url = "github:NixOS/nixpkgs/REV"; outputs = _: { }; }"#;
        let lock = self.lock(&flake.replace("REV", REV_C), None);
        let mut entry = json(lock.lock())["nodes"]["nixpkgs"].clone();
        entry["original"] = serde_json::json!({"id": "nixpkgs", "type": "indirect"});
        entry
    }

    fn lock(&self, flake: &str, old: Option<&str>) -> LockOutcome {
        self.run(FlakeLocker::new(flake, old)).unwrap()
    }

    fn run(&self, locker: FlakeLocker) -> Result<LockOutcome, String> {
        let result = locker.resolve(|request| self.fake.send(request));
        result.map_err(|err| err.to_string())
    }
}

/// The locked revisions and followed inputs by input path.
fn view(lock: &str) -> Vec<String> {
    let graph = Graph::parse(lock).unwrap();
    let flat = graph.flatten().unwrap().into_iter();
    flat.map(|(path, target)| match target {
        Flat::Follows(to) => format!("{} -> {}", path.join("/"), to.join("/")),
        Flat::Locked(locked) => {
            let rev = locked["rev"].as_str().unwrap();
            format!("{} {}", path.join("/"), letter(rev))
        }
    })
    .collect()
}

fn letter(rev: &str) -> &str {
    &rev[..1]
}

const KEPT: &str = "keeps its locked revision, because jdix does not look up 'flake:nixpkgs' in \
                    a flake registry";
const MISSING: &str = "is not locked: only the arguments of 'outputs' name it, and jdix does not \
                       look up 'flake:nixpkgs' in a flake registry";

#[test]
fn an_entry_stays_when_other_inputs_change() {
    let (a, b, c) = (letter(REV_A), letter(REV_B), letter(REV_C));
    // Nix also makes an input of an argument with a default.
    for arguments in [", a, nixpkgs", ", nixpkgs, ...", ", a, nixpkgs ? null"] {
        let mut setup = Setup::new();
        let flake = root(&input("a"), arguments);
        let plain = setup.lock(&root(&input("a"), ", ..."), None);
        let old = setup.with_entry(plain.lock(), None);

        // Nothing to do. The hash is that of the old entry.
        let same = FlakeLocker::new(&flake, Some(&old))
            .resolve(offline)
            .unwrap();
        assert!(
            !same.should_write() && same.warnings().is_empty(),
            "{same:?}"
        );
        assert_eq!(same.lock(), old);
        if !arguments.contains('?') {
            assert_eq!(evaluates(&setup.fake, &flake, &old), Ok(true));
        }

        // Another input is new, gone or updated.
        let more = root(&(input("a") + &input("b")), arguments);
        let more = setup.lock(&more.replace(", a", ", a, b"), Some(&old));
        let entries = [format!("a {a}"), format!("b {a}"), format!("nixpkgs {c}")];
        assert_eq!(view(more.lock()), entries);
        let less = root("", arguments);
        let less = setup.lock(&less.replace(", a", ""), Some(more.lock()));
        assert_eq!(view(less.lock()), [format!("nixpkgs {c}")]);

        setup.moved();
        let locker = FlakeLocker::new(&flake, Some(&old)).update_inputs(["a"]);
        let updated = setup.run(locker).unwrap();
        assert!(updated.warnings().is_empty(), "{updated:?}");
        assert_eq!(
            view(updated.lock()),
            [format!("a {b}"), format!("nixpkgs {c}")]
        );
        assert_eq!(json(updated.lock())["nodes"]["nixpkgs"], setup.entry());
        assert_eq!(updated.changes().len(), 1);

        // Nix looks it up again for these. jdix says that it does not.
        let all = setup
            .run(FlakeLocker::new(&flake, Some(&old)).update_all())
            .unwrap();
        assert_eq!(all.lock(), updated.lock());
        assert_eq!(all.warnings(), [format!("input 'nixpkgs' {KEPT}")]);
        let locker = FlakeLocker::new(&flake, Some(&old)).update_inputs(["nixpkgs"]);
        let error = setup.run(locker).unwrap_err();
        assert!(error.contains("flake registry lookups"), "{error}");
    }

    // Without such an argument, the entry goes. So does one of another reference.
    let setup = Setup::new();
    let old = setup.with_entry(setup.lock(&root("", ""), None).lock(), None);
    for arguments in ["", ", ..."] {
        let gone = setup.lock(&root("", arguments), Some(&old));
        assert!(view(gone.lock()).is_empty());
        assert!(gone.warnings().is_empty());
    }
    let other = old.replace(r#""id": "nixpkgs""#, r#""id": "other""#);
    let gone = setup.lock(&root("", ", nixpkgs"), Some(&other));
    assert!(view(gone.lock()).is_empty());
    assert_eq!(gone.warnings(), [format!("input 'nixpkgs' {MISSING}")]);
}

#[test]
fn a_missing_entry_is_not_looked_up() {
    let setup = Setup::new();
    let flake = root(&input("a"), ", a, nixpkgs");
    let new = setup.lock(&flake, None);
    assert_eq!(view(new.lock()), [format!("a {}", letter(REV_A))]);
    assert_eq!(new.warnings(), [format!("input 'nixpkgs' {MISSING}")]);

    // An override gives it a source.
    let nixpkgs = format!("github:NixOS/nixpkgs/{REV_C}");
    let locker = FlakeLocker::new(&flake, None).override_input("nixpkgs", &nixpkgs);
    let given = setup.run(locker).unwrap();
    assert!(given.warnings().is_empty(), "{given:?}");
    assert_eq!(view(given.lock()).len(), 2);
}

#[test]
fn an_input_can_follow_an_argument() {
    let setup = Setup::new();
    let inputs = input("sub") + r#"inputs.sub.inputs.nixpkgs.follows = "nixpkgs"; "#;
    let flake = root(&inputs, ", sub, nixpkgs");
    let plain = setup.lock(&root(&input("a"), ", a"), None);
    let old = setup.with_entry(plain.lock(), None);
    let new = setup.lock(&flake, Some(&old));
    let (a, c) = (letter(REV_A), letter(REV_C));
    let entries = [
        format!("nixpkgs {c}"),
        format!("sub {a}"),
        format!("sub/b {a}"),
        "sub/nixpkgs -> nixpkgs".to_owned(),
    ];
    assert_eq!(view(new.lock()), entries);
    assert_eq!(evaluates(&setup.fake, &flake, new.lock()), Ok(true));
}

#[test]
fn an_entry_of_an_input_stays() {
    let mut setup = Setup::new();
    let (a, b, c) = (letter(REV_A), letter(REV_B), letter(REV_C));
    let flake = root(&input("sub"), ", sub");
    let first = setup.lock(&flake, None);
    assert_eq!(
        view(first.lock()),
        [format!("sub {a}"), format!("sub/b {a}")]
    );
    assert_eq!(first.warnings(), [format!("input 'sub/nixpkgs' {MISSING}")]);
    let old = setup.with_entry(first.lock(), Some("sub"));
    assert_eq!(evaluates(&setup.fake, &flake, &old), Ok(true));
    let entries = |rev, b| {
        [
            format!("sub {rev}"),
            format!("sub/b {b}"),
            format!("sub/nixpkgs {c}"),
        ]
    };

    // Also if the flake of the input is read again, because an override is new or gone.
    let more = r#"inputs.sub.inputs.b.url = "github:o/a"; "#;
    let more = root(&(input("sub") + more), ", sub");
    let more = setup.lock(&more, Some(&old));
    assert_eq!(view(more.lock()), entries(a, a));
    let follow = r#"inputs.sub.inputs.b.follows = "a"; "#;
    let follow = root(&(input("a") + &input("sub") + follow), ", a, sub");
    let follow = setup.lock(&follow, Some(&old));
    let gone = setup.lock(&flake, Some(follow.lock()));
    for new in [&follow, &gone] {
        assert!(new.warnings().is_empty(), "{new:?}");
        assert!(view(new.lock()).contains(&format!("sub/nixpkgs {c}")));
    }

    setup.moved();
    let locker = FlakeLocker::new(&flake, Some(&old)).update_inputs(["sub/b"]);
    let nested = setup.run(locker).unwrap();
    assert_eq!(view(nested.lock()), entries(a, b));
    for locker in [
        FlakeLocker::new(&flake, Some(&old)).update_inputs(["sub"]),
        FlakeLocker::new(&flake, Some(&old)).update_all(),
    ] {
        let updated = setup.run(locker).unwrap();
        assert_eq!(view(updated.lock()), entries(b, b));
        assert_eq!(updated.warnings(), [format!("input 'sub/nixpkgs' {KEPT}")]);
        assert_eq!(evaluates(&setup.fake, &flake, updated.lock()), Ok(true));
    }

    // The input's own lock comes first, as in Nix.
    let own = setup.lock(&root(&input("b"), ", b"), None);
    let own = setup.with_entry(own.lock(), None).replace(REV_C, REV_D);
    let files = [
        ("flake.nix", SUB.as_bytes()),
        ("flake.lock", own.as_bytes()),
    ];
    setup.fake.github("o", "sub", REV_B, &files);
    let locker = FlakeLocker::new(&flake, Some(&old)).update_inputs(["sub"]);
    let updated = setup.run(locker).unwrap();
    assert!(updated.warnings().is_empty(), "{updated:?}");
    let entry = format!("sub/nixpkgs {}", letter(REV_D));
    assert!(view(updated.lock()).contains(&entry));
}
