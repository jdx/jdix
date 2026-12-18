use mise_pkg_nix_eval::{Error, Value, evaluate};

fn encoded(body: &str) -> Value {
    Value::String(format!(
        "<?xml version='1.0' encoding='utf-8'?>\n<expr>\n{body}</expr>\n"
    ))
}

#[test]
fn serializes_the_data_used_by_nixos_boot_loader_configuration() {
    // Checked against Nix 2.36.0. Whitespace is part of the derivation input.
    let source = r#"builtins.toXML {
        timeout = -1;
        devices = [ "/dev/vda" "/dev/sdb" ];
        efiSupport = false;
        default = null;
    }"#;
    let body = r#"  <attrs>
    <attr name="default">
      <null />
    </attr>
    <attr name="devices">
      <list>
        <string value="/dev/vda" />
        <string value="/dev/sdb" />
      </list>
    </attr>
    <attr name="efiSupport">
      <bool value="false" />
    </attr>
    <attr name="timeout">
      <int value="-1" />
    </attr>
  </attrs>
"#;
    assert_eq!(evaluate(source), Ok(encoded(body)));
}

#[test]
fn escapes_xml_names_and_values_and_keeps_empty_collections() {
    let expr = r#"__toXML { outPath = [ {} [] ]; "<>\"&'\n" = "<\">&'\n\r\t 𝄞"; }"#;
    let body = concat!(
        "  <attrs>\n",
        "    <attr name=\"&lt;&gt;&quot;&amp;'&#xA;\">\n",
        "      <string value=\"&lt;&quot;&gt;&amp;'&#xA;\r\t 𝄞\" />\n",
        "    </attr>\n",
        "    <attr name=\"outPath\">\n",
        "      <list>\n",
        "        <attrs>\n        </attrs>\n",
        "        <list>\n        </list>\n",
        "      </list>\n",
        "    </attr>\n",
        "  </attrs>\n",
    );
    assert_eq!(evaluate(expr), Ok(encoded(body)));
}

#[test]
fn formats_floats_at_six_significant_digits() {
    for (number, result) in [
        ("2.0", "2"),
        ("1.23456789", "1.23457"),
        ("100000.5", "100000"),
        ("999999.7", "1e+06"),
        ("1.0e20", "1e+20"),
        ("0.0001", "0.0001"),
        ("0.000000012345", "1.2345e-08"),
        (r#"builtins.fromJSON "-0.0""#, "-0"),
    ] {
        assert_eq!(
            evaluate(&format!("builtins.toXML ({number})")),
            Ok(encoded(&format!("  <float value=\"{result}\" />\n"))),
            "{number}"
        );
    }
}

#[test]
fn rejects_non_data_values_and_limits_recursive_or_repeated_expansion() {
    for value in [
        r#"{type="derivation"; outPath="x";}"#,
        "(x: x)",
        "builtins.add",
    ] {
        assert!(
            matches!(
                evaluate(&format!("builtins.toXML {value}")),
                Err(Error::Unsupported(_))
            ),
            "{value}"
        );
    }
    for value in ["let xs = [xs]; in xs", "builtins.genList (_: true) 40000"] {
        assert_eq!(
            evaluate(&format!("builtins.toXML ({value})")),
            Err(Error::Limit),
            "{value}"
        );
    }
}
