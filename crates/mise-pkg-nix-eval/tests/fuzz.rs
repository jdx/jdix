//! Property tests for the Nix parser, evaluator and flake.lock reader.
//! Run longer with `mise run fuzz` or `PROPTEST_CASES=100000`.

use mise_pkg_nix_eval::{evaluate, evaluate_output, locked_inputs};
use proptest::collection::vec;
use proptest::prelude::*;
use std::collections::BTreeMap;

const TOKENS: &[&str] = &[
    "let", "in", "rec", "with", "inherit", "if", "then", "else", "assert", "or", "{", "}", "[",
    "]", "(", ")", ";", "=", ":", ".", "?", "@", ",", "...", "+", "-", "*", "/", "++", "//", "==",
    "!=", "<", "<=", ">", ">=", "&&", "||", "!", "->", "\"", "\"s\"", "\"${", "''", "''x''", "${",
    "x", "y", "a", "b", "_", "builtins", "map", "true", "false", "null", "0", "1", "2", "42", "-1",
    "1.5", "./p", "../p", "throw", "\"msg\"", "import", "self", "outputs", "#", "/*", "*/", "\n",
    "\\",
];

/// Token soup reaches deeper into the parser than random characters.
fn soup() -> impl Strategy<Value = String> {
    vec(prop::sample::select(TOKENS), 0..48).prop_map(|tokens| tokens.join(" "))
}

/// Small well-formed programs reach the evaluator.
fn program() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("x".to_owned()),
        Just("1".to_owned()),
        Just("\"s\"".to_owned()),
        Just("[ ]".to_owned()),
        Just("{ }".to_owned()),
        Just("null".to_owned()),
        Just("true".to_owned()),
    ];
    leaf.prop_recursive(6, 64, 3, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} + {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} // {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} ++ {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} == {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("[ {a} {b} ]")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("{{ a = {a}; b = {b}; }}")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("(let x = {a}; in {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("((x: {b}) {a})")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(c, a, b)| format!("(if {c} then {a} else {b})")),
            inner.clone().prop_map(|a| format!("({a}).a or {a}")),
            inner.clone().prop_map(|a| format!("\"${{{a}}}\"")),
            inner
                .clone()
                .prop_map(|a| format!("(rec {{ x = {a}; y = x; }}).y")),
            inner
                .clone()
                .prop_map(|a| format!("(builtins.map (x: {a}) [ 1 2 ])")),
            inner.clone().prop_map(|a| format!("(builtins.typeOf {a})")),
            inner.prop_map(|a| format!("(with {{ x = 2; }}; {a})")),
        ]
    })
}

const LOCK: &str = include_str!("fixtures/locked/flake.lock");

proptest! {
    #[test]
    fn fuzz_arbitrary_text_never_panics(source in any::<String>()) {
        let _ = evaluate(&source);
    }

    #[test]
    fn fuzz_token_soup_is_deterministic(source in soup()) {
        prop_assert_eq!(evaluate(&source), evaluate(&source));
    }

    #[test]
    fn fuzz_programs_are_deterministic(source in program()) {
        let first = evaluate(&source);
        prop_assert_eq!(&first, &evaluate(&source));
        // A flake wrapper selects the same data without forcing anything else.
        let flake = format!("{{ outputs = {{ ... }}: {{ v = {source}; t = throw \"x\"; }}; }}");
        if let Ok(value) = first {
            prop_assert_eq!(evaluate_output(&flake, &BTreeMap::new(), &["v"]), Ok(value));
        }
    }

    #[test]
    fn fuzz_mutated_locks_never_panic(
        edits in vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let mut bytes = LOCK.as_bytes().to_vec();
        for (at, value) in edits {
            let i = at.index(bytes.len());
            bytes[i] = value;
        }
        if let Ok(lock) = std::str::from_utf8(&bytes) {
            let _ = locked_inputs::resolve(lock);
        }
    }

    #[test]
    fn fuzz_arbitrary_locks_never_panic(lock in any::<String>()) {
        prop_assert!(locked_inputs::resolve(&lock).is_err());
    }
}
