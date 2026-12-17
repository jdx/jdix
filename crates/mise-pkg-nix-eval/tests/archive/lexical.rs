use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

fn evaluate(expr: &str) -> Result<Value, Error> {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    Nix2_36.evaluate_archive(expr, &source)
}

#[test]
fn repeated_variable_lookups_read_the_current_call_frame() {
    let expr = r#"
        with { choice = 100; };
        let
          wrap = x: { inherit x; };
          read = scope: args@{ value, extra ? value + 1, ... }:
            with scope; [ value extra (wrap value).x (args.value + extra) choice ];
        in [
          (read { value = 0; choice = 1; } { a = 0; value = 2; })
          (read {} { value = 5; extra = 7; })
          (read { choice = 9; } { value = 10; z = 0; })
        ]
    "#;
    let expected = [[2, 3, 2, 5, 1], [5, 7, 5, 12, 100], [10, 11, 10, 21, 9]];
    assert_eq!(
        evaluate(expr),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|items| Value::List(items.into_iter().map(Value::Int).collect()))
                .collect()
        ))
    );
}

#[test]
fn failed_variable_forcing_does_not_cache_the_thunk() {
    let expr = r#"
        let
          read = x: let y = x; in y;
          failed = builtins.tryEval (read (throw "first"));
        in if failed.success then 0 else read 42
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Int(42)));
}

#[test]
fn only_lexical_hits_can_skip_repeated_identifier_comparisons() {
    let name = "v".repeat(100_000);
    let calls = "read 0 + ".repeat(100);
    let lexical = format!("let {name} = 1; read = x: {name}; in {calls}0");
    assert_eq!(evaluate(&lexical), Ok(Value::Int(100)));
    let dynamic =
        format!("let attrs = {{ {name} = 1; }}; read = x: with attrs; {name}; in {calls}0");
    assert_eq!(evaluate(&dynamic), Err(Error::Limit));
}

#[test]
fn curried_calls_keep_captured_arguments_across_with_and_shadowing() {
    let expr = r#"
        let
          make = outer: with { outer = 99; extra = outer + 1; }; inner:
            [ outer inner extra ((outer: outer) inner) ];
          one = make 1;
          ten = make 10;
        in one 2 ++ ten 3 ++ one 4
    "#;
    let expected = [1, 2, 2, 2, 10, 3, 11, 3, 1, 4, 2, 4];
    assert_eq!(
        evaluate(expr),
        Ok(Value::List(expected.into_iter().map(Value::Int).collect()))
    );
}

#[test]
fn let_closures_keep_their_own_recursive_and_inherited_bindings() {
    let expr = r#"
        let
          capture = input:
            let
              result = first + last + input;
              inherit (parts) first last;
              inherit input;
              parts.last = input + 2;
              parts.first = input + 1;
              unused = throw "lazy";
            in extra: result + extra;
          a = capture 2;
          b = capture 10;
        in [ (a 1) (b 2) (a 3) ]
    "#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::List(vec![
            Value::Int(10),
            Value::Int(35),
            Value::Int(12)
        ]))
    );
}
