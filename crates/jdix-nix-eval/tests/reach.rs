#![cfg(feature = "verified-sources")]
//! How deep an expression can nest under each profile. The numbers were measured
//! after 1.5.0, before a call of a builtin counted for itself. Later 1.x releases
//! must not reach less far.

use jdix_nix_eval::verified::{
    ClosureProfile, Installable, SourceOptions, resolve_installable_at_with_sources as resolve,
};
use jdix_nix_eval::{
    ArchiveProfile, CompatibilityTarget::Nix2_36, Expression, evaluate, plan_locked_package,
};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;

/// A string that takes this many calls of a builtin, each inside the next one.
fn builtins(links: usize) -> String {
    let mut text = String::from("let v0 = \"ok\";");
    for link in 1..=links {
        text += &format!(" v{link} = builtins.substring 0 9 v{};", link - 1);
    }
    text + &format!(" in v{links}")
}

/// A string that takes this many calls of a function, each inside the last one.
fn calls(links: usize) -> String {
    format!("let f = n: if n == 0 then \"ok\" else f (n - 1); in f {links}")
}

fn flake(name: &str) -> String {
    format!(
        "{{ outputs = {{ self }}: {{ packages.x86_64-linux.default = derivation {{
        name = {name}; system = \"x86_64-linux\"; builder = \"/never\"; }}; }}; }}"
    )
}

type Evaluate = fn(&str) -> bool;

fn archive(profile: ArchiveProfile, text: &str) -> bool {
    let nar = nar_from_files([("a", &b""[..], false)]).unwrap();
    let hash = nar_hash(&nar);
    let source = LargeSource::verify(&nar, &hash).unwrap();
    Nix2_36
        .evaluate_archive_with_profile(text, &source, profile)
        .is_ok()
}

fn closure(profile: ClosureProfile, text: &str) -> bool {
    let nar = nar_from_files([("flake.nix", flake(text).as_bytes(), false)]).unwrap();
    let hash = nar_hash(&nar);
    let root = LargeSource::verify(&nar, &hash).unwrap();
    let options = SourceOptions {
        profile,
        ..Default::default()
    };
    let package = Installable::Package("default");
    let inputs = BTreeMap::new();
    resolve(LOCK, &root, "", &inputs, "x86_64-linux", package, options).is_ok()
}

/// Each entry point, and the links that it has to evaluate: of builtins, and of calls.
const REACH: &[(&str, Evaluate, usize, usize)] = &[
    ("evaluate", |text| evaluate(text).is_ok(), 92, 44),
    (
        "planner",
        |text| plan_locked_package(&flake(text), LOCK, "x86_64-linux", "default").is_ok(),
        91,
        44,
    ),
    (
        "archive",
        |text| archive(ArchiveProfile::Standard, text),
        188,
        92,
    ),
    (
        "archive, nixpkgs",
        |text| archive(ArchiveProfile::Nixpkgs, text),
        8_188,
        4_092,
    ),
    (
        "archive, selection",
        |text| archive(ArchiveProfile::NixpkgsSelection, text),
        8_188,
        4_092,
    ),
    (
        "closure",
        |text| closure(ClosureProfile::Standard, text),
        507,
        504,
    ),
    (
        "closure, nixpkgs",
        |text| closure(ClosureProfile::Nixpkgs, text),
        8_187,
        8_184,
    ),
    (
        "expression",
        |text| Nix2_36.evaluate_printed(&Expression::new(text)).is_ok(),
        187,
        92,
    ),
];

#[test]
fn no_profile_reaches_less_far_than_before() {
    // As the main thread of a program, whatever the harness uses.
    let run = || {
        for (name, evaluate, most_builtins, most_calls) in REACH {
            assert!(evaluate(&builtins(*most_builtins)), "{name}");
            assert!(evaluate(&calls(*most_calls)), "{name}");
        }
    };
    let worker = std::thread::Builder::new().stack_size(8 << 20);
    worker.spawn(run).unwrap().join().unwrap();
}
