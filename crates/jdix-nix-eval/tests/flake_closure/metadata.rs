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
    // Checked with Nix 2.36.0: the value is the input, not the default.
    let default = root.replace("flake-utils,", r#"flake-utils ? { label = "default"; },"#);
    let run = |lock: &str| closure(&default, lock, &[("lib", &lib)], "default");
    assert_eq!(run(&lock).unwrap().drv_path, result.drv_path);
    // Nix would look the name up. jdix does not use the default instead.
    let empty = super::lock(json!({}), json!({}));
    let error = closure(&default, &empty, &[], "default").unwrap_err();
    assert_eq!(
        error.to_string(),
        "checking flake inputs: flake node \"root\": checking flake declarations: unsupported Nix feature: implicit flake inputs"
    );
}

// Nix 2.36.0 does not compare the inputs of an input with that input's own flake.nix.
// jdix does, but must know every way to declare the same input.
#[test]
fn inputs_of_an_input_must_match_its_own_declarations() {
    let run = |inputs: &str, change: &dyn Fn(&mut super::Value)| {
        let mid = archive(&[(
            "flake.nix",
            &format!("{{ {inputs} outputs = inputs: {{ inherit (inputs.flake-parts) label; }}; }}"),
        )]);
        let parts = archive(&[(
            "flake.nix",
            r#"{ inputs.lib.url = "github:example/other"; outputs = { self, lib }: { inherit (lib) label; }; }"#,
        )]);
        let lib = archive(&[(
            "flake.nix",
            r#"{ outputs = { self }: { label = "child"; }; }"#,
        )]);
        let mut nodes = json!({
            "mid": super::github("mid", &mid.hash),
            "lib": super::github("lib", &lib.hash),
            "parts": {
                "inputs": {"lib": ["mid", "lib"]},
                "original": {"type":"indirect","id":"flake-parts"},
                "locked": {"type":"github","owner":"hercules-ci","repo":"flake-parts",
                           "rev":super::REV,"narHash":parts.hash,"lastModified":1700000000}
            }
        });
        nodes["mid"]["inputs"] = json!({"lib":"lib","flake-parts":"parts"});
        change(&mut nodes);
        let root = r#"{
          inputs.mid.url = "github:example/mid";
          outputs = { self, mid }: {
            packages.x86_64-linux.default = derivation {
              name = mid.label;
              system = "x86_64-linux";
              builder = "/never";
            };
          };
        }"#;
        let mut sources = vec![("mid", &mid), ("lib", &lib), ("parts", &parts)];
        if nodes.get("other").is_some() {
            sources.push(("other", &lib));
        }
        closure(
            root,
            &lock(nodes, json!({"mid":"mid"})),
            &sources,
            "default",
        )
        .map(|closure| closure.drv_path)
        .map_err(|error| error.to_string())
    };
    let inputs =
        r#"inputs.lib.url = "github:example/lib"; inputs.flake-parts.inputs.lib.follows = "lib";"#;
    assert_eq!(
        run(inputs, &|_| {}).unwrap(),
        "/nix/store/al23hhx6mszz2ggm03k4z74c8ia90kxj-child.drv"
    );
    let refused = |input: &str, says: &str| {
        Err(format!(
            "checking flake inputs: flake node \"mid\": input \"mid/{input}\" does not match its lock declaration: the flake.nix of \"mid\" has {says}"
        ))
    };
    // A branch in flake.nix, but a commit in the lock, as after a removed override.
    let branch = inputs.replace("example/lib", "example/lib/main");
    let pinned = |nodes: &mut super::Value| {
        nodes["lib"]["original"]["rev"] = json!(super::REV);
    };
    assert_eq!(
        run(&branch, &pinned),
        refused(
            "lib",
            &format!(
                r#""github:example/lib/main", but flake.lock has "github:example/lib/{}""#,
                super::REV
            )
        )
    );
    // The lock gives the input another dependency than flake.nix does.
    let lost = |nodes: &mut super::Value| {
        nodes["other"] = nodes["lib"].clone();
        nodes["parts"]["inputs"]["lib"] = json!("other");
    };
    assert_eq!(
        run(inputs, &lost),
        refused(
            "flake-parts/lib",
            r#"follows "mid/lib", but flake.lock has "github:example/lib""#
        )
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
fn ordinary_private_attributes_match_nix_2_36() {
    // The diffimg dependency of KiCad uses __structureAttrs without the d.
    // Only __structuredAttrs switches the derivation to structured mode.
    for (attrs, hash, expected) in [
        (
            "__structureAttrs = true;",
            "izxagm85m9sximh0xw5vbgb6g0izdanp",
            json!({"__structureAttrs": "1"}),
        ),
        (
            r#"__custom = true; __hidden = [ "hello" 9 ];"#,
            "5gizvs6zlwq6vz6yv1qh827s6840c7hc",
            json!({"__custom": "1", "__hidden": "hello 9"}),
        ),
        (
            "__structuredAttrs = false;",
            "vwf29ybpcz6fw2f4msc8rc84b6jlr889",
            json!({"__structuredAttrs": ""}),
        ),
        (
            r#"__custom = "string"; __contentAddressed = false;"#,
            "5dwm1zv13fi1yazwa3l4y5cny3qlzsin",
            json!({"__custom": "string"}),
        ),
    ] {
        let result = plan(attrs).unwrap();
        assert_eq!(
            result.drv_path,
            format!("/nix/store/{hash}-structured-case.drv")
        );
        let record = &result.derivations[&result.drv_path].json;
        assert!(record.get("structuredAttrs").is_none());
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(record["env"][key], *value);
        }
    }
    assert!(plan(r#"__custom = { name = "x"; };"#).is_err());
}

#[test]
fn experimental_controls_are_consumed_in_both_modes() {
    for (mode, hash) in [
        ("", "phx3ybbmnh1rw52vw1mprzczgvvhwjr6"),
        (
            "__structuredAttrs = true;",
            "h88j1zxnp38573rbm411ma542y0y1ylr",
        ),
    ] {
        for attrs in [
            "__contentAddressed = false;",
            "__impure = false;",
            "__ignoreNulls = true; __impure = null;",
            "__ignoreNulls = true; __foo = null;",
        ] {
            let result = plan(&format!("{mode} {attrs}")).unwrap();
            assert_eq!(
                result.drv_path,
                format!("/nix/store/{hash}-structured-case.drv")
            );
        }
        for attrs in [
            "__contentAddressed = true;",
            "__impure = true;",
            "__noChroot = true;",
            "__functor = true;",
            "__toString = true;",
        ] {
            assert_eq!(
                plan(&format!("{mode} {attrs}")).unwrap_err().root(),
                &Error::Unsupported("special derivation attributes"),
                "{mode} {attrs}"
            );
        }
        for attrs in [r#"__impure = "";"#, r#"__contentAddressed = "1";"#] {
            assert!(plan(&format!("{mode} {attrs}")).is_err());
        }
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

#[test]
fn locked_generic_git_inputs_evaluate_with_source_info() {
    let dep = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"from-dep\"; }; }\n",
    )]);
    for url in [
        "file:///work/dep",
        "https://gitlab.example.com/team/dep.git",
    ] {
        let lock = lock(
            json!({"dep":{
                "original":{"type":"git","url":url},
                "locked":{"type":"git","url":url,"ref":"refs/heads/main",
                          "rev":super::REV,"narHash":dep.hash,
                          "lastModified":1700000000,"revCount":3}
            }}),
            json!({"dep":"dep"}),
        );
        let root = format!(
            r#"{{
  inputs.dep.url = "git+{url}";
  outputs = {{ self, dep, ... }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "${{dep.label}}-${{toString dep.revCount}}-${{dep.shortRev}}-${{if dep.submodules || dep.sourceInfo.submodules then "yes" else "no"}}";
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
        );
        let result = closure(&root, &lock, &[("dep", &dep)], "default").unwrap();
        let name = result.derivations[&result.drv_path].json["env"]["name"]
            .as_str()
            .unwrap();
        assert_eq!(name, format!("from-dep-3-{}-no", &super::REV[..7]));
        let other = archive(&[(
            "flake.nix",
            "{ outputs = { self }: { label = \"wrong\"; }; }\n",
        )]);
        assert!(closure(&root, &lock, &[("dep", &other)], "default").is_err());
    }
}

#[test]
fn a_locked_git_directory_selects_the_flake_and_keeps_the_whole_tree() {
    let flake = |label: &str| {
        format!(
            "{{ outputs = {{ self }}: {{ label = \"{label}\"; shared = import ../shared.nix; }}; }}\n"
        )
    };
    let dep = archive(&[
        ("flake.nix", &flake("root")),
        ("shared.nix", "\"shared\"\n"),
        ("sub/flake.nix", &flake("sub")),
    ]);
    let url = "https://example.org/team/dep/";
    let root = format!(
        r#"{{
  inputs.dep.url = "git+{url}?dir=sub";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "${{dep.label}}-${{dep.shared}}-${{
        if dep.outPath == dep.sourceInfo.outPath + "/sub" then "yes" else "no"}}";
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
    );
    let recorded = |original: &str, locked: &str| {
        lock(
            json!({"dep":{
                "original":{"type":"git","url":original,"dir":"sub"},
                "locked":{"type":"git","url":locked,"dir":"sub","ref":"refs/heads/main",
                          "rev":super::REV,"narHash":dep.hash,
                          "lastModified":1700000000,"revCount":5}
            }}),
            json!({"dep":"dep"}),
        )
    };
    // Either record can repeat the directory in its URL.
    let repeated = format!("{url}?dir=sub");
    for original in [url, &repeated] {
        for locked in [url, &repeated] {
            let lock = recorded(original, locked);
            let result = closure(&root, &lock, &[("dep", &dep)], "default").unwrap();
            let name = result.derivations[&result.drv_path].json["env"]["name"]
                .as_str()
                .unwrap();
            assert_eq!(name, "sub-shared-yes", "{original} {locked}");
        }
    }
    // Another repository in the locked record is a replaced input, which the caller
    // names to the user. The flake has to declare the other record in any case, and one
    // record cannot name two directories.
    for other in [
        "https://example.org/team/other/".to_owned(),
        "https://example.org/team/other/?dir=sub".to_owned(),
        format!("{url}?dir=other"),
    ] {
        for (original, locked) in [(url, other.as_str()), (other.as_str(), url)] {
            let lock = recorded(original, locked);
            let replaced = original == url && !locked.contains("dir=other");
            assert_eq!(
                closure(&root, &lock, &[("dep", &dep)], "default").is_ok(),
                replaced,
                "{original} {locked}"
            );
            let named = jdix_nix_eval::locked_inputs::replaced_inputs(&lock).unwrap();
            assert!(!replaced || named.len() == 1, "{named:?}");
        }
    }
}

#[test]
fn locked_git_submodules_and_multi_option_queries() {
    let dep = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"sub-dep\"; }; }\n",
    )]);
    let url = "https://github.com/example/firmware.git";

    // Multi-option git query with submodules=1 in both parameter orders.
    let sub_lock = lock(
        json!({"dep":{
            "original":{"type":"git","url":url,"ref":"main","submodules":true},
            "locked":{"type":"git","url":url,"ref":"main","submodules":true,
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000,"revCount":5}
        }}),
        json!({"dep":"dep"}),
    );
    for declared_url in [
        format!("git+{url}?ref=main&submodules=1"),
        format!("git+{url}?submodules=1&ref=main"),
    ] {
        let root = format!(
            r#"{{
  inputs.dep.url = "{declared_url}";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "${{dep.label}}-${{if dep.submodules && dep.sourceInfo.submodules then "yes" else "no"}}";
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
        );
        let result = closure(&root, &sub_lock, &[("dep", &dep)], "default").unwrap();
        let name = result.derivations[&result.drv_path].json["env"]["name"]
            .as_str()
            .unwrap();
        assert_eq!(name, "sub-dep-yes", "{declared_url}");
    }

    // Multi-option git query with ref + shallow=1 in both parameter orders.
    let shallow_lock = lock(
        json!({"dep":{
            "original":{"type":"git","url":url,"ref":"nixos-unstable","shallow":true},
            "locked":{"type":"git","url":url,"ref":"nixos-unstable","shallow":true,
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000}
        }}),
        json!({"dep":"dep"}),
    );
    for declared_url in [
        format!("git+{url}?ref=nixos-unstable&shallow=1"),
        format!("git+{url}?shallow=1&ref=nixos-unstable"),
    ] {
        let root = format!(
            r#"{{
  inputs.dep.url = "{declared_url}";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "${{dep.label}}-${{if dep.submodules || dep.sourceInfo.submodules then "yes" else "no"}}";
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
        );
        let result = closure(&root, &shallow_lock, &[("dep", &dep)], "default").unwrap();
        let name = result.derivations[&result.drv_path].json["env"]["name"]
            .as_str()
            .unwrap();
        assert_eq!(name, "sub-dep-no", "{declared_url}");
    }

    // Declaration mismatch when flake.nix omits submodules=1 while flake.lock sets submodules: true.
    let undeclared_sub_root = format!(
        r#"{{
  inputs.dep.url = "git+{url}?ref=main";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = dep.label;
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
    );
    assert!(closure(&undeclared_sub_root, &sub_lock, &[("dep", &dep)], "default").is_err());

    // Original omits submodules while locked sets submodules: true -> fail closed.
    let mismatched_lock = lock(
        json!({"dep":{
            "original":{"type":"git","url":url,"ref":"main"},
            "locked":{"type":"git","url":url,"ref":"main","submodules":true,
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000,"revCount":5}
        }}),
        json!({"dep":"dep"}),
    );
    assert!(
        closure(
            &undeclared_sub_root,
            &mismatched_lock,
            &[("dep", &dep)],
            "default"
        )
        .is_err()
    );

    // git+file:// with submodules=true fails closed.
    let file_sub_lock = lock(
        json!({"dep":{
            "original":{"type":"git","url":"file:///work/dep","submodules":true},
            "locked":{"type":"git","url":"file:///work/dep","submodules":true,
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000,"revCount":5}
        }}),
        json!({"dep":"dep"}),
    );
    let file_sub_root = r#"{
  inputs.dep.url = "git+file:///work/dep?submodules=1";
  outputs = { self, dep }: {
    packages.x86_64-linux.default = derivation {
      name = dep.label;
      system = "x86_64-linux";
      builder = "/never";
    };
  };
}"#;
    assert!(closure(file_sub_root, &file_sub_lock, &[("dep", &dep)], "default").is_err());
}

// Recorded from Nix 2.36.0. An input whose own flake sets
// `inputs.self.submodules = true` is locked with `submodules` although its URL
// does not ask for them. A lock without the attribute stays valid: Nix reads
// the input as locked and ignores the option.
#[test]
fn an_inputs_own_submodule_request_explains_its_lock() {
    let url = "https://github.com/example/firmware.git";
    let root = format!(
        r#"{{
  inputs.dep.url = "git+{url}?ref=main";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "dep-${{if dep.submodules then "yes" else "no"}}";
      system = "x86_64-linux";
      builder = "/never";
    }};
  }};
}}"#
    );
    let name = |options: &str, locked_submodules: Option<bool>| {
        let dep = archive(&[(
            "flake.nix",
            &format!("{{ inputs.self = {{ {options} }}; outputs = {{ self }}: {{ }}; }}\n"),
        )]);
        let mut node = json!({
            "original":{"type":"git","url":url,"ref":"main"},
            "locked":{"type":"git","url":url,"ref":"main",
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000,"revCount":5}
        });
        if let Some(flag) = locked_submodules {
            node["locked"]["submodules"] = json!(flag);
        }
        let lock = lock(json!({ "dep": node }), json!({"dep":"dep"}));
        let result = closure(&root, &lock, &[("dep", &dep)], "default").ok()?;
        let name = &result.derivations[&result.drv_path].json["env"]["name"];
        Some(name.as_str().unwrap().to_owned())
    };
    let yes = Some("dep-yes".to_owned());
    let no = Some("dep-no".to_owned());
    assert_eq!(name("submodules = true;", Some(true)), yes);
    assert_eq!(name("submodules = true; lfs = false;", Some(true)), yes);
    assert_eq!(name("submodules = true;", None), no);
    assert_eq!(name("submodules = false;", None), no);
    assert_eq!(name("lfs = true;", None), no);
    // Nothing else explains submodules that the URL does not ask for.
    assert_eq!(name("", Some(true)), None);
    assert_eq!(name("submodules = false;", Some(true)), None);
    assert_eq!(name("lfs = false;", Some(true)), None);
    assert_eq!(name("submodules = true;", Some(false)), None);
    assert_eq!(name("other = true;", None), None);
}

#[test]
fn locked_sourcehut_input_evaluates_with_source_info() {
    let dep = archive(&[(
        "flake.nix",
        "{ outputs = { self }: { label = \"srht\"; }; }\n",
    )]);
    let lock = lock(
        json!({"dep":{
            "original":{"type":"sourcehut","owner":"~alice","repo":"dep"},
            "locked":{"type":"sourcehut","owner":"~alice","repo":"dep",
                      "rev":super::REV,"narHash":dep.hash,
                      "lastModified":1700000000}
        }}),
        json!({"dep":"dep"}),
    );
    let root = r#"{
  inputs.dep.url = "sourcehut:~alice/dep";
  outputs = { self, dep }: {
    packages.x86_64-linux.default = derivation {
      name = "${dep.label}-${dep.shortRev}";
      system = "x86_64-linux";
      builder = "/never";
      inherit (dep) rev shortRev lastModified lastModifiedDate narHash;
      hasSubmodules = if dep.sourceInfo ? submodules then "yes" else "no";
    };
  };
}"#;
    let result = closure(root, &lock, &[("dep", &dep)], "default").unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["name"], format!("srht-{}", &super::REV[..7]));
    assert_eq!(env["rev"], super::REV);
    assert_eq!(env["shortRev"], &super::REV[..7]);
    assert_eq!(env["lastModified"], "1700000000");
    assert_eq!(env["narHash"], dep.hash);
    assert_eq!(env["hasSubmodules"], "no");
}

// Some locks in use omit `lastModified` from a FlakeHub release. Nix 2.36.0
// evaluates them, and the input then has no `lastModified` either.
#[test]
fn a_flakehub_release_can_be_locked_without_its_time() {
    let dep = archive(&[("flake.nix", "{ outputs = { self }: { }; }\n")]);
    let range = "https://flakehub.com/f/example/dep/0.1.%2A.tar.gz";
    let url = format!(
        "https://api.flakehub.com/f/pinned/example/dep/0.1.5%2Brev-{}/018d7c73-3161-76d5-aca1-5929105b0aa0/source.tar.gz",
        super::REV
    );
    let root = format!(
        r#"{{
  inputs.dep.url = "{range}";
  outputs = {{ self, dep }}: {{
    packages.x86_64-linux.default = derivation {{
      name = "dep-${{toString dep.revCount}}";
      system = "x86_64-linux";
      builder = "/never";
      inherit (dep) rev narHash;
      time = dep.lastModified or "none";
      date = dep.sourceInfo.lastModifiedDate or "none";
    }};
  }};
}}"#
    );
    let locked = json!({"type":"tarball","url":url,"narHash":dep.hash,
                        "rev":super::REV,"revCount":5});
    let eval = |locked: serde_json::Value| {
        let lock = lock(
            json!({"dep":{"original":{"type":"tarball","url":range},"locked":locked}}),
            json!({"dep":"dep"}),
        );
        closure(&root, &lock, &[("dep", &dep)], "default")
            .map(|result| result.derivations[&result.drv_path].json["env"].clone())
    };
    let env = eval(locked.clone()).unwrap();
    assert_eq!(env["name"], "dep-5");
    assert_eq!(env["rev"], super::REV);
    assert_eq!(env["narHash"], dep.hash);
    assert_eq!(
        (&env["time"], &env["date"]),
        (&json!("none"), &json!("none"))
    );

    let with = |key: &str, value: serde_json::Value| {
        let mut locked = locked.clone();
        locked[key] = value;
        eval(locked)
    };
    let env = with("lastModified", json!(1700000000)).unwrap();
    assert_eq!(env["time"], "1700000000");
    // The other attributes stay required and checked.
    for (key, value) in [
        ("lastModified", json!(-1)),
        ("lastModified", json!("1700000000")),
        ("revCount", json!(0)),
        ("rev", json!("1".repeat(40))),
        ("submodules", json!(true)),
        (
            "narHash",
            json!("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ),
    ] {
        assert!(with(key, value.clone()).is_err(), "{key} = {value}");
    }
    for key in ["narHash", "rev", "revCount"] {
        let mut locked = locked.clone();
        locked.as_object_mut().unwrap().remove(key);
        assert!(eval(locked).is_err(), "{key}");
    }
}

// Nix 2.36.0 neither applies nor mentions the settings of an input. It checks their
// types only while it locks the input, not in a flake that is locked already.
#[test]
fn settings_of_inputs_are_ignored_whatever_they_are() {
    use jdix_nix_eval::verified::{Installable, ResolvedInstallable, resolve_installable};
    let resolve = |settings: [&str; 3]| -> Result<ResolvedInstallable, Error> {
        let [root, dep, deep] = settings.map(|text| format!("{{ {text}"));
        let deep = archive(&[(
            "flake.nix",
            &format!("{deep} outputs = {{ self }}: {{ label = \"child\"; }}; }}"),
        )]);
        let dep = archive(&[(
            "flake.nix",
            &format!(
                r#"{dep} inputs.deep.url = "github:example/deep";
                outputs = {{ self, deep }}: {{ inherit (deep) label; }}; }}"#
            ),
        )]);
        let root = format!(
            r#"{root} inputs.dep.url = "github:example/dep";
            outputs = {{ self, dep }}: {{ packages.x86_64-linux.default = derivation {{
              name = dep.label; system = "x86_64-linux"; builder = "/never";
            }}; }}; }}"#
        );
        let mut nodes = json!({
            "dep": super::github("dep", &dep.hash),
            "deep": super::github("deep", &deep.hash),
        });
        nodes["dep"]["inputs"] = json!({"deep":"deep"});
        let lock = lock(nodes, json!({"dep":"dep"}));
        let root = archive(&[("flake.nix", &root), ("flake.lock", &lock)]);
        let [root, dep, deep] =
            [&root, &dep, &deep].map(|data| LargeSource::verify(&data.nar, &data.hash).unwrap());
        let inputs = BTreeMap::from([("dep".to_owned(), &dep), ("deep".to_owned(), &deep)]);
        let package = Installable::Package("");
        resolve_installable(&lock, &root, &inputs, super::SYSTEM, package)
    };
    let plain = resolve([""; 3]).unwrap();
    assert!(plain.ignored_nix_config.is_empty());
    for settings in [
        r#"nixConfig.extra-trusted-substituters = [ "https://cache.example.invalid" ];"#,
        "nixConfig = { sandbox = false; pure-eval = false; allow-import-from-derivation = true; };",
        "nixConfig.unknown = { a = 1; };",
        "nixConfig.unknown = x: x;",
        r#"nixConfig.extra-substituters = [ "https://${throw "not read"}" ];"#,
        r#"nixConfig.${throw "not read"} = 1;"#,
        r#"nixConfig = rec { unknown = throw "not read"; };"#,
        r#"nixConfig = throw "not read";"#,
        "nixConfig = 1;",
    ] {
        for all in [["", settings, ""], ["", "", settings]] {
            assert_eq!(resolve(all).unwrap(), plain, "{settings}");
        }
        // Those of the flake itself could apply.
        let error = resolve([settings, "", ""]).unwrap_err();
        assert!(error.to_string().contains("unsupported"), "{error}");
    }
    // Names that are reported for the root are also reported here.
    let known =
        r#"nixConfig = { extra-substituters = [ "https://a.invalid" ]; sandbox = false; };"#;
    let known = resolve(["", known, ""]).unwrap();
    assert_eq!(known.ignored_nix_config, ["extra-substituters"]);
    assert_eq!(known.closure, plain.closure);
}
