use super::{
    BTreeMap, Error, FlakeClosure, LargeSource, archive, closure, flake_closure, json, lock,
};

#[test]
fn required_indirect_input_matches_offline_nix_2_36_without_registries() {
    let lib = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"child\"; }; }\n",
    )]);
    let lock = lock(
        json!({"lib":{
            "original":{"type":"indirect","id":"flake-utils"},
            "locked":{"type":"github","owner":"numtide","repo":"flake-utils",
                      "rev":super::REV,"narHash":lib.hash,"lastModified":1700000000}
        }}),
        json!({"flake-utils":"lib"}),
    );
    let root = r#"{
      outputs = { self, flake-utils, ... }: {
        packages.x86_64-linux.default = derivation {
          name = flake-utils.label;
          system = "x86_64-linux";
          builder = "/never";
        };
      };
    }"#;
    let result = closure(root, &lock, &[("lib", &lib)], "default").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/al23hhx6mszz2ggm03k4z74c8ia90kxj-child.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/4d7xsgyhzddzbvp53gimd6v86cil94gh-child"
    );
}

#[test]
fn darwin_sandbox_metadata_matches_nix_2_36() {
    let metadata = r#"
        __darwinAllowLocalNetworking = true;
        __impureHostDeps = [ "/bin/sh" "/usr/lib/libSystem.B.dylib" ];
        __propagatedImpureHostDeps = [ "/dev/null" ];
        __propagatedSandboxProfile = "propagated metadata";
        __sandboxProfile = "metadata";
    "#;
    let lock = lock(json!({}), json!({}));
    for (flag, drv_hash, out_hash, field, expected) in [
        (
            "",
            "gqzgx43l6mrqs1sqmp2qkmm6jlnwr86p",
            "59xb2rhqcsd05rmklpf89prc0jqy4bfy",
            "env",
            json!({
                "__darwinAllowLocalNetworking": "1",
                "__impureHostDeps": "/bin/sh /usr/lib/libSystem.B.dylib",
                "__propagatedImpureHostDeps": "/dev/null",
                "__propagatedSandboxProfile": "propagated metadata",
                "__sandboxProfile": "metadata",
            }),
        ),
        (
            "__structuredAttrs = true;",
            "dpi4896xp121mns4pnii99s3yb32qhrm",
            "r36w0p5qkpjb3dwp0v6alx5m5hzkjjz0",
            "structuredAttrs",
            json!({
                "__darwinAllowLocalNetworking": true,
                "__impureHostDeps": ["/bin/sh", "/usr/lib/libSystem.B.dylib"],
                "__propagatedImpureHostDeps": ["/dev/null"],
                "__propagatedSandboxProfile": "propagated metadata",
                "__sandboxProfile": "metadata",
            }),
        ),
    ] {
        let flake = format!(
            r#"{{ outputs = {{ self }}: {{ packages.aarch64-darwin.default = derivation {{
            name = "darwin-metadata"; builder = "/ignore"; system = "aarch64-darwin";
            {metadata} {flag}
        }}; }}; }}"#
        );
        let root = archive(&[("flake.nix", &flake)]);
        let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let result = flake_closure(
            &lock,
            &verified,
            &BTreeMap::new(),
            "aarch64-darwin",
            "default",
        )
        .unwrap();
        assert_eq!(
            result.drv_path,
            format!("/nix/store/{drv_hash}-darwin-metadata.drv")
        );
        assert_eq!(
            result.outputs()["out"],
            format!("/nix/store/{out_hash}-darwin-metadata")
        );
        let actual = &result.derivations[&result.drv_path].json[field];
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&actual[key], value, "{field}.{key}");
        }
    }
    let flake = r#"{ outputs = { self }: { packages.aarch64-darwin.default = derivation {
        name = "darwin-metadata"; builder = "/ignore"; system = "aarch64-darwin"; __noChroot = true;
    }; }; }"#;
    let root = archive(&[("flake.nix", flake)]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let error = flake_closure(
        &lock,
        &verified,
        &BTreeMap::new(),
        "aarch64-darwin",
        "default",
    )
    .unwrap_err();
    assert_eq!(
        error.root(),
        &Error::Unsupported("special derivation attributes")
    );
}

fn plan(attrs: &str) -> Result<FlakeClosure, Error> {
    let flake = format!(
        r#"{{ outputs = {{ self }}:
            let mk = x: derivation ({{ system = "x86_64-linux"; builder = "/nonexistent"; name = "structured-case"; }} // x);
                lib = mk {{ name = "dependency"; }};
            in {{ packages.x86_64-linux.default = mk {{ {attrs} }}; }};
        }}"#
    );
    closure(&flake, &lock(json!({}), json!({})), &[], "default")
}

#[test]
fn private_structured_metadata_preserves_json_and_dependencies() {
    // Nix 2.36.0, offline derivation show --recursive. A nixpkgs recipe
    // spells its own metadata key without the d in __structuredAttrs.
    let result = plan(
        r#"
        __structuredAttrs = true;
        __structureAttrs = true;
        __custom = { answer = 42; nested = [ "a" null lib ]; };
        __ignored = null;
        __ignoreNulls = true;
    "#,
    )
    .unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/v7p0hbja20gnyjz5bpcrvj2h51j3fkiz-structured-case.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/z1xf5zzic591rxf2dw63y63gvf3zwvm4-structured-case"
    );
    let record = &result.derivations[&result.drv_path].json;
    assert_eq!(
        record["structuredAttrs"],
        json!({
            "__structureAttrs": true,
            "__custom": { "answer": 42, "nested": ["a", null, "/nix/store/lbsr2kp3q58pm6vidl4dwr6hfpwskf6p-dependency"] },
            "builder": "/nonexistent", "name": "structured-case", "system": "x86_64-linux"
        })
    );
    assert_eq!(
        record["inputs"]["drvs"],
        json!({
            "rr7n4yq03ncis66k2a19645mk9k66xjw-dependency.drv": {"dynamicOutputs": {}, "outputs": ["out"]}
        })
    );
}

#[test]
fn structured_metadata_does_not_enable_experimental_controls() {
    for attrs in [
        "__contentAddressed = false;",
        "__impure = false;",
        "__ignoreNulls = true; __impure = null;",
    ] {
        let result = plan(&format!("__structuredAttrs = true; {attrs}")).unwrap();
        assert_eq!(
            result.drv_path,
            "/nix/store/h88j1zxnp38573rbm411ma542y0y1ylr-structured-case.drv"
        );
    }
    for attrs in [
        "__structuredAttrs = true; __contentAddressed = true;",
        "__structuredAttrs = true; __impure = true;",
        "__structuredAttrs = true; __noChroot = true;",
        "__structuredAttrs = true; __functor = true;",
        "__structuredAttrs = true; __toString = true;",
        "__custom = true;",
    ] {
        assert_eq!(
            plan(attrs).unwrap_err().root(),
            &Error::Unsupported("special derivation attributes"),
            "{attrs}"
        );
    }
}

#[test]
fn locked_git_source_info_matches_nix_2_36() {
    let lib = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"child\"; }; }\n",
    )]);
    let url = "https://github.com/example/tools.git";
    let lock = lock(
        json!({"lib":{
            "original":{"type":"git","url":url},
            "locked":{"type":"git","url":url,"rev":super::REV,"narHash":lib.hash,
                      "lastModified":1700000000,"revCount":19,"ref":"refs/heads/main"}
        }}),
        json!({"lib":"lib"}),
    );
    let root = r#"{
  inputs.lib.url = "git+https://github.com/example/tools.git";
  outputs = { self, lib }: {
    packages.x86_64-linux.default = derivation {
      name = lib.label;
      system = "x86_64-linux";
      builder = "/never";
      inherit (lib) rev shortRev revCount lastModified narHash;
      source = lib.outPath;
      attrs = builtins.toJSON (builtins.attrNames lib.sourceInfo);
      flag = if lib.submodules || lib.sourceInfo.submodules then "yes" else "no";
    };
  };
}"#;
    let result = closure(root, &lock, &[("lib", &lib)], "default").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/6nnm01kqm0pgsvdz081qbd6x61dmjhwi-child.drv"
    );
    assert_eq!(
        result.outputs()["out"],
        "/nix/store/fpi72kabqam4gsdl8gi6jwg1hk5l81v7-child"
    );
    let other = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"child\"; }; }",
    )]);
    assert!(closure(root, &lock, &[("lib", &other)], "default").is_err());
}
