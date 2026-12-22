use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn full_matches_and_greedy_captures() {
    // Cross-checked with Nix 2.36.0, including the nixpkgs ABI probe.
    for source in [
        r#"builtins.match "(.*)e?abi.*" "linux" == null"#,
        r#"builtins.match "(.*)e?abi.*" "gnueabihf" == ["gnue"]"#,
        r#"builtins.match "(.*)e?abi.*" "abi" == [""]"#,
        r#"builtins.match "(.*)e?abi.*" "abiabix" == ["abi"]"#,
        r#"builtins.match "(a*)(a*)" "aa" == ["aa" ""]"#,
        r#"builtins.match "(.*)(a+)" "aaa" == ["aa" "a"]"#,
        r#"builtins.match "(a?)(.)" "b" == ["" "b"]"#,
        r#"builtins.match "(a*)a(a*)" "aaaa" == ["aaa" ""]"#,
        r#"builtins.match "a+b" "xaba" == null"#,
        r#"builtins.match "a+" "" == null"#,
        r#"builtins.match "a?" "" == []"#,
        r#"builtins.match "" "" == []"#,
        r#"builtins.match "" "x" == null"#,
        r#"__match "()a" "a" == [""]"#,
        r#"builtins.match "x\\.y" "x.y" == []"#,
        r#"builtins.match "x\\.y" "xay" == null"#,
        r#"builtins.match "(.+)" "\n" == ["\n"]"#,
        r#"builtins.match "(.)" "λ" == null"#,
        r#"builtins.match "(..)" "λ" == ["λ"]"#,
        r#"builtins.isFunction (builtins.match (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn match_rejects_unsupported_patterns_before_forcing_text() {
    for pattern in [
        "(a|)",
        "($|)",
        "($|x)*",
        "(|b)",
        "(a||b)",
        "(a|b",
        "[a",
        "[]",
        "[^]",
        "[a-b-c]",
        "[z-a]",
        "[[=a=]]",
        "[[.x.]]",
        "[[:unknown:]]",
        "[[:digit:]-z]",
        "a{0}",
        "a{}",
        "a{2",
        "a{1,}",
        "a{3,2}",
        "a{,3}",
        "a{1,2,3}",
        "(ab){2}",
        "a{2}{2}",
        "a{2}+",
        "a{2}?",
        "a$*?",
        "(a*)*?",
        "a$*",
        "a$+",
        "a$?",
        "a^*",
        "(a?)*",
        "(a*b?)+",
        "()*",
        "?",
        "(ab",
        "ab)",
        r"\\d",
    ] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.match "{pattern}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{pattern}"
        );
    }
    for source in [
        r#"builtins.match 1 (throw "unused")"#,
        r#"builtins.match "a" { outPath = "a"; }"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(r#"builtins.match "(.)." "λ""#),
        Err(Error::Unsupported("non-UTF-8 match capture"))
    );
    // Nix 2.36 matches a multibyte literal byte by byte, so a quantifier
    // repeats only its last byte.
    for source in [
        r#"builtins.match "λ" "λ" == []"#,
        r#"builtins.match "(λ+)" "λλ" == null"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn stacked_quantifiers_reduce_to_one_and_stay_greedy() {
    // Offline Nix 2.36.0. `*?` and `+?` are optional repetitions, not lazy
    // ones, so the first capture takes all it can and `+?` matches nothing.
    for source in [
        r#"builtins.match ".*<V>(.*?)</V>.*" "a<V>1</V>b</V>" == ["1</V>b"]"#,
        r#"builtins.match "(.*?)(a+?)b" "aab" == ["aa" ""]"#,
        r#"builtins.match "(a+?)" "" == [""]"#,
        r#"builtins.match "(a)+?" "aa" == ["a"]"#,
        r#"builtins.match "(ab)??" "ab" == ["ab"]"#,
        r#"builtins.match "(ab)??" "abab" == null"#,
        r#"builtins.match "(ab)?+" "abab" == ["ab"]"#,
        r#"builtins.match "(ab)**" "" == [null]"#,
        r#"builtins.match "a++" "" == null"#,
        r#"builtins.match "a++" "aa" == []"#,
        r#"builtins.match "a*??" "aa" == []"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn match_charges_the_entire_table_before_allocating() {
    let pattern = "a*".repeat(200);
    let input = "a".repeat(300);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}b" "{input}""#)),
        Ok(Value::Null)
    );
    let input = "a".repeat(8000);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{input}""#)),
        Err(Error::Limit)
    );
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{}" "a""#, "a".repeat(1025))),
        Err(Error::Limit)
    );
}

#[test]
fn bracket_sets_match_ascii_bytes_and_greedy_captures() {
    // Stock Nix 2.36.0 on the nixpkgs name check.
    let pattern = "[[:alnum:]+_?=-][[:alnum:]+._?=-]*";
    for (name, valid) in [
        ("hello-2.12.3", true),
        ("-", true),
        ("x.y-+=_?", true),
        ("", false),
        (".bad", false),
        ("foo/bar", false),
        ("aλ", false),
        ("+", true),
    ] {
        let source = format!(r#"builtins.match "{pattern}" "{name}" == []"#);
        assert_eq!(evaluate(&source), Ok(Value::Bool(valid)), "{source}");
    }
    for source in [
        r#"builtins.match "([a-zA-Z]+)([0-9]+)" "Foo123" == ["Foo" "123"]"#,
        r#"builtins.match "([[:alpha:]]*)([[:alnum:]]+)" "abC" == ["ab" "C"]"#,
        r#"builtins.match "[[:xdigit:]]+" "A0bf" == []"#,
        r#"builtins.match "[[:blank:]][[:space:]]" (builtins.fromJSON ''"\t\u000b"'') == []"#,
        r#"builtins.match "[[:upper:]][[:lower:]][[:digit:]]" "Ab0" == []"#,
        r#"builtins.match "[[:print:]][[:punct:]][[:graph:]][[:cntrl:]]" " !a\n" == []"#,
        r#"builtins.match "[][]+" "[][" == []"#,
        r#"builtins.match "[[]" "[" == []"#,
        r#"builtins.match "[A-[]+" "AZ[" == []"#,
        r#"builtins.match "[[-b]+" "[]ab" == []"#,
        r#"builtins.match "[^-[]" "[" == null"#,
        r#"builtins.match "[-a][]b]" "-]" == []"#,
        r#"builtins.match "([^/]+)/(.*)" "λ/b" == ["λ" "b"]"#,
        r#"builtins.match "[[:alnum:]]+" "λ" == null"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn ordered_literal_choices_and_final_anchors() {
    // Cross-checked with Nix 2.36.0. Prefix greediness takes priority,
    // then the first alternative that still lets the suffix match.
    for source in [
        r#"builtins.match "(.*)\\.(git|tar|zip|gz|bz|bz2)$" "pkg.tar.gz" == ["pkg.tar" "gz"]"#,
        r#"builtins.match "(.*)\\.(tar|gz)$" "pkg.tar.gz.sig" == null"#,
        r#"builtins.match "(.*)\\.(tar|gz)$" ".gz" == ["" "gz"]"#,
        r#"builtins.match "(.*)(aa|a)$" "aaa" == ["aa" "a"]"#,
        r#"builtins.match "(a|aa)(.*)$" "aaa" == ["a" "aa"]"#,
        r#"builtins.match "(aa|a)(.*)$" "aaa" == ["aa" "a"]"#,
        r#"builtins.match "(a|aa)(b|bb)" "aabb" == ["aa" "bb"]"#,
        r#"__match "(a|b)$" "" == null"#,
        r#"builtins.match "$" "" == []"#,
        r#"builtins.match "([a|b])$" "|" == ["|"]"#,
        r#"builtins.match "(a\\|b)\\$" "a|b$" == ["a|b"]"#,
        r#"builtins.match "(x|y)$" "y\n" == null"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn choices_are_metered_even_in_a_single_capture() {
    let pattern = format!("({}|b)$", "a".repeat(950));
    let text = "a".repeat(10000);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{text}""#)),
        Err(Error::Limit)
    );
}

#[test]
fn optional_captures_in_nixpkgs_parent_path_checks() {
    // Compared with stock Nix 2.36.0, including greedy prefix selection.
    let source = r#"
        let check = builtins.match "(.*/)?\\.\\.(/.*)?";
        in map check [ ".." "a/.." "../b" "a/../b" "a/../b/../c" "a/..." ".a/b" ]
            == [ [null null] ["a/" null] [null "/b"] ["a/" "/b"] ["a/../b/" "/c"] null null ]
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}

#[test]
fn skipped_and_empty_captures_are_distinct_and_greedy() {
    for source in [
        r#"builtins.match "(a)?(b)?" "" == [null null]"#,
        r#"builtins.match "(a*)?(b)?" "" == ["" null]"#,
        r#"builtins.match "(a)?a?" "a" == ["a"]"#,
        r#"builtins.match "(a)?a" "a" == [null]"#,
        r#"builtins.match "(a?)?a" "a" == [""]"#,
        r#"builtins.match "(a|b)?c" "c" == [null]"#,
        r#"builtins.match "(a|b)?c" "ac" == ["a"]"#,
        r#"__match "(ab)?(cd)*" "cdcd" == [null "cd"]"#,
        r#"__match "(ab)?(cd)*" "ab" == ["ab" null]"#,
        r#"builtins.match "()?" "" == [""]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn optional_captures_charge_the_skip_rows_too() {
    let pattern = "(a)?".repeat(200);
    let input = "a".repeat(1600);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{input}""#)),
        Err(Error::Limit)
    );
}

#[test]
fn repeated_final_capture_returns_the_last_iteration_or_null() {
    // Stock Nix 2.36.0, including nixpkgs' toLua name validation.
    for source in [
        r#"builtins.match "(ab)*" "" == [null]"#,
        r#"builtins.match "(ab)+" "" == null"#,
        r#"builtins.match "(ab)+$" "abab" == ["ab"]"#,
        r#"builtins.match "(.*)(ab)*" "abab" == ["abab" null]"#,
        r#"builtins.match "(.*)(ab)+" "abab" == ["ab" "ab"]"#,
        r#"builtins.match "(a|ab)(bc)*" "abcbc" == ["a" "bc"]"#,
        r#"builtins.match "(a?bc*)+" "abccbb" == ["b"]"#,
        r#"builtins.match "(a+b)*" "aa" == null"#,
        r#"builtins.match "(a+b)*" "abaab" == ["aab"]"#,
        r#"__match "(aa?)+" "aaa" == ["a"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    let pattern = r"[[:alpha:]_][[:alnum:]_]*(\\.[[:alpha:]_][[:alnum:]_]*)*";
    for (name, expected) in [
        ("rocks_trees", "[null]"),
        ("vim.api", r#"[".api"]"#),
        ("vim.api.nvim_set_hl", r#"[".nvim_set_hl"]"#),
        ("vim.0", "null"),
        ("vim..api", "null"),
        ("vim.", "null"),
        ("vim.λ", "null"),
    ] {
        let source = format!(r#"builtins.match "{pattern}" "{name}" == {expected}"#);
        assert_eq!(evaluate(&source), Ok(Value::Bool(true)), "{name}");
    }
}

#[test]
fn repeated_capture_reuses_the_bounded_match_table() {
    let text = "a".repeat(30_000);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "(a)+" "{text}" == ["a"]"#)),
        Ok(Value::Bool(true))
    );
    let pattern = format!("({}a)+", "a?".repeat(30));
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{text}""#)),
        Err(Error::Limit)
    );
}

#[test]
fn leading_anchors_preserve_whole_matches_and_capture_offsets() {
    // Nix 2.36.0, including the swap file check in nixpkgs cleanSource.
    for source in [
        r#"builtins.match "^\\.sw[a-z]$" ".swp" == []"#,
        r#"builtins.match "^\\.sw[a-z]$" "x.swp" == null"#,
        r#"builtins.match "^\\.sw[a-z]$" ".swp~" == null"#,
        r#"builtins.match "^a" "ab" == null"#,
        r#"builtins.match "^a$" "a" == []"#,
        r#"__match "^$" "" == []"#,
        r#"builtins.match "^" "x" == null"#,
        r#"builtins.match "^\\^$" "^" == []"#,
        r#"builtins.match "^([^^]+)$" "abc" == ["abc"]"#,
        r#"builtins.match "^(tar|zip)\\.(.*)$" "zip.gz" == ["zip" "gz"]"#,
        r#"builtins.match "^([ab])+$" "aba" == ["a"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }

    let pattern = format!("^{}", "a".repeat(1024));
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" """#)),
        Err(Error::Limit)
    );
}

#[test]
fn anchors_are_assertions_anywhere_in_a_branch() {
    // Each result was checked against Nix 2.36.0. The first cases are the
    // swap file filter crate2nix generates (devenv's Cargo.nix), where a
    // Nix string keeps `$$` as two anchors.
    for source in [
        r#"builtins.match "^\\.sw[a-z]$$" ".swp" == []"#,
        r#"builtins.match "^\\.sw[a-z]$$" ".swpx" == null"#,
        r#"builtins.match "^\\.sw[a-z]$$" "x.swp" == null"#,
        r#"builtins.match "^\\..*\\.sw[a-z]$$" ".foo.swp" == []"#,
        r#"builtins.match "^\\..*\\.sw[a-z]$$" "foo.swp" == null"#,
        r#"builtins.match "a$$" "a" == []"#,
        r#"builtins.match "a$$" "a$" == null"#,
        r#"builtins.match "a$$$" "a" == []"#,
        r#"builtins.match "$$" "" == []"#,
        r#"builtins.match "$$" "x" == null"#,
        r#"builtins.match "a$b" "ab" == null"#,
        r#"builtins.match "a$b" "a$b" == null"#,
        r#"builtins.match "$a" "a" == null"#,
        r#"builtins.match "^^a" "a" == []"#,
        r#"builtins.match "^a^" "a" == null"#,
        r#"builtins.match "a^b" "ab" == null"#,
        r#"builtins.match "^^" "" == []"#,
        r#"builtins.match "$^" "" == []"#,
        r#"builtins.match "(a$)$" "a" == ["a"]"#,
        r#"builtins.match "(a$)b" "ab" == null"#,
        r#"builtins.match "a($$)" "a" == [""]"#,
        r#"builtins.match "a$$|b" "a" == []"#,
        r#"builtins.match "(a|b$$)" "b" == ["b"]"#,
        r#"builtins.match "x(^a)" "xa" == null"#,
        r#"builtins.match "(^)a" "a" == [""]"#,
        r#"builtins.match "a(^)" "a" == null"#,
        r#"builtins.match "a$." "a" == null"#,
        r#"builtins.match "a$.*" "a" == []"#,
        r#"builtins.match "(.*)$$" "abc" == ["abc"]"#,
        r#"builtins.match "a\\$$" "a$" == []"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn repeated_captures_can_leave_a_suffix_or_another_capture() {
    // Checked against Nix 2.36. The first case is the OpenJDK version
    // expression in nixpkgs. The plus after the closing parenthesis repeats
    // the capture, so the first group receives all but the last byte.
    for expr in [
        r#"builtins.match "(.+)+(.+)" "21.3+7" == ["21.3+" "7"]"#,
        r#"builtins.match "(.+)+(.+)" "a" == null"#,
        r#"builtins.match "(.+)*(.+)" "a" == [null "a"]"#,
        r#"builtins.match "(ab)+c" "ababc" == ["ab"]"#,
        r#"builtins.match "(a)+(b)+" "aaabb" == ["a" "b"]"#,
        r#"builtins.match "(.)+(.+)" "ababa" == ["b" "a"]"#,
        r#"builtins.match "(a?b)*b" "abbbb" == ["b"]"#,
        r#"builtins.match "(a+)+(a+)?" "aaaa" == ["aaaa" null]"#,
        r#"builtins.match "([a-z]+)+([a-z]+)+" "abc" == ["ab" "c"]"#,
        r#"builtins.match "(a)(bc)*(d)" "abcbcd" == ["a" "bc" "d"]"#,
        r#"builtins.match "(a)(bc)*(d)" "ad" == ["a" null "d"]"#,
        r#"builtins.match "(.+)+(a|b)" "000a" == ["000" "a"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn repeated_groups_charge_loop_rows_and_require_progress() {
    // The entry and repeat markers each require a table row.
    let pattern = "(a)+".repeat(100);
    let input = "a".repeat(1800);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{input}""#)),
        Err(Error::Limit)
    );
    for re in ["(a?)*b", "(a*)+(b)+", "(a)+(b?)*c", "(a|b*)+c"] {
        let expr = format!(r#"builtins.match "{re}" (throw "unused")"#);
        assert!(
            matches!(evaluate(&expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn literal_choices_decode_escaped_metacharacters_like_nix_2_36() {
    for expr in [
        r#"builtins.match "^(\\^|>=|>)?[[:space:]]*([0-9]+\\.[0-9]+)\\.[0-9]+.*$" "^3.6.1" == ["^" "3.6"]"#,
        r#"builtins.match "(a\\|b|c)" "a|b" == ["a|b"]"#,
        r#"builtins.match "(a\\)|b)" "a)" == ["a)"]"#,
        r#"builtins.match "(a\\\\|b)" "a\\" == ["a\\"]"#,
        r#"builtins.match "(\\+|\\*)?" "" == [null]"#,
        r#"builtins.match "([a|b])" "|" == ["|"]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for pattern in [r"(a|\\d)", r"(\\||)", r"(a|b*)+"] {
        let expr = format!(r#"builtins.match "{pattern}" (throw "unused")"#);
        assert!(
            matches!(evaluate(&expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn exact_atom_counts_preserve_byte_width_and_capture_order() {
    // Cross-checked with Nix 2.36.0. The store-prefix check in nixpkgs
    // requires exactly 32 bytes before the first hyphen.
    for source in [
        r#"builtins.match ".{32}-.+" "0123456789abcdef0123456789abcdef-name" == []"#,
        r#"builtins.match ".{32}-.+" "abcdef-name" == null"#,
        r#"builtins.match "^([0-9a-z]{3})-([.]{2})$" "123-.." == ["123" ".."]"#,
        r#"builtins.match "([0-9]{2})+" "123456" == ["56"]"#,
        r#"builtins.match "(a{2})(a*)" "aaaa" == ["aa" "aa"]"#,
        r#"builtins.match "(\\.{2})" ".." == [".."]"#,
        r#"builtins.match "(.{2})" "λ" == ["λ"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn exact_counts_are_bounded_before_allocating_the_matching_table() {
    for pattern in ["a{9999999999999999999}", ".{1025}", "a{800}b{800}"] {
        assert_eq!(
            evaluate(&format!(r#"builtins.match "{pattern}" (throw "unused")"#)),
            Err(Error::Limit)
        );
    }
    let subject = "x".repeat(4096);
    assert_eq!(
        evaluate(&format!(r#"builtins.match ".{{512}}" "{subject}""#)),
        Err(Error::Limit)
    );
}

#[test]
fn nested_captures_keep_opening_order_and_distinguish_skipped_groups() {
    // Nix 2.36.0, including the epoch and release segments of Python versions.
    for source in [
        r#"builtins.match "(([0-9]+)!)?([^-+a-zA-Z]+)(.*)" "42!1.4+tag" == ["42!" "42" "1.4" "+tag"]"#,
        r#"builtins.match "(([0-9]+)!)?([^-+a-zA-Z]+)(.*)" "1.2" == [null null "1.2" ""]"#,
        r#"builtins.match "(([0-9]+)!)?([^-+a-zA-Z]+)(.*)" "2!" == [null null "2!" ""]"#,
        r#"builtins.match "((a)?)" "" == ["" null]"#,
        r#"builtins.match "((ab)?)" "ab" == ["ab" "ab"]"#,
        r#"builtins.match "(!())?" "" == [null null]"#,
        r#"builtins.match "(!())?" "!" == ["!" ""]"#,
        r#"builtins.match "(!()?)?" "" == [null null]"#,
        r#"builtins.match "(!()?)?" "!" == ["!" ""]"#,
        r#"builtins.match "(!()?)?()" "" == [null null ""]"#,
        r#"builtins.match "(!()?)?()" "!" == ["!" "" ""]"#,
        r#"builtins.match "(!()?)?(!()?)?" "!" == ["!" "" null null]"#,
        r#"builtins.match "(a(b))?(c(d))?" "cd" == [null null "cd" "d"]"#,
        r#"builtins.match "((a|b))" "a" == ["a" "a"]"#,
        r#"builtins.match "((a)(b)?)?" "a" == ["a" "a" null]"#,
        r#"builtins.match "((a))" "a" == ["a" "a"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn alternatives_support_dots_and_brackets_treat_backslashes_literally() {
    for source in [
        r#"builtins.match "([^\\+]*)\\+?(.*)" "a\\b" == ["a" "\\b"]"#,
        r#"builtins.match "[\\d]" "d" == []"#,
        r#"builtins.match "[\\d]" "\\" == []"#,
        r#"builtins.match "[\\d]" "5" == null"#,
        r#"builtins.match "^.*(tar|tar.gz|zip)" "foo.tar.gz" == ["tar.gz"]"#,
        r#"builtins.match "(tar.gz|zip)" "tarXgz" == ["tarXgz"]"#,
        r#"builtins.match "(tar\\.gz|zip)" "tarXgz" == null"#,
        r#"builtins.match "(.|aa)(.*)" "aa" == ["a" "a"]"#,
        r#"builtins.match "(...|ab)" "ab" == ["ab"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn end_branch_distinguishes_root_from_children_and_partial_components() {
    // Compared with Nix 2.36.0. At the root only the outer capture
    // participates. A direct child has a participating empty suffix.
    let source = r#"
        let check = builtins.match "^core($|/(bin|src)($|/.*))";
        in map check [ "core" "core/" "core/src" "core/src/ui" "core/etc" "coredevel" ]
          == [ ["" null null] null ["/src" "src" ""] ["/src/ui" "src" "/ui"] null null ]
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}

#[test]
fn end_branch_wins_at_the_end_and_uses_the_second_branch_elsewhere() {
    for source in [
        r#"builtins.match "($|())" "" == ["" null]"#,
        r#"builtins.match "($|(x)?)x" "x" == ["" null]"#,
        r#"builtins.match "($|(x)?)x" "xx" == ["x" "x"]"#,
        r#"builtins.match "(x)($|x)" "x" == ["x" ""]"#,
        r#"__match "($|x)(y)?" "y" == null"#,
        r#"builtins.match "($|.)(.*)" "xy" == ["x" "y"]"#,
        r#"builtins.match "(\\$|x)" "$" == ["$"]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn end_branch_charges_both_rows_even_when_the_first_would_succeed() {
    let pattern = format!("x*{}", "($|x)".repeat(200));
    let text = "x".repeat(1600);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{text}""#)),
        Err(Error::Limit)
    );
}

#[test]
fn grouped_choices_respect_suffixes_and_preserve_participating_captures() {
    // Compared with Nix 2.36.0. Skipping an inner capture on a later
    // iteration does not erase its most recent successful match.
    for source in [
        r#"builtins.match "a|ab" "ab" == []"#,
        r#"builtins.match "($|a|b)" "b" == ["b"]"#,
        r#"builtins.match "($|a)?" "" == [""]"#,
        r#"builtins.match "(x|$)" "" == [""]"#,
        r#"builtins.match "($|((a)))" "" == ["" null null]"#,
        r#"builtins.match "(a|[b])" "b" == ["b"]"#,
        r#"builtins.match "(^a)" "a" == ["a"]"#,
        r#"builtins.match "((a))+" "aaa" == ["a" "a"]"#,
        r#"builtins.match "((ab)+)?" "" == [null null]"#,
        r#"builtins.match "((a)|(b))+" "ab" == ["b" "a" "b"]"#,
        r#"builtins.match "((a)?b)+" "abb" == ["b" "a"]"#,
        r#"builtins.match "((a|ab)*)b" "abab" == ["aba" "a"]"#,
        r#"builtins.match "(a|aa)+" "aa" == ["a"]"#,
        r#"builtins.match "(aa|a)+" "aa" == ["aa"]"#,
        r#"builtins.match "(ab*|b)*" "abb" == ["abb"]"#,
        r#"builtins.match "(a|b+)*" "" == [null]"#,
        r#"builtins.match "(a|b+)*" "abbb" == ["bbb"]"#,
        r#"builtins.match "([[:alpha:]]+)|([0-9]+)" "42" == [null "42"]"#,
        r#"builtins.match "^$|^(a?)$" "" == [null]"#,
        r#"builtins.match "(a{0,2})(a{1,2})" "aa" == ["a" "a"]"#,
        r#"builtins.match "([nrt]|x[0-9A-Fa-f]{2})" "x0d" == ["x0d"]"#,
        r#"builtins.match "([^\"[:space:]]|\"[^\"]*\")+" "a\"abc de\"" == ["\"abc de\""]"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn nested_and_counted_matches_are_bounded_before_forcing_the_subject() {
    for pattern in ["(a|(b?))*", "((a*)+)+", "((a|b)?)*", "(^|x)*"] {
        assert!(matches!(
            evaluate(&format!(r#"builtins.match "{pattern}" (throw "unused")"#)),
            Err(Error::Unsupported(_))
        ));
    }
    let nested = format!("{}x{}", "(".repeat(17), ")".repeat(17));
    assert!(matches!(
        evaluate(&format!(r#"builtins.match "{nested}" (throw "unused")"#)),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.match "x{0,600}y{1,600}" (throw "unused")"#),
        Err(Error::Limit)
    );
}

#[test]
fn whole_subject_capture_fits_the_default_budget() {
    for (pattern, size) in [("(.*)", 120_000), ("^(.*)$", 200_000)] {
        let text = "x".repeat(size);
        let source = format!(r#"builtins.match "{pattern}" "{text}""#);
        assert_eq!(
            evaluate(&source),
            Ok(Value::List(vec![Value::String(text)]))
        );
    }
}
