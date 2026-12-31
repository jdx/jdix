use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

#[test]
fn default_output_is_available_without_forcing_the_recipe() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let d = derivation {
        name = "tiny";
        system = "x86_64-linux";
        builder = throw "no build";
        extra = throw "unused";
      };
      in d.type == "derivation" && d.name == "tiny"
        && d.system == "x86_64-linux" && d.outputName == "out"
        && !(d ? outputs) && !(d.drvAttrs ? outputs)
        && d.out.name == "tiny" && d ? extra
        && (map (x: x.outputName) d.all) == [ "out" ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    assert!(Nix2_36.evaluate(expr).is_err());
    assert!(jdix_nix_eval::evaluate(expr).is_err());
}

#[test]
fn named_outputs_preserve_arguments_and_override_collisions() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let d = builtins.derivation {
        outputs = [ "dev" "out" ];
        type = "original";
        outputName = "fake";
        all = throw "ignored";
        drvAttrs = throw "ignored";
        out = "overridden";
      };
      in d.outputName == "dev" && d.type == "derivation"
        && d.out.dev.outputName == "dev" && d.dev.out.outputName == "out"
        && d.drvAttrs.type == "original" && d.drvAttrs.out == "overridden"
        && (map (x: x.outputName) d.all) == d.outputs
        && (d // { name = "updated"; }).name == "updated"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn computed_paths_never_fall_back_to_user_strings() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for body in ["d.drvPath", "d.out.outPath or \"missing\"", "toString d"] {
        let expr =
            format!(r#"let d = derivation {{ drvPath = "fake"; outPath = "fake"; }}; in {body}"#);
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&expr, &source),
                Err(Error::Unsupported(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn direct_derivation_equality_needs_output_paths_even_for_the_same_binding() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |body: &str| {
        let expr = format!(
            r#"let d = derivation {{ name = "tiny"; system = "x86_64-linux"; builder = throw "forced"; }}; in {body}"#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    // Stock Nix 2.36 forces the builder expression in these comparisons.
    // Returning true by identity would conceal errors during path calculation.
    for body in ["d == d", "d.out == d"] {
        assert_eq!(eval(body), Err(Error::Throw("forced".into())));
    }
    for body in ["[ d ] == [ d ]", "builtins.elem d [ d ]"] {
        assert_eq!(eval(body), Ok(Value::Bool(true)));
    }
}

#[test]
fn constructing_metadata_demands_all_output_names_and_limits_expansion() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |outputs: &str| {
        Nix2_36.evaluate_archive(
            &format!("(derivation {{ outputs = {outputs}; }}).name or \"unused\""),
            &source,
        )
    };
    for outputs in ["[]", "[1]", "null"] {
        assert!(matches!(eval(outputs), Err(Error::Type(_))));
    }
    assert_eq!(
        eval(r#"[ "out" (throw "later") ]"#),
        Err(Error::Throw("later".into()))
    );
    let expr = r#"
      let d = derivation { outputs = builtins.genList toString 1024; };
      in map (x: x.outputName) d.all
    "#;
    assert_eq!(Nix2_36.evaluate_archive(expr, &source), Err(Error::Limit));
}

#[test]
fn output_placeholders_are_plain_strings_only_in_archive_evaluation() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    // Synthetic vectors from Nix 2.36.0. This builtin accepts arbitrary
    // string arguments even if they would be invalid as store object names.
    for (name, token) in [
        (
            "out",
            "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9",
        ),
        (
            "dev",
            "/02qcpld1y6xhs5gz9bchpxaw0xdhmsp5dv88lh25r2ss44kh8dxz",
        ),
        ("", "/171rf4jhx57xqz3p7swniwkig249cif71pa08p80mgaf0mqz5bmr"),
        (
            "x/y",
            "/16imh4b5g2g1w16y1n282f9q1g8j1p0f2m8z78ank7nx1n1khd9k",
        ),
        ("λ", "/1s5jcwp1gwvypgiwmjd617vnbwbcflpp61yw3rjc7nwc5dkryyr6"),
    ] {
        for function in ["placeholder", "builtins.placeholder"] {
            let expr = format!(r#"{function} "{name}""#);
            assert_eq!(eval(&expr), Ok(Value::String(token.into())));
            assert!(Nix2_36.evaluate(&expr).is_err());
        }
    }
    for expr in [
        r#"placeholder 1"#,
        r#"placeholder { outPath = "dev"; }"#,
        r#"placeholder ./lib"#,
    ] {
        assert!(matches!(eval(expr), Err(Error::Type(_))));
    }
    assert!(eval(r#"builtins.readFile (placeholder "out")"#).is_err());
    assert_eq!(
        eval(r#"placeholder (throw "forced")"#),
        Err(Error::Throw("forced".into()))
    );
}

#[test]
fn discard_context_only_coerces_supported_archive_values() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let discard = builtins.unsafeDiscardStringContext;
      in discard "abc" == "abc"
        && discard { outPath = "abc"; } == "abc"
        && discard ./lib == "/nix/store/zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib"
        && !builtins.hasContext (discard ./lib)
        && ("s" + ./lib) == "s/nix/store/zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib"
        && ("s" + { outPath="a"; }) == "sa"
        && ({ outPath="a"; } + "s") == "as"
        && __unsafeDiscardStringContext { __toString = _: "custom"; } == "custom"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    assert!(Nix2_36.evaluate(expr).is_err());
    for value in ["1", "true", "null", "[]", "(derivation {})"] {
        let e = format!("builtins.unsafeDiscardStringContext {value}");
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&e, &source),
                Err(Error::Type(_) | Error::Unsupported(_))
            ),
            "{value}"
        );
    }
}

#[test]
fn archive_warnings_demand_the_message_only_on_full_application() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        eval(r#"builtins.isFunction (builtins.warn (throw "later"))"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        eval(r#"__warn "warning" { name = 42; }.name"#),
        Ok(Value::Int(42))
    );
    assert_eq!(
        eval(r#"builtins.warn (throw "first") (throw "body")"#),
        Err(Error::Throw("first".into()))
    );
    assert_eq!(
        eval(r#"builtins.warn "msg" (throw "body")"#),
        Err(Error::Throw("body".into()))
    );
    assert!(matches!(
        eval(r#"builtins.warn { outPath = "text"; } 42"#),
        Err(Error::Type(_))
    ));
    assert!(Nix2_36.evaluate(r#"builtins.warn "message" 42"#).is_err());
}

// Synthetic expressions evaluated offline with Nix 2.36.0 and no builders.
#[test]
fn paths_include_all_selected_dependencies() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let mk = attrs: derivation ({name="tiny";system="x86_64-linux";builder="/dummy";} // attrs);
          first = mk {};
          named = mk {name="split";outputs=["dev" "out"];args=["foo" 3 false null];bool=true;value=[ "a" "b" ];n=null;};
          child = mk {name="child";dep=named.dev;args=[first named.out];};
          ignored = mk {__ignoreNulls=true;n=null;};
      in [first.outPath first.drvPath named.outPath named.out.outPath named.drvPath
          child.outPath child.drvPath ignored.outPath]
    "#;
    let expected = [
        "q40irvak377lvcgc4n6fzcn9x0yidkqm-tiny",
        "8lr622s99dy46f0dh1309cxymbafd6sm-tiny.drv",
        "s2gb318a6pcxzlp0q7r525zlih5clq3s-split-dev",
        "2xyl0ppgb40z749flncapjmvpsdflcq9-split",
        "n5460d6c4jbjgxmf3bxmrzrks42vzbzm-split.drv",
        "7ns3ansbs9xicbh7n7sgvli45lnia3v6-child",
        "s1g31r6jc8c6ipzsn6z5fwcj7vwbpc4v-child.drv",
        "q40irvak377lvcgc4n6fzcn9x0yidkqm-tiny",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
}

#[test]
fn references_need_context_and_never_grant_path_access() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |body: &str| {
        Nix2_36.evaluate_archive(&format!(r#"
       let mk = attrs: derivation ({{name="tiny";system="x86_64-linux";builder="/dummy";}} // attrs);
           d = mk {{}}; drop = builtins.unsafeDiscardStringContext;
       in {body}"#), &source)
    };
    for expr in [
        r#"(builtins.getContext d.outPath).${drop d.drvPath}.outputs == [ "out" ]"#,
        r#"(builtins.getContext d.drvPath).${drop d.drvPath}.allOutputs"#,
        r#"(mk { arg = "${d}"; }).outPath != (mk { arg = drop d.outPath; }).outPath"#,
        "d == d.out",
    ] {
        assert_eq!(eval(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in [
        "builtins.readFile d.outPath",
        "(mk { arg = d.drvPath; }).outPath",
        "(mk { src = ./absent; }).outPath",
        "(mk { __structuredAttrs = true; key = _: 1; }).drvPath",
        "(mk { __structuredAttrs = true; key = builtins.substring 0 1 \"é\"; }).drvPath",
        "(mk { key = builtins.substring 0 1 \"é\"; }).drvPath",
        "(mk { args = [ (builtins.substring 0 1 \"é\") ]; }).drvPath",
        "(mk { name = builtins.substring 0 1 \"é\"; }).drvPath",
        "(mk { outputHash = \"bad\"; }).outPath",
        "(mk { outputs = [ \"out\" \"out\" ]; }).outPath",
        "let loop = mk { x = loop; }; in loop.outPath",
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
}

#[test]
fn fixed_decimals_in_structured_attributes_match_nix_2_36() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        (derivation {
            name = "fixed-decimals"; system = "x86_64-linux"; builder = "/dummy";
            __structuredAttrs = true;
            values = [ 0.0 (builtins.fromJSON "-0.0") 0.69 52.3 10.0 ];
            metadata = builtins.toJSON { level = 4.9; ratio = 0.75; };
        }).drvPath
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::String(
            "/nix/store/9s5075swnirr4jwn0bnpvmsln923aqx5-fixed-decimals.drv".into()
        ))
    );
    let grisu_floats = r#"
        (derivation {
            name = "json-floats"; system = "x86_64-linux"; builder = "/dummy";
            __structuredAttrs = true;
            values = [ 0.0 (builtins.fromJSON "-0.0") 0.001 0.69 52.3 10.0 1.0e-5 1.0e15 (builtins.fromJSON "1e23") (builtins.fromJSON "-0.077563") ];
            metadata = builtins.toJSON { level = 4.9; ratio = 0.75; tiny = 0.0001; small = 1.0e-5; };
        }).drvPath
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(grisu_floats, &source),
        Ok(Value::String(
            "/nix/store/4dvbp75pj76j25i5dnri8ds1s7h3lsya-json-floats.drv".into()
        ))
    );
}

#[test]
fn structured_inputs_preserve_types_and_dependency_edges() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let mk = attrs: derivation ({name="tiny";system="x86_64-linux";builder="/dummy";} // attrs);
          first = mk {};
          named = mk { __structuredAttrs=true; name="split";outputs=["dev" "out"];args=["foo" 3 false null];bool=true;value=[ "a" "b" ];n=null;};
          child = mk {__structuredAttrs=true;name="child";dep=named.dev;args=[first named.out]; settings={k="1";example=[true false null 4 "ü"];};};
          ignored=mk {__structuredAttrs=true;__ignoreNulls=true;n=null;};
      in [named.drvPath child.drvPath child.outPath ignored.drvPath]
    "#;
    let expected = [
        "8al5nrjfmvzlnbha3yd8pllqhr9nkmvb-split.drv",
        "22g91vm28s7pnn0mirm8cd7hlb8s1ana-child.drv",
        "44vrp547wrc53wb468g5ihd5ly7yi1hl-child",
        "b89bdx7d3ymilp53wj2421iczqv3c9zg-tiny.drv",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
}

#[test]
fn copied_inputs_use_their_own_paths_and_references() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let d = derivation { name = "tiny"; system = "x86_64-linux"; builder = "/dummy"; args = [ ./lib ./lib/n ]; };
      in [ "${./lib}" "${./lib/n}" d.drvPath d.outPath ]
    "#;
    let expected = [
        "zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib",
        "w45i5j88w6fyhafkmdk6ga1048s6ihk2-n",
        "bjfyih740jwn3l9by692c949sh9ln1w2-tiny.drv",
        "ghkf8nfwj3d4cn1rcyz76fkivzch3z2i-tiny",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
    assert_eq!(
        Nix2_36.evaluate_archive(r#"builtins.hasContext "${./lib}""#, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn fixed_and_recursive_outputs_contribute_their_fixed_input_hashes() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let mk = attrs: derivation ({name="tiny";system="x86_64-linux";builder="/dummy";} // attrs);
            flat = mk {outputHashAlgo="sha256";outputHashMode="flat";outputHash="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";};
            recursive = mk { __structuredAttrs=true;outputHashMode="recursive";outputHash="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";};
            child = mk {dep=flat;args=[recursive];};
        in [flat.drvPath flat.outPath recursive.drvPath recursive.outPath child.drvPath child.outPath]
    "#;
    let expected = [
        "br569sjhwdc9a85xii3w6vgfcb4smzc3-tiny.drv",
        "5gp0ajqcgpgnjkm1xy3y7v5bgp2fcjcg-tiny",
        "10rkbk373kdgq7ylrcvq5nx6lvli9q6m-tiny.drv",
        "1qm2jdnipnhql4zp6kp268rankgi774d-tiny",
        "xbv6ghb6qbbvw83yhasddbap9rg8iz1c-tiny.drv",
        "1lrxbsbg8lk7v8gpbv7azhcd44a3yw83-tiny",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
}

#[test]
fn sha512_fixed_outputs_match_nix_paths() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let mk = attrs: derivation ({name="tiny-sha512"; system="x86_64-linux"; builder="/dummy";} // attrs);
            flat = mk {outputHashMode="flat"; outputHash="sha512-FbBbYMX3KxU6/Yhh1ST3mOvMLlMNie2DQ1PPS1lukb/vfw1N15ETUOVhsiP09AX8uoaG+5D1bll25o8Rfdt0kg==";};
            recursive = mk {__structuredAttrs=true; outputHashAlgo="sha512"; outputHashMode="recursive"; outputHash="15b05b60c5f72b153afd8861d524f798ebcc2e530d89ed834353cf4b596e91bfef7f0d4dd7911350e561b223f4f405fcba8686fb90f56e5976e68f117ddb7492";};
            child = mk {dep=flat; args=[recursive];};
        in [flat.drvPath flat.outPath recursive.drvPath recursive.outPath child.drvPath child.outPath]
    "#;
    // Nix 2.36.0, evaluated offline without invoking the builder.
    let expected = [
        "cnjgchby9v010n9q46agg7cnkzqr2cr2-tiny-sha512.drv",
        "1lmnzlcpa0gqd2lpy9gfqzbcb2l3lnvj-tiny-sha512",
        "c8v4vi1xf13s46xadqr6xcrsv7jfr8lx-tiny-sha512.drv",
        "9jvhjpxa6hh9k9ls3rilbplvzigqkvbx-tiny-sha512",
        "580k1pm1h7bhc790b7cxc9zp10faby5i-tiny-sha512.drv",
        "vi9flzjpjv0s1dglgh46d22b05761fm0-tiny-sha512",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
}

#[test]
fn outputs_replace_environment_values_after_evaluation() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |attrs: &str| {
        Nix2_36.evaluate_archive(&format!(r#"
        (derivation ({{ name="tiny"; system="x86_64-linux"; builder="/dummy"; }} // {{ {attrs} }})).drvPath
    "#), &source)
    };
    assert_eq!(eval(r#"out="ignored";"#), eval(""));
    assert_eq!(
        eval(r#"outputs=["name"];"#),
        Ok(Value::String(
            "/nix/store/w658c6fd45cxi5nfm43j8vs2wh2f1wza-tiny.drv".into()
        ))
    );
    assert_eq!(
        eval(r#"out=throw "forced";"#),
        Err(Error::Throw("forced".into()))
    );
    assert!(eval(r#"name="reserved.drv";"#).is_err());
}

#[test]
fn bare_base64_keeps_the_original_derivation_environment() {
    // Stock Nix 2.36 uses the same fixed output for both spellings,
    // but the builder receives the original outputHash verbatim.
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let mk = outputHash: derivation {
              name = "test"; builder = "/none"; system = "x86_64-linux";
              inherit outputHash; outputHashAlgo = "sha256"; outputHashMode = "flat";
            };
            hash = "zvncoRkQx3AwPx52ehjA2vcFroF+yDC2MQR5uS6DATs=";
            bare = mk hash;
            sri = mk ("sha256-" + hash);
        in bare.drvPath == "/nix/store/mk4klf2zzg96jx3cxa12gsrqnaip8wi5-test.drv"
          && sri.drvPath == "/nix/store/5n6p04zk61abfcca21ikkdhpivr2malz-test.drv"
          && bare.outPath == "/nix/store/qrgfpw9ap8rka3pmzf8hc39fdgai6myv-test"
          && bare.outPath == sri.outPath
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn unpadded_sri_matches_nix_2_36_derivation_identities() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // Official Nix keeps each outputHash spelling in the derivation while
    // computing both fixed-output paths from the same decoded digest.
    for (sri, padded_drv, unpadded_drv, out) in [
        (
            "sha256-AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            "lyamznwzql1asnzadqv3hmf0lmg6mxhz",
            "digiyb40abpqbjj8jj9h55im47aa0acl",
            "lyjr1s2x9ycq3d6j99pjmn7w2ky5dzwf",
        ),
        (
            "sha512-AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+Pw==",
            "4qsf2sd4h9vy8l6z9r66mnmii48d87f1",
            "z11prsqmcyp0vbc0mf8mnjcc5hla5xi7",
            "2njcm6i8p5g75vqc7k0bm1cc9kvnsywj",
        ),
    ] {
        for (hash, drv) in [(sri, padded_drv), (sri.trim_end_matches('='), unpadded_drv)] {
            let expr = format!(
                r#"
                let d = derivation {{
                    name = "hash-probe"; system = "aarch64-darwin"; builder = "/ignore";
                    outputHash = "{hash}"; outputHashMode = "recursive";
                }}; in [ d.drvPath d.outPath ]
            "#
            );
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Ok(Value::List(vec![
                    Value::String(format!("/nix/store/{drv}-hash-probe.drv")),
                    Value::String(format!("/nix/store/{out}-hash-probe")),
                ])),
            );
        }
    }
}

#[test]
fn an_empty_output_hash_is_the_zero_digest_of_an_explicit_algorithm() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |attrs: &str| {
        let expr = format!(
            r#"let d = derivation {{
                name = "empty"; system = "x86_64-linux"; builder = "/bin/sh";
                args = [ "-c" "exit" ]; {attrs}
            }}; in [ d.drvPath d.outPath ]"#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    // Every path is from Nix 2.36.0 on this synthetic derivation.
    for (attrs, drv, out) in [
        (
            r#"outputHashAlgo = "sha256"; outputHash = "";"#,
            "ph9w2d5h9cvx3yy83gn0bjsww880w84q",
            "aygrinwrhs481bjc5dp341m9r122l73y",
        ),
        (
            r#"outputHashAlgo = "sha256"; outputHash = null;"#,
            "ph9w2d5h9cvx3yy83gn0bjsww880w84q",
            "aygrinwrhs481bjc5dp341m9r122l73y",
        ),
        (
            r#"outputHashAlgo = "sha256"; outputHash = ""; __structuredAttrs = true;"#,
            "9rii097smgq0lc23vmi66wqjrn19gy00",
            "aygrinwrhs481bjc5dp341m9r122l73y",
        ),
        // An explicit zero digest has the same output but another recipe.
        (
            r#"outputHashAlgo = "sha256";
               outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";"#,
            "pxyjyxliydqafm0p49p1wiyfspdclf1g",
            "aygrinwrhs481bjc5dp341m9r122l73y",
        ),
        (
            r#"outputHashAlgo = "sha256"; outputHashMode = "flat"; outputHash = "";"#,
            "asz9z8m3v8qwkqav2nhh77gniy9kcq2h",
            "aygrinwrhs481bjc5dp341m9r122l73y",
        ),
        (
            r#"outputHashAlgo = "sha256"; outputHashMode = "recursive"; outputHash = "";"#,
            "iz441hbl7bnqd6lj43ykkqzg337d6xbc",
            "wazh3cjw9zy9wr02aqyw9p83774pcli9",
        ),
        (
            r#"outputHashAlgo = "sha1"; outputHash = "";"#,
            "9iyxqwmk63wsnjx66pw9sqaa6fv0xvs8",
            "yblkpyj9a55q3ahs5q2vaxfg5v2r819b",
        ),
        (
            r#"outputHashAlgo = "sha1"; outputHashMode = "recursive"; outputHash = "";"#,
            "587qmrwwvd3xx5xhnypkgc6q9g7122q4",
            "sczag44p3hzycb7lzy06g27bl7xxcg2g",
        ),
        (
            r#"outputHashAlgo = "sha512"; outputHash = "";"#,
            "sf237sz7cq6sk13hwad07fzb9mc16y27",
            "0w2xhwrd2bmw3y5bl9hn4nvk4smsw5n8",
        ),
        (
            r#"outputHashAlgo = "sha512"; outputHashMode = "recursive"; outputHash = "";"#,
            "idlzppv6h146cj157llcxwz3brqs00wv",
            "fqx6vrnvvy6hb8n4ixiwwiswls1yb8f9",
        ),
        (
            r#"outputHashAlgo = "md5"; outputHash = "";"#,
            "sqjmy3ip39fv7hvlrk028i2ahfafkvlh",
            "fknkkvqsqg5gwfc24c8agihp1wbpw7g1",
        ),
        (
            r#"outputHashAlgo = "md5"; outputHashMode = "recursive"; outputHash = "";"#,
            "w2ysyvqcgpc9p2hahg1mrqrw46x599yy",
            "0b4zl06d9x0g921fg8dh5k7m856w8rbw",
        ),
    ] {
        assert_eq!(
            eval(attrs),
            Ok(Value::List(vec![
                Value::String(format!("/nix/store/{drv}-empty.drv")),
                Value::String(format!("/nix/store/{out}-empty")),
            ])),
            "{attrs}"
        );
    }
    // Nix 2.36.0 refuses each of these too.
    for attrs in [
        r#"outputHash = "";"#,
        r#"outputHash = null;"#,
        r#"outputHash = ""; __structuredAttrs = true;"#,
        r#"outputHash = ""; outputHashMode = "flat";"#,
        r#"outputHash = ""; outputHashMode = "recursive";"#,
        r#"outputHash = ""; outputHashAlgo = null;"#,
        r#"outputHash = ""; outputHashAlgo = "";"#,
        r#"outputHash = ""; outputHashAlgo = " ";"#,
        r#"outputHash = ""; outputHashAlgo = "SHA256";"#,
        r#"outputHash = ""; outputHashAlgo = "sha3";"#,
        r#"outputHash = ""; outputHashAlgo = "blake3";"#,
        r#"outputHash = ""; outputHashAlgo = "sha256"; outputHashMode = "";"#,
        r#"outputHash = ""; outputHashAlgo = "sha256"; outputHashMode = "bogus";"#,
        r#"outputHash = ""; outputHashAlgo = "sha256"; outputs = [ "dev" ];"#,
        r#"outputHash = ""; outputHashAlgo = "sha256"; outputs = [ "out" "dev" ];"#,
        r#"outputHash = " "; outputHashAlgo = "sha256";"#,
        r#"outputHash = "   "; outputHashAlgo = "sha256";"#,
        r#"outputHash = "   ";"#,
        r#"outputHash = "\n"; outputHashAlgo = "sha256";"#,
        r#"outputHash = "\t"; outputHashAlgo = "sha256";"#,
        r#"outputHash = "="; outputHashAlgo = "sha256";"#,
        r#"outputHash = "sha256-"; outputHashAlgo = "sha256";"#,
        r#"outputHash = "sha256:"; outputHashAlgo = "sha256";"#,
    ] {
        assert!(eval(attrs).is_err(), "{attrs}");
    }
}

#[test]
fn a_null_output_hash_algorithm_is_read_from_the_hash() {
    // The Nix manual allows null when outputHash is in SRI format.
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |attrs: &str| {
        let expr = format!(
            r#"let d = derivation {{
                name = "null-algo"; system = "x86_64-linux"; builder = "/bin/sh"; {attrs}
            }}; in [ d.drvPath d.outPath ]"#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    let sha256 = format!("sha256-{}=", "A".repeat(43));
    let sha512 = format!("sha512-{}==", "A".repeat(86));
    let hex = "0".repeat(64);
    // Every path is from Nix 2.36.1 on this synthetic derivation.
    for (attrs, drv, out) in [
        (
            format!(r#"outputHashAlgo = null; outputHash = "{sha256}";"#),
            "wkqqqprcdpizywxd83i257m9v489cvbc",
            "dkcb9abnfr5hnv66hkxyqhvlz8vkbsf1",
        ),
        // The empty string is the same recipe.
        (
            format!(r#"outputHashAlgo = ""; outputHash = "{sha256}";"#),
            "wkqqqprcdpizywxd83i257m9v489cvbc",
            "dkcb9abnfr5hnv66hkxyqhvlz8vkbsf1",
        ),
        (
            format!(
                r#"outputHashAlgo = null; outputHash = "{sha256}"; outputHashMode = "recursive";"#
            ),
            "yzrpijbyz0nz6f9bnnxhb2xpn7v2zsyw",
            "3h3xhdriham7a7i1igsv0dj3ybiwzd6y",
        ),
        (
            format!(r#"outputHashAlgo = null; outputHash = "{sha512}"; outputHashMode = "flat";"#),
            "yhka4hzlxcfaf1xw5zszkmcfvn15aa0g",
            "vrsdwlw73g5llkl1wr2rh28249fw05s2",
        ),
        (
            format!(r#"outputHashAlgo = null; outputHash = "sha256:{hex}";"#),
            "skv57yqp5pzqnabd2z22kppdjr7p52ns",
            "dkcb9abnfr5hnv66hkxyqhvlz8vkbsf1",
        ),
        (
            format!(r#"outputHashAlgo = null; outputHash = "{sha256}"; __ignoreNulls = true;"#),
            "713i5rgvdja7v4avq5nsqk2vifc4zn37",
            "dkcb9abnfr5hnv66hkxyqhvlz8vkbsf1",
        ),
    ] {
        assert_eq!(
            eval(&attrs),
            Ok(Value::List(vec![
                Value::String(format!("/nix/store/{drv}-null-algo.drv")),
                Value::String(format!("/nix/store/{out}-null-algo")),
            ])),
            "{attrs}"
        );
    }
    // Nix 2.36.1 refuses each of these too.
    for attrs in [
        format!(r#"outputHashAlgo = null; outputHash = "{hex}";"#),
        format!(r#"outputHashAlgo = null; outputHash = "{sha256}"; __structuredAttrs = true;"#),
        format!(r#"outputHashAlgo = null; outputHash = "{sha256}"; outputs = [ "out" "dev" ];"#),
        format!(r#"outputHashMode = null; outputHash = "{sha256}";"#),
        r#"outputHashAlgo = null; outputHash = null;"#.to_owned(),
        r#"outputHashAlgo = null; __structuredAttrs = true;"#.to_owned(),
    ] {
        assert!(eval(&attrs).is_err(), "{attrs}");
    }
    // Nix accepts these. Without a hash to check, jdix still refuses.
    for attrs in [
        "outputHashAlgo = null;",
        r#"outputHashAlgo = null; outputHashMode = "flat";"#,
    ] {
        assert_eq!(
            eval(attrs),
            Err(Error::Unsupported("hash attributes without an output hash")),
            "{attrs}"
        );
    }
}

#[test]
fn hash_string_drops_input_context_and_rejects_context_on_the_algorithm() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"
        let path = "${./lib}"; hash = builtins.hashString "sha256";
        in !(builtins.hasContext (hash path))
            && hash path == hash (builtins.unsafeDiscardStringContext path)
    "#,
            &source
        ),
        Ok(Value::Bool(true))
    );
    assert!(matches!(
        Nix2_36.evaluate_archive(
            r#"builtins.hashString (builtins.substring 0 6 "sha256${./lib}") "x""#,
            &source
        ),
        Err(Error::Type(_))
    ));
}

#[test]
fn disabled_no_chroot_is_ordinary_data_as_in_nix_2_36() {
    // nixpkgs github-runner sets __noChroot = stdenv.hostPlatform.isDarwin.
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let mk = attrs: derivation ({name="x"; system="x86_64-linux"; builder="/b"; __noChroot=false;} // attrs);
            plain = mk {};
            structured = mk {__structuredAttrs=true;};
        in [plain.drvPath plain.outPath structured.drvPath structured.outPath]
    "#;
    // Nix 2.36.0 stores ("__noChroot","") in the environment and false in
    // the structured JSON.
    let expected = [
        "8cb7xjpdj086qajqas4iqiiky08kwq8y-x.drv",
        "91y36aj8snxg1c20432b1ic9kmvl4fhj-x",
        "4jq3r052daqawpw4vbr0rhm3c3d40rzs-x.drv",
        "gbyzx59p55jk69dzl94cr1spgir201ny-x",
    ];
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(format!("/nix/store/{s}")))
                .collect()
        ))
    );
    for value in ["true", "null", "\"\"", "0"] {
        let enabled = format!(
            r#"(derivation {{name="x"; system="x86_64-linux"; builder="/b"; __noChroot={value};}}).drvPath"#
        );
        assert_eq!(
            Nix2_36.evaluate_archive(&enabled, &source),
            Err(Error::Unsupported("special derivation attributes")),
            "{value}"
        );
    }
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"builtins.warn (builtins.substring 0 1 "é") (builtins.warn (builtins.substring 0 1 "é${./lib}") 42)"#,
            &source
        ),
        Ok(Value::Int(42))
    );
}
