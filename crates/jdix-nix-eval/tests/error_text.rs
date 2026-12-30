//! What an error shows is safe to print, and what Nix code gets is not changed.
use jdix_nix_eval::{CompatibilityTarget, Error, Expression, Output, Printed};

const NAME: &str = "a\u{1b}[2J\nerror: \u{202e}b'";
const SHOWN: &str = r"a\u{1b}[2J\u{a}error: \u{202e}b'";

fn evaluate(source: &str, output: Output) -> Result<Printed, Error> {
    let mut expression = Expression::new(source);
    expression.output = output;
    CompatibilityTarget::Nix2_36.evaluate_printed(&expression)
}

#[test]
fn names_are_escaped_once_on_one_line() {
    let name = || NAME.to_owned();
    for error in [
        Error::MissingAttribute(vec![name()]),
        Error::SourceRead(name()),
        Error::PureEval(name()),
        Error::Fetch(name()),
        Error::FetchUnavailable(name()),
        Error::LookupPath(name()),
        Error::UnsupportedBuiltin(name()),
        Error::UnavailableInput {
            input: "x".into(),
            reason: name(),
        },
        Error::UnrealizedOutput {
            drv_path: name(),
            output: name(),
        },
        Error::no_package(name(), "x86_64-linux"),
    ] {
        let text = error.to_string();
        assert!(text.contains(SHOWN), "{text:?}");
        assert!(!text.contains(['\n', '\u{1b}', '\u{202e}']), "{text:?}");
    }
    // These quote the name as Rust does.
    for error in [
        Error::Undefined(name()),
        Error::Missing(name()),
        Error::Duplicate(name()),
        Error::Unexpected(name()),
        Error::MissingSource(name()),
    ] {
        let text = error.to_string();
        assert!(text.contains(&format!("{NAME:?}")), "{text:?}");
    }
    let at = Error::At {
        file: name(),
        line: 1,
        column: 2,
        error: Box::new(Error::Overflow),
    };
    let expected = format!("integer overflow\n  while evaluating the code at {SHOWN}:1:2");
    assert_eq!(at.to_string(), expected);
}

#[test]
fn a_throw_keeps_its_lines() {
    let ordinary = "Too old.\r\n\n\trun “x” in 'é'\n";
    assert_eq!(Error::Throw(ordinary.into()).to_string(), ordinary);
    let abort = Error::Abort(ordinary.into()).to_string();
    assert_eq!(abort, format!("evaluation aborted: {ordinary}"));
    let throw = Error::Throw("a\n\u{1b}[2J\u{202e}\r".into());
    assert_eq!(throw.to_string(), "a\n\\u{1b}[2J\\u{202e}\\u{d}");
}

#[test]
fn values_keep_the_text_of_an_error() {
    let source = r#"let x = throw (builtins.fromJSON "\"a\\u001bb\""); in "#;
    let error = evaluate(&format!("{source} x"), Output::Display).unwrap_err();
    assert_eq!(error.root(), &Error::Throw("a\u{1b}b".into()));
    assert_eq!(error.root().to_string(), r"a\u{1b}b");
    // `nix eval` prints it as a part of the value.
    let printed = evaluate(&format!("{source} {{ inherit x; }}"), Output::Display).unwrap();
    let Printed::Attrs(attrs) = &printed else {
        panic!("{printed:?}");
    };
    assert!(format!("{attrs:?}").contains(r"Error("), "{attrs:?}");
    assert!(
        printed.to_string().contains("«error: a\u{1b}b»"),
        "{printed}"
    );
    let tried = evaluate(&format!("{source} builtins.tryEval x"), Output::Json).unwrap();
    assert_eq!(
        tried.to_json().unwrap().to_string(),
        r#"{"success":false,"value":false}"#
    );
}

#[test]
fn the_command_to_track_a_file_is_quoted_for_a_shell() {
    let command = |path: &str, repository: &str, ignored| {
        let error = Error::UntrackedSource {
            path: path.into(),
            repository: repository.into(),
            ignored,
        };
        let text = error.to_string();
        let (_, command) = text.split_once("run:\n\n").unwrap();
        command.to_owned()
    };
    for (path, repository, expected) in [
        // As Nix prints it.
        (
            "dir/é x.nix",
            "/a b",
            r#"git -C "/a b" add -N "dir/é x.nix""#,
        ),
        ("it's.nix", "/a", r#"git -C "/a" add -N "it's.nix""#),
        (
            "\"$(x)`y`'.nix",
            "/$HOME",
            r#"git -C '/$HOME' add -N '"$(x)`y`'\''.nix'"#,
        ),
        (
            "a\u{1b}[2J",
            "/a",
            r#"git -C "/a" --literal-pathspecs add -N -- "$(printf 'a\033[2J')""#,
        ),
        (
            "-f",
            "/a",
            r#"git -C "/a" --literal-pathspecs add -N -- "-f""#,
        ),
        (
            ":x",
            "/a",
            r#"git -C "/a" --literal-pathspecs add -N -- ":x""#,
        ),
        (
            "[a]*.nix",
            "/a",
            r#"git -C "/a" --literal-pathspecs add -N -- "[a]*.nix""#,
        ),
    ] {
        assert_eq!(command(path, repository, false), expected);
        let forced = expected.replacen("add -N", "add -f -N", 1);
        assert_eq!(command(path, repository, true), forced);
    }
}
