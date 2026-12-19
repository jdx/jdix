use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn literal_split_interleaves_fields_and_capture_lists() {
    for source in [
        r#"builtins.split "-" "x86_64-linux" == ["x86_64" [] "linux"]"#,
        r#"builtins.split "-" "-a--b-" == ["" [] "a" [] "" [] "b" [] ""]"#,
        r#"builtins.split "aa" "aaaaa" == ["" [] "" [] "a"]"#,
        r#"builtins.split "λ" "aλb" == ["a" [] "b"]"#,
        r#"builtins.split "(-)" "a-b" == ["a" ["-"] "b"]"#,
        r#"builtins.split "\\." "a.b" == ["a" [] "b"]"#,
        r#"builtins.split "(\\+)" "a+b" == ["a" ["+"] "b"]"#,
        r#"builtins.split "-" "a" == ["a"]"#,
        r#"builtins.split "-" "" == [""]"#,
        r#"builtins.isFunction (builtins.split (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn split_checks_pattern_before_text_and_charges_per_match() {
    // Nix 2.36 rejects the first two. It accepts the rest, which we refuse.
    for re in [
        r"\\-", r"\\d", "a++", "[a]+?", "a|", "(|a)", "(a*)*", "a**", "()*",
    ] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.split "{re}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{re}"
        );
    }
    for source in [
        r#"builtins.split 1 (throw "unused")"#,
        r#"builtins.split "-" 1"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "(a)" "{}")"#,
            "a".repeat(35000)
        )),
        Err(Error::Limit)
    );
}

#[test]
fn literal_delimiters_need_no_pattern_limit_or_search_table() {
    // Nix 2.36 accepts both. A literal is searched directly, so neither
    // its length nor a long unmatched subject exhausts the budget.
    let long = "a".repeat(1025);
    assert_eq!(
        evaluate(&format!(r#"builtins.split "{long}" "x" == ["x"]"#)),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(&format!(
            r#"builtins.split "{long}" "x{long}y" == ["x" [] "y"]"#
        )),
        Ok(Value::Bool(true))
    );
    let subject = "a".repeat(400_000);
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "\\." "{subject}")"#
        )),
        Ok(Value::Int(1))
    );
    // A captured literal and a run of one byte are searched directly too.
    assert_eq!(
        evaluate(&format!(
            r#"builtins.split "({long})" "x{long}y" == ["x" ["{long}"] "y"]"#
        )),
        Ok(Value::Bool(true))
    );
    for delimiter in [
        "-+",
        "(-+)",
        "\\\\.+",
        "[A-Z]",
        "[A-Z]+",
        "([[:upper:]]+)",
        "]+",
        "(}+)",
    ] {
        assert_eq!(
            evaluate(&format!(
                r#"builtins.length (builtins.split "{delimiter}" "{subject}")"#
            )),
            Ok(Value::Int(1)),
            "{delimiter}"
        );
    }
    for source in [
        r#"builtins.split "(-+)" "a--b-" == ["a" ["--"] "b" ["-"] ""]"#,
        r#"builtins.split "x+" "axxxbx" == ["a" [] "b" [] ""]"#,
        r#"builtins.split "[,;]" "a,;b" == ["a" [] "" [] "b"]"#,
        r#"builtins.split "(]+)" "a]]b}" == ["a" ["]]"] "b}"]"#,
        r#"builtins.split "([A-Z]+)" "aBCdE" == ["a" ["BC"] "d" ["E"] ""]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    // Every match is still charged.
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "a" "{}")"#,
            "a".repeat(35000)
        )),
        Err(Error::Limit)
    );
}

#[test]
fn single_ascii_classes_split_one_byte_at_a_time() {
    // Verified against Nix 2.36. nixvim converts camelCase option names
    // to snake_case with the first pattern.
    for source in [
        r#"builtins.split "([A-Z])" "fooBarBAZ" == ["foo" ["B"] "ar" ["B"] "" ["A"] "" ["Z"] ""]"#,
        r#"builtins.split "([A-Z])" "" == [""]"#,
        r#"builtins.split "([A-Z])" "nocaps" == ["nocaps"]"#,
        r#"builtins.split "[A-Z]" "λAβ" == ["λ" [] "β"]"#,
        r#"builtins.split "([[:upper:]])" "camelCaseX" == ["camel" ["C"] "ase" ["X"] ""]"#,
        r#"builtins.split "[.]" "a.b" == ["a" [] "b"]"#,
        r#"builtins.split "[^a-z]" "aλ" == ["a" [] "" [] ""]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    // Nix splits multibyte characters with a negated class and returns
    // strings that aren't UTF-8.
    for pattern in ["([^A-Z])", "[[:upper:]]?"] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.split "{pattern}" "aλ""#)),
                Err(Error::Unsupported(_))
            ),
            "{pattern}"
        );
    }
}

#[test]
fn bracket_runs_split_at_the_longest_match() {
    // Verified against Nix 2.36. The first case exercises the nixpkgs
    // filename sanitization used by tree-sitter and Dart.
    for source in [
        r#"builtins.split "[^[:alnum:]+._?=-]+" "a+b/.c d?=--" == ["a+b" [] ".c" [] "d?=--"]"#,
        r#"builtins.split "[0-9]+" "12x345y67" == ["" [] "x" [] "y" [] ""]"#,
        r#"builtins.split "([0-9]+)" "a12b3" == ["a" ["12"] "b" ["3"] ""]"#,
        r#"builtins.split "([^a-z]+)" "aλ /b" == ["a" ["λ /"] "b"]"#,
        r#"builtins.split "[[:space:]]+" "λ \tβ" == ["λ" [] "β"]"#,
        r#"builtins.split "[a-z]+" "" == [""]"#,
        r#"builtins.split "[-]+" "123" == ["123"]"#,
        r#"builtins.split "[[]+" "a[[b" == ["a" [] "b"]"#,
        r#"builtins.split "[ab]*" "xaby" == ["" [] "x" [] "" [] "y" [] ""]"#,
        r#"builtins.split "[a]+b" "aab" == ["" [] ""]"#,
        r#"builtins.split "[a][b]+" "abb" == ["" [] ""]"#,
        r#"builtins.split "[a]+|bc" "abcbc" == ["" [] "" [] "" [] ""]"#,
        r#"builtins.split "([a])+" "aab" == ["" ["a"] "b"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn repeated_literals_split_like_single_byte_runs() {
    // Nix 2.36.0. nixpkgs lib.sources.sourceByGlobs splits globs on
    // "\\*+", which vimPluginsUpdater reaches.
    for source in [
        r#"builtins.split "\\*+" "**/*.py" == ["" [] "/" [] ".py"]"#,
        r#"builtins.split "\\*+" "src/**" == ["src/" [] ""]"#,
        r#"builtins.split "\\*+" "a***b*" == ["a" [] "b" [] ""]"#,
        r#"builtins.split "\\*+" "none" == ["none"]"#,
        r#"builtins.split "\\*+" "" == [""]"#,
        r#"builtins.split "(\\*+)" "a**b*c" == ["a" ["**"] "b" ["*"] "c"]"#,
        r#"builtins.split "-+" "a--b-λ---" == ["a" [] "b" [] "λ" [] ""]"#,
        r#"builtins.split "(-+)" "-x" == ["" ["-"] "x"]"#,
        r#"builtins.split " +" "  a  b " == ["" [] "a" [] "b" [] ""]"#,
        r#"builtins.split "\\.+" "a...b" == ["a" [] "b"]"#,
        // Nix repeats only the last byte of a multibyte literal.
        r#"builtins.split "λ+" "aλλb" == ["a" [] "" [] "b"]"#,
        r#"builtins.split "\\\\d+" "a\\ddb" == ["a" [] "b"]"#,
        r#"builtins.split "ab+" "abbcab" == ["" [] "c" [] ""]"#,
        r#"builtins.split "(a)+" "aab" == ["" ["a"] "b"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    // Nix 2.36 reads a doubled quantifier. We refuse it.
    for pattern in ["a++", "a*+"] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.split "{pattern}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{pattern}"
        );
    }
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "(\\*+)" "{}")"#,
            "a*".repeat(30000)
        )),
        Err(Error::Limit)
    );
}

#[test]
fn bracket_splits_reject_unsupported_forms_and_meter_every_run() {
    // Nix 2.36 accepts the lazy quantifier but no other. Bracket sets here
    // hold only ASCII bytes, a restriction of this evaluator, so `[λ]+` is
    // refused whatever Nix does with it.
    for pattern in ["[a]+?", "[z-a]+", "[λ]+", "[[:bad:]]+"] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.split "{pattern}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{pattern}"
        );
    }
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "([a]+)" "{}")"#,
            "ab".repeat(30000)
        )),
        Err(Error::Limit)
    );
}

#[test]
fn version_and_identifier_runs_match_nix_2_36() {
    for expr in [
        r#"builtins.split "(0|[1-9][0-9]*)" "010" == ["" ["0"] "" ["10"] ""]"#,
        r#"builtins.split "([a-z][a-z0-9]*)" "a9b 1λc0" == ["" ["a9b"] " 1λ" ["c0"] ""]"#,
        r#"builtins.split "(x|[x][0-9]*)" "x123" == ["" ["x123"] ""]"#,
        r#"builtins.split "([a]+|b)" "λbaaaλ" == ["λ" ["b"] "" ["aaa"] "λ"]"#,
        r#"builtins.split "[a][^b]*|a" "aλb" == ["" [] "b"]"#,
        r#"builtins.split "([^a][^b]*)" "aλb" == ["a" ["λ"] "" ["b"] ""]"#,
        r#"builtins.split "\\|" "a|b" == ["a" [] "b"]"#,
        r#"builtins.split "[^x][a]*" "xyaa" == ["x" [] ""]"#,
        r#"builtins.split "[x]*|y" "xxyz" == ["" [] "" [] "" [] "z" [] ""]"#,
        r#"builtins.split "x|[a]+|b" "xaab" == ["" [] "" [] "" [] ""]"#,
        r#"builtins.split "x|[a][b]+" "xabb" == ["" [] "" [] ""]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn run_alternatives_reject_nullable_or_partial_character_matches() {
    // Nix 2.36 accepts both. We refuse an empty branch and a doubled
    // quantifier.
    for pattern in ["[x][y]*|", "x|[a]**"] {
        let expr = format!(r#"builtins.split "{pattern}" (throw "unused")"#);
        assert!(
            matches!(evaluate(&expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
    let input = "0".repeat(30_000);
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "(0|[1-9][0-9]*)" "{input}")"#
        )),
        Err(Error::Limit)
    );
}

#[test]
fn repeated_groups_record_only_the_last_capture_in_match_order() {
    // Offline Nix 2.36.0. In a delimiter with no repeated group the
    // capture is null, and an incomplete final group stays in the field.
    for expr in [
        r#"builtins.split "/+(\\./+)*" "/usr///bin/.///.//lib/././end/." == ["" [null] "usr" [null] "bin" [".//"] "lib" ["./"] "end" [null] "."]"#,
        r#"builtins.split "a+(ba+)*" "xxaababaaYbaaazaaabba" == ["xx" ["baa"] "Yb" [null] "z" [null] "bb" [null] ""]"#,
        r#"builtins.split "/+(\\./+)*" "λ/.././ζ///.//z" == ["λ" [null] ".." ["./"] "ζ" [".//"] "z"]"#,
        r#"builtins.split "\\++(x\\++)*" "a+x+++x++" == ["a" ["x++"] ""]"#,
        r#"builtins.split "a+(ba+)*" "b" == ["b"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn repeated_delimiters_keep_the_first_longest_path_and_bounded_matches() {
    // Nix 2.36.0. A greedy repetition that finds any match stops there.
    for expr in [
        r#"builtins.split "a+(aa+)*" "aaaaa" == ["" [null] ""]"#,
        r#"builtins.split "a+(ba+)+" "abaab" == ["" ["baa"] "b"]"#,
        r#"builtins.split "a+(.a+)*" "aba.a" == ["" [".a"] ""]"#,
        r#"builtins.split "a+(bc+)*" "abccab" == ["" ["bcc"] "" [null] "b"]"#,
        r#"builtins.split "λ+(bλ+)*" "λbλλ" == ["" ["bλ"] "" [null] ""]"#,
        r#"builtins.split "(a+(ba+)*)" "abab" == ["" ["aba" "ba"] "b"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "a+(ba+)*" "{}")"#,
            "ac".repeat(30000)
        )),
        Err(Error::Limit)
    );
}

#[test]
fn space_padded_literals_consume_and_capture_only_adjacent_spaces() {
    // Cross-checked against Nix 2.36.0.
    for expr in [
        r#"builtins.split " *, *" " a, b ,c " == [" a" [] "b" [] "c "]"#,
        r#"builtins.split "( *\\|\\| *)" " a  ||   b" == [" a" ["  ||   "] "b"]"#,
        r#"builtins.split "( *\\|\\| *)" " ||   ||  z " == ["" [" ||   "] "" ["||  "] "z "]"#,
        r#"builtins.split "( *\\|\\| *)" " x\t||\ty " == [" x\t" ["||"] "\ty "]"#,
        r#"builtins.split " *, *" "   " == ["   "]"#,
        r#"builtins.split " * *" "a  b" == ["" [] "a" [] "" [] "b" [] ""]"#,
        r#"builtins.split " *a* *" "x a y" == ["" [] "x" [] "" [] "y" [] ""]"#,
        r#"builtins.split " * x *" "a x b" == ["a" [] "b"]"#,
        r#"builtins.split " *x  *" "a x  b" == ["a" [] "b"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn anchored_split_matches_empty_edges_once_and_keeps_nonempty_captures() {
    // Nix 2.36.0, including the extra empty match after a trailing run.
    for expr in [
        r#"builtins.split "^ *" "abc" == ["" [] "abc"]"#,
        r#"builtins.split "^ *" "   " == ["" [] ""]"#,
        r#"builtins.split " *$" "  λ " == ["  λ" [] "" [] ""]"#,
        r#"builtins.split "( *$)" " " == ["" [" "] "" [""] ""]"#,
        r#"builtins.split "^( *)" "  λ " == ["" ["  "] "λ "]"#,
        r#"builtins.split "( *)$" "" == ["" [""] ""]"#,
        r#"builtins.split " +$" "abc" == ["abc"]"#,
        r#"builtins.split "(^ +)" "  λ " == ["" ["  "] "λ "]"#,
        r#"builtins.split "^x" "xxx" == ["" [] "xx"]"#,
        r#"builtins.split "x$" "xxx" == ["xx" [] ""]"#,
        r#"builtins.split "$" "z\n" == ["z\n" [] ""]"#,
        r#"builtins.split "^" "" == ["" [] ""]"#,
        r#"builtins.split "(\\+|-)" "λ++-3" == ["λ" ["+"] "" ["+"] "" ["-"] "3"]"#,
        r#"builtins.split "a|b" "abc" == ["" [] "" [] "c"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn anchors_hold_anywhere_and_alternatives_are_bounded() {
    // Nix 2.36.0. Each anchor is an assertion, even when repeated or
    // inside a group.
    for expr in [
        r#"builtins.split "^.*" "ab" == ["" [] ""]"#,
        r#"builtins.split "^(x|y)" "xy" == ["" ["x"] "y"]"#,
        r#"builtins.split "(^(x))" "xx" == ["" ["x" "x"] "x"]"#,
        r#"builtins.split "a?$" "aa" == ["a" [] "" [] ""]"#,
        r#"builtins.split "a+$$" "aa" == ["" [] ""]"#,
        r#"builtins.split "^λ+" "λλ" == ["" [] "λ"]"#,
        r#"builtins.split "x|λ" "xλ" == ["" [] "" [] ""]"#,
        r#"builtins.split "^a+$" "aa" == ["" [] ""]"#,
        r#"builtins.split "x|y|z" "xyz" == ["" [] "" [] "" [] ""]"#,
        r#"builtins.split "^xy" "xyxy" == ["" [] "xy"]"#,
        r#"builtins.split "xy$" "xyxy" == ["xy" [] ""]"#,
        r#"builtins.split "a|^b" "bab" == ["" [] "" [] "b"]"#,
        r#"builtins.split "$|a" "ab" == ["" [] "b" [] ""]"#,
        r#"builtins.split "x(^a)" "xa" == ["xa"]"#,
        r#"builtins.split "(^a)" "aa" == ["" ["a"] "a"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    let input = "ab".repeat(15000);
    let expr = format!(r#"builtins.length (builtins.split "(a|b)" "{input}")"#);
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn greedy_capture_sequences_split_at_the_last_possible_boundary() {
    for expr in [
        r#"builtins.split "(.*)(T.*)" "2026T01T02" == ["" ["2026T01" "T02"] ""]"#,
        r#"builtins.split "(.*)(T.*)" "no delimiter" == ["no delimiter"]"#,
        r#"builtins.split "(.*)(T.*)" "" == [""]"#,
        r#"builtins.split "(.*)(T.*)" "T" == ["" ["" "T"] ""]"#,
        r#"builtins.split "(.*)([.]+)(.*)" "λ.ζ.tar" == ["" ["λ.ζ" "." "tar"] ""]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in [
        r#"builtins.split "(.*)(.*)" "ab" == ["" ["ab" ""] "" ["" ""] ""]"#,
        r#"builtins.split "(.*)(T?.*)" "aTb" == ["" ["aTb" ""] "" ["" ""] ""]"#,
        r#"builtins.split "(.*)(T|a.*)" "xTa1" == ["" ["xT" "a1"] ""]"#,
        r#"builtins.split "(.*)(T(.*))" "aTbTc" == ["" ["aTb" "Tc" "c"] ""]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    // Nix 2.36 repeats a group that can match nothing. We refuse it.
    for pattern in ["(.*)(a)(.*)*", "(.*)(a?)*"] {
        let expr = format!(r#"builtins.split "{pattern}" (throw "unused")"#);
        assert!(
            matches!(evaluate(&expr), Err(Error::Unsupported(_))),
            "{pattern}"
        );
    }
    let expr = format!(r#"builtins.split "(.*)(T.*)" "{}""#, "T".repeat(110_000));
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn escaped_delimiters_capture_the_longest_body_and_final_iteration() {
    // Nix 2.36.0, including nix-gitignore's protection of bracket expressions.
    let split = r#"builtins.split "(\\[([^\\\\]|\\\\.)+])""#;
    for example in [
        r#""x[a]t" == ["x" ["[a]" "a"] "t"]"#,
        r#""[]" == ["[]"]"#,
        r#""xx[a]b[c]" == ["xx" ["[a]b[c]" "c"] ""]"#,
        r#""a[ab\\z]" == ["a" ["[ab\\z]" "\\z"] ""]"#,
        r#""[a\\]" == ["[a\\]"]"#,
        r#""[\\]]" == ["" ["[\\]]" "\\]"] ""]"#,
        r#""[\\\\]" == ["" ["[\\\\]" "\\\\"] ""]"#,
        r#""[a\n]" == ["" ["[a\n]" "\n"] ""]"#,
    ] {
        assert_eq!(
            evaluate(&format!("{split} {example}")),
            Ok(Value::Bool(true)),
            "{example}"
        );
    }
    assert_eq!(
        evaluate(r#"builtins.split "(<([^\\\\]|\\\\.)+>)" "<data>" == ["" ["<data>" "a"] ""]"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(&format!(r#"{split} "[λ]""#)),
        Err(Error::Unsupported("non-UTF-8 split capture"))
    );
}

#[test]
fn searches_follow_nix_2_36_backtracking() {
    // `nix eval --json` with Nix 2.36.0. Alternatives try both branches
    // and keep the longer match, the first on ties. A greedy quantifier
    // that finds any match never tries to stop earlier, even when that
    // would match more.
    for (expr, json) in [
        (
            r#"split "a?(abc)?" "abc""#,
            r#"["",[null],"",[null],"b",[null],"c",[null],""]"#,
        ),
        (
            r#"split "a*(aab)?" "aab""#,
            r#"["",[null],"",[null],"b",[null],""]"#,
        ),
        (r#"split "(a?)(ab)?b" "ab""#, r#"["",["a",null],""]"#),
        (
            r#"split "(a|ab)(c|bcd)(d*)" "abcd""#,
            r#"["",["a","bcd",""],""]"#,
        ),
        (r#"split "(a|ab)*c" "ababc""#, r#"["",["ab"],""]"#),
        (r#"split "(ab|a)(bc|c)?" "abc""#, r#"["",["ab","c"],""]"#),
        (
            r#"split "([0-9]+|[0-9]+x)" "12x3""#,
            r#"["",["12x"],"",["3"],""]"#,
        ),
        (
            r#"split "(a*)b|a(c)?" "aac""#,
            r#"["",[null,null],"",[null,"c"],""]"#,
        ),
        (
            r#"split "(a{2,3})*" "aaaaaaa""#,
            r#"["",["aaa"],"",[null],"a",[null],""]"#,
        ),
        (r#"split "((a)|b)+" "abab""#, r#"["",["b","a"],""]"#),
        (r#"split "x{2}" "xxxxx""#, r#"["",[],"",[],"x"]"#),
        (r#"split "a{1,2}" "aaaaa""#, r#"["",[],"",[],"",[],""]"#),
        (r#"split "(a|b)" "ab""#, r#"["",["a"],"",["b"],""]"#),
        (r#"split "(x)(y)" "axyb""#, r#"["a",["x","y"],"b"]"#),
        (r#"split "x*" "ab""#, r#"["",[],"a",[],"b",[],""]"#),
        (r#"split "" "ab""#, r#"["",[],"a",[],"b",[],""]"#),
        (r#"split "()" "ab""#, r#"["",[""],"a",[""],"b",[""],""]"#),
        (r#"split ".*" "ab""#, r#"["",[],"",[],""]"#),
        // nix-gitignore protects bracket expressions in patterns.
        (
            r#"split "(\\[([^]\\\\]|\\\\.)+])" "a[b]c[\\]]d[x\\y]z[]""#,
            r#"["a",["[b]","b"],"c",["[\\]]","\\]"],"d",["[x\\y]","\\y"],"z[]"]"#,
        ),
        (
            r#"split "(\\[([^]\\\\]|\\\\.)+])" "**/[ab]/*.[ch]""#,
            r#"["**/",["[ab]","b"],"/*.",["[ch]","h"],""]"#,
        ),
        // pyproject.nix tokenizes PEP 508 markers in one pass.
        (
            r#"split "('[^']*'|\"[^\"]*\"|not[ \t]+in|[=!<>~^]+|[a-zA-Z_][a-zA-Z0-9_]*|[()])" "python_version >= '3.8' and (os_name not  in \"x y\")""#,
            r#"["",["python_version"]," ",[">="]," ",["'3.8'"]," ",["and"]," ",["("],"",["os_name"]," ",["not  in"]," ",["\"x y\""],"",[")"],""]"#,
        ),
        // A qlot lock's Git sources.
        (
            r#"split "\\(\"([^\"]+)\" \\.[[:space:]]+\\(:class qlot/source/git:source-git[[:space:]]+:initargs \\(:remote-url \"([^\"]+)\" :ref \"([0-9a-f]{40})\"\\)" "(\"a\" .\n (:class qlot/source/git:source-git\n  :initargs (:remote-url \"https://x/y.git\" :ref \"0123456789abcdef0123456789abcdef01234567\"))\n (\"b\" . (:class qlot/source/ql:source-ql))""#,
            r#"["",["a","https://x/y.git","0123456789abcdef0123456789abcdef01234567"],")\n (\"b\" . (:class qlot/source/ql:source-ql))"]"#,
        ),
    ] {
        let source = format!("builtins.toJSON (builtins.{expr})");
        assert_eq!(evaluate(&source), Ok(Value::String(json.into())), "{expr}");
    }
}
