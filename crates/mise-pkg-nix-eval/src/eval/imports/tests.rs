use super::{Bundle, Eval, Head, Thunk};
use crate::bundle::ROOT;
use crate::{Error, Result, Value};
use std::collections::BTreeMap;
use std::rc::Rc;

type Files = BTreeMap<String, String>;

// Only tests wire a second, synthetic outputs function into an argument.
// Exercise both sets of imports in one evaluator without admitting any
// unverified input through the package planners.
fn paired(app: &Files, dep: &Files) -> Result<Value> {
    let mut bundle = Bundle::new(app)?;
    let child = bundle.add_tree(dep, true)?;
    let root = bundle.root()?;
    let (mut eval, globals) = Eval::new(root, bundle.order(), false, Some(&bundle))?;

    let child_id = eval.module(child, ROOT)?;
    let child = eval.force(child_id, 0)?;
    let outputs = eval.select(child, "outputs", 0)?;
    let empty = eval.push(Thunk::Done(Head::Set(Rc::default())));
    let dep = eval.apply(outputs, empty, 0)?;
    let dep = eval.push(Thunk::Done(dep));

    let app = eval.evaluate(root, &globals, 0)?;
    let outputs = eval.select(app, "outputs", 0)?;
    let args = eval.push(Thunk::Done(Head::Set(Rc::new(
        vec![("dep".into(), dep)].into(),
    ))));
    let result = eval.apply(outputs, args, 0)?;
    eval.materialize(result, &mut Vec::new())
}

fn files(output: &str, extra: &[(&str, &str)]) -> Files {
    let mut tree = Files::from([(ROOT.into(), format!("{{ outputs = args: {output}; }}"))]);
    for &(name, text) in extra {
        tree.insert(name.into(), text.into());
    }
    tree
}

#[test]
fn closures_and_paths_keep_their_defining_tree_across_calls() {
    let app = Files::from([
        (
            ROOT.into(),
            include_str!("../../../tests/fixtures/source-trees/app/flake.nix").into(),
        ),
        (
            "lib/default.nix".into(),
            include_str!("../../../tests/fixtures/source-trees/app/lib/default.nix").into(),
        ),
        (
            "label.nix".into(),
            include_str!("../../../tests/fixtures/source-trees/app/label.nix").into(),
        ),
    ]);
    let dep = Files::from([
        (
            ROOT.into(),
            include_str!("../../../tests/fixtures/source-trees/dep/flake.nix").into(),
        ),
        (
            "lib/default.nix".into(),
            include_str!("../../../tests/fixtures/source-trees/dep/lib/default.nix").into(),
        ),
        (
            "label.nix".into(),
            include_str!("../../../tests/fixtures/source-trees/dep/label.nix").into(),
        ),
    ]);
    let labels =
        ["app", "dep", "app", "dep", "dep", "app"].map(|label| Value::String(label.into()));
    assert_eq!(
        paired(&app, &dep),
        Ok(Value::Attrs(BTreeMap::from([(
            "labels".into(),
            Value::List(labels.into())
        )])))
    );
}

#[test]
fn neither_missing_files_nor_parent_components_can_cross_tree_roots() {
    let app = files(
        "(import ./private) + args.dep.value",
        &[("private", r#""app""#)],
    );
    let dep = files("{ value = import ./private; }", &[]);
    assert_eq!(
        paired(&app, &dep),
        Err(Error::MissingSource("private".into()))
    );
    let dep = files(
        "{ value = import ./sub; }",
        &[("sub/default.nix", "import ../../private")],
    );
    assert_eq!(paired(&app, &dep), Err(Error::InvalidSourcePath));

    let app = files("args.dep.value + (import ./private)", &[]);
    let dep = files("{ value = import ./private; }", &[("private", r#""dep""#)]);
    assert_eq!(
        paired(&app, &dep),
        Err(Error::MissingSource("private".into()))
    );
}

#[test]
fn directories_cycles_and_scope_are_local_to_each_tree() {
    let app = files("(import ./item) + args.dep.value", &[("item", r#""app""#)]);
    let mut dep = files(
        "{ value = import ./item; }",
        &[("item/default.nix", r#""dep""#)],
    );
    assert_eq!(paired(&app, &dep), Ok(Value::String("appdep".into())));
    dep.insert("item/default.nix".into(), "import ./.".into());
    assert_eq!(paired(&app, &dep), Err(Error::Recursion));
    dep.insert("item/default.nix".into(), "args".into());
    assert_eq!(paired(&app, &dep), Err(Error::Undefined("args".into())));
}

#[test]
fn file_and_byte_limits_cover_all_trees_including_unused_entries() {
    let app = files("null", &[]);
    let mut dep = files("{}", &[]);
    for n in 0..126 {
        dep.insert(n.to_string(), String::new());
    }
    assert!(paired(&app, &dep).is_ok());
    dep.insert("extra".into(), String::new());
    assert!(Bundle::new(&dep).is_ok());
    assert_eq!(paired(&app, &dep), Err(Error::Limit));

    let mut dep = files("{}", &[]);
    let available = crate::parse::MAX_SOURCE - app[ROOT].len() - dep[ROOT].len();
    dep.insert("unused".into(), " ".repeat(available));
    assert!(paired(&app, &dep).is_ok());
    dep.get_mut("unused").unwrap().push(' ');
    assert!(Bundle::new(&dep).is_ok());
    assert_eq!(paired(&app, &dep), Err(Error::Limit));
}

#[test]
fn invalid_tree_admission_does_not_consume_slots_or_budget() {
    let root = files("null", &[]);
    let mut incomplete = Files::new();
    for n in 0..127 {
        incomplete.insert(n.to_string(), String::new());
    }
    let valid = files("{}", &[]);
    let mut bundle = Bundle::new(&root).unwrap();
    assert!(matches!(
        bundle.add_tree(&incomplete, true), Err(Error::MissingSource(name)) if name == ROOT
    ));
    let tree = bundle.add_tree(&valid, true).unwrap();
    assert!(bundle.load(tree, ROOT).is_ok());
}

#[test]
fn token_limits_are_shared_and_undemanded_modules_stay_unparsed() {
    let many = format!(r#"let unused = [ {} ]; in "ok""#, "0 ".repeat(66_000));
    let dep = files("{ value = import ./large; }", &[("large", &many)]);
    let app = files("import ./large", &[("large", &many)]);
    assert_eq!(paired(&app, &dep), Ok(Value::String("ok".into())));
    let app = files("(import ./large) + args.dep.value", &[("large", &many)]);
    assert_eq!(paired(&app, &dep), Err(Error::Limit));
}

#[test]
fn aliases_share_work_only_within_a_tree() {
    // One sum fits the evaluator's work budget. A second sum will exceed it.
    let costly = format!(
        r#"let s = "{}"; sum = {}s; in if sum == sum then "x" else "y""#,
        "z".repeat(4096),
        "s + ".repeat(47)
    );
    let files_with_sum = |output| files(output, &[("lib/default.nix", &costly)]);
    let dep = files_with_sum("{ value = import ./lib; }");
    let app = files_with_sum("(import ./lib) + (import ./lib/default.nix)");
    assert_eq!(paired(&app, &dep), Ok(Value::String("xx".into())));
    let app = files_with_sum("(import ./lib) + args.dep.value");
    assert_eq!(paired(&app, &dep), Err(Error::Limit));
}
