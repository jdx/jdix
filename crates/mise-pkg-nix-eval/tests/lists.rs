use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn list_literals_preserve_order_and_accept_whitespace_items() {
    assert_eq!(
        evaluate("[ 3 1 4 ]"),
        Ok(Value::List(vec![
            Value::Int(3),
            Value::Int(1),
            Value::Int(4)
        ]))
    );
    assert_eq!(evaluate("[ ]"), Ok(Value::List(vec![])));
}

#[test]
fn list_items_can_be_nested_sets_lists_and_selections() {
    assert_eq!(
        evaluate("[ { n = 2; } [ 3 4 ] { a.b = 5; }.a.b ]"),
        Ok(Value::List(vec![
            Value::Attrs([("n".into(), Value::Int(2))].into()),
            Value::List(vec![Value::Int(3), Value::Int(4)]),
            Value::Int(5),
        ]))
    );
}

#[test]
fn list_items_accept_parenthesized_expressions_and_function_calls() {
    assert_eq!(
        evaluate("let inc = x: x + 1; in [ (1 + 2) (inc 4) ]"),
        Ok(Value::List(vec![Value::Int(3), Value::Int(5)]))
    );
}

#[test]
fn length_and_elem_at_use_nix_list_indexing() {
    assert_eq!(evaluate("builtins.length [ 7 8 9 ]"), Ok(Value::Int(3)));
    assert_eq!(evaluate("builtins.elemAt [ 7 8 9 ] 1"), Ok(Value::Int(8)));
    assert_eq!(evaluate("builtins.elemAt [ 7 8 9 ] 0"), Ok(Value::Int(7)));
    assert_eq!(evaluate("builtins.elemAt [ 7 8 9 ] 2"), Ok(Value::Int(9)));
}

#[test]
fn list_builtins_force_only_the_list_and_index_needed() {
    assert_eq!(
        evaluate("builtins.length [ (throw \"unused\") 2 ]"),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate("builtins.elemAt [ 7 (throw \"selected\") 9 ] 0"),
        Ok(Value::Int(7))
    );
    assert_eq!(
        evaluate("builtins.elemAt [ 7 (throw \"selected\") 9 ] 1"),
        Err(Error::Throw("selected".into()))
    );
}

#[test]
fn list_builtins_reject_wrong_types_and_out_of_bounds_indices() {
    assert!(matches!(evaluate("builtins.length 1"), Err(Error::Type(_))));
    assert!(matches!(
        evaluate("builtins.elemAt 1 0"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate("builtins.elemAt [ 1 ] true"),
        Err(Error::Type(_))
    ));
    assert_eq!(evaluate("builtins.elemAt [ 1 ] 1"), Err(Error::Index(1)));
    assert_eq!(
        evaluate("builtins.elemAt [ 1 ] (-1)"),
        Err(Error::Index(-1))
    );
}

#[test]
fn concatenate_without_forcing_items() {
    let source = r#"let xs = [ (throw "unused") ]; in builtins.elemAt (xs ++ [ 3 ] ++ xs) 1"#;
    assert_eq!(evaluate(source), Ok(Value::Int(3)));
    assert_eq!(
        evaluate("let f = x: x; in builtins.length [ f 3 ]"),
        Ok(Value::Int(2))
    );
    assert!(matches!(evaluate("[ 1 + 2 ]"), Err(Error::Syntax { .. })));
    assert!(matches!(evaluate("[ 1 ] ++ 2"), Err(Error::Type(_))));
    assert_eq!(
        evaluate("let xs = [ xs ]; in builtins.length xs"),
        Ok(Value::Int(1))
    );
    assert_eq!(evaluate("let xs = [ xs ]; in xs"), Err(Error::Recursion));
}

#[test]
fn list_expansion_and_nesting_are_bounded() {
    assert_eq!(evaluate(&"[".repeat(5_000)), Err(Error::Limit));
    for body in ["[ x x ]", "x ++ x", "builtins.concatLists [ x x ]"] {
        let source = format!(
            "let dup = x: {body}; in {} [ 1 ] {}",
            "dup (".repeat(22),
            ")".repeat(22)
        );
        assert_eq!(evaluate(&source), Err(Error::Limit));
    }
}

#[test]
fn concat_lists_removes_one_layer_and_shares_items() {
    assert_eq!(evaluate("builtins.concatLists []"), Ok(Value::List(vec![])));
    assert_eq!(
        evaluate("builtins.concatLists [ [] [ 1 [ 2 ] ] [] [ 3 ] ]"),
        evaluate("[ 1 [ 2 ] 3 ]")
    );
    // Functions compare equal inside a list only when they share identity.
    assert_eq!(
        evaluate("let items = [ (x: x) ]; in builtins.concatLists [ [] items ] == items"),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate("let xs = builtins.concatLists [ [ xs ] [ 2 ] ]; in builtins.length xs"),
        Ok(Value::Int(2))
    );
}

#[test]
fn concat_lists_demands_every_list_in_order_but_leaves_elements_lazy() {
    assert_eq!(
        evaluate(r#"builtins.elemAt (builtins.concatLists [ [ (throw "item") ] [ 2 ] ]) 1"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"builtins.elemAt (builtins.concatLists [ [ 1 ] (throw "later") ]) 0"#),
        Err(Error::Throw("later".into()))
    );
    for expr in [
        "builtins.concatLists true",
        r#"builtins.concatLists [ 1 (throw "later") ]"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
    assert_eq!(
        evaluate("let xs = builtins.concatLists [ [ 1 ] xs ]; in builtins.length xs"),
        Err(Error::Recursion)
    );
}

#[test]
fn repeated_empty_lists_still_consume_work() {
    let empty_lists = "empty ".repeat(2000);
    let repeats = "xs ".repeat(150);
    let expr = format!(
        "let empty = []; xs = [ {empty_lists} ]; in builtins.length (builtins.concatLists (builtins.concatLists [ {repeats} ]))"
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}
