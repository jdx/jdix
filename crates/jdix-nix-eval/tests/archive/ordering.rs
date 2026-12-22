use super::{Nix2_36, PIN, fixture};
use jdix_nix_eval::{Error, Value};
use jdix_store::source::LargeSource;

fn eval(expr: &str) -> Result<Value, Error> {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    Nix2_36.evaluate_archive(expr, &source)
}

// The orders of these names are those of Nix 2.36.0.
#[test]
fn paths_order_by_the_bytes_of_their_whole_text() {
    for expr in [
        // '!', '-' and '.' sort before '/', and letters after it.
        r#"map baseNameOf (builtins.sort (a: b: a < b)
             [ ./d/b ./d/a.b ./d/aB ./d/a-b (./d + "/a!b") ./d/a ])
           == [ "a" "a!b" "a-b" "a.b" "aB" "b" ]"#,
        "./d/a-b < ./d/a/b && ./d/a.b < ./d/a/b && !(./d/a/b < ./d/a-b)",
        "./d/a/b < ./d/aB",
        "./d/a < ./d/a/b && !(./d/a/b < ./d/a)",
        "!(./d < ./d) && ./d <= ./d && ./d >= ./d && !(./d > ./d)",
        "./. < ./d && !(./d < ./.) && ./. <= ./.",
        // The files need not exist.
        "./missing > ./lib && builtins.lessThan ./lib ./missing",
    ] {
        assert_eq!(eval(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn verified_and_lexical_paths_order_by_their_absolute_text() {
    for expr in [
        "/a-b < /a/b && /a < /b && /. < /a && !(/a < /.)",
        "/a < ./d && !(./d < /a) && ./d < /zz && !(/zz < ./d)",
        "/nix/store < ./. && !(./. < /nix/store)",
        "/nix/store-x < ./. && !(./. < /nix/store-x)",
        "dirOf ./. < ./. && ./. < ./lib",
        r#"let r = /. + "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-x";
           in ./lib < r && !(r < ./lib)"#,
    ] {
        assert_eq!(eval(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn paths_order_only_with_paths() {
    for expr in [
        r#"./lib < "a""#,
        r#""a" < ./lib"#,
        r#"/a < "/b""#,
        "./lib < 1",
        "./lib < null",
        "./lib >= { }",
        r#"[ ./lib ] < [ "a" ]"#,
        "./lib < toString ./lib",
    ] {
        assert!(matches!(eval(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn lists_and_closure_keys_order_paths() {
    for expr in [
        "[ ./d/a 1 ] < [ ./d/a 2 ]",
        "[ ./d/a ] < [ ./d/b ] && !([ ./d/b ] < [ ./d/a ])",
        "!([ ./d/a/b ] < [ ./d/a-b ])",
        "[ ./d/a (throw \"unused\") ] < [ ./d/b ]",
        "builtins.length (builtins.genericClosure {
           startSet = [ { key = ./d/a; } { key = ./d/b; } { key = ./d/a; } ];
           operator = _: [ ];
         }) == 2",
    ] {
        assert_eq!(eval(expr), Ok(Value::Bool(true)), "{expr}");
    }
}
