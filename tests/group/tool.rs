use super::{
    SYSTEM, base64, directory, directory_with_mode, fresh_root, nar_tokens, private_dir,
    signed_cache, writable,
};
use jdix_lib::nix::nixpkgs::{
    LargeSource, SelectError, Suggestion, Suggestions, Tool, ToolError, ToolRecord, Unfree, select,
    select_library, select_tool, select_tool_allowing, select_tool_explained, select_tool_locked,
    select_tool_suggesting,
};
use jdix_lib::nix::{Client, InstallError};
use sha2::{Digest, Sha256};
use std::io;

const MODULE: &str = r#"{ system, ... }:
  let
    mk = outputs: derivation {
      name = "demo-tool-2.0"; inherit system outputs; builder = "/never-run";
    } // { version = "rolling"; };
    single = mk [ "out" ];
    split = mk [ "out" "bin" ];
  in {
    inherit single;
    alias = single // { pname = "renamed"; bin = throw "unrelated passthrough"; };
    python3Packages.demo = single;
    nested.demo = split // { pname = throw "not used"; meta.mainProgram = "demo"; };
    forged = split // { bin = single.out; };
    missing = mk [ "lib" ];
    escape = single // { meta.mainProgram = "../other"; };
    invalid = single // { meta.mainProgram = null; };
  }"#;

fn archive(module: &str) -> Vec<u8> {
    directory(&[("default.nix", module)])
}

fn source(nar: &[u8]) -> LargeSource<'_> {
    let pin = format!("sha256-{}", base64(&Sha256::digest(nar)));
    LargeSource::verify(nar, &pin).unwrap()
}

#[test]
fn chooses_the_declared_binary_and_a_single_program_name() {
    let nar = archive(MODULE);
    let source = source(&nar);
    for (attr, output, program) in [
        ("single", "out", "demo-tool"),
        ("alias", "out", "renamed"),
        ("nested.demo", "bin", "demo"),
    ] {
        let lock = select_tool(&source, SYSTEM, attr).unwrap().record();
        assert_eq!(lock.main_program, program);
        assert_eq!(
            &lock.selection,
            select(&source, SYSTEM, attr, output).unwrap().record()
        );
    }
    for attr in ["forged", "missing", "escape", "invalid", "unknown"] {
        assert!(select_tool(&source, SYSTEM, attr).is_err(), "{attr}");
    }
    // Named library selection must not force program metadata.
    assert!(select(&source, SYSTEM, "invalid", "out").is_ok());
}

#[test]
fn a_man_output_is_only_offered_if_users_should_have_it() {
    let module = r#"{ system, ... }:
      let
        mk = outputs: derivation {
          name = "demo-tool-2.0"; inherit system outputs; builder = "/never-run";
        };
        split = mk [ "bin" "man" "out" ];
        wants = tool: outputsToInstall: tool // { meta = { inherit outputsToInstall; }; };
        good = wants split [ "bin" "man" ];
      in {
        inherit good;
        named = good.man // { inherit (good) meta; };
        replaced = good // { man = throw "not an output"; };
        unlisted = wants split [ "bin" ];
        absent = wants (mk [ "bin" ]) [ "bin" "man" ];
        text = wants split "man";
        throws = wants split (throw "no");
        element = wants split [ (throw "no") "man" ];
        plain = split;
        nometa = split // { meta = null; };
      }"#;
    let nar = archive(module);
    let source = source(&nar);
    let record = |attr: &str| {
        let tool = select_tool(&source, SYSTEM, attr).unwrap();
        assert_eq!(tool.output().record().output, "bin", "{attr}");
        // Released versions read this record, so it stays as it was.
        let lock = serde_json::to_value(tool.record()).unwrap();
        assert_eq!(lock.as_object().unwrap().len(), 2);
        assert!(select_tool_locked(&source, SYSTEM, attr, &tool.record()).is_ok());
        tool.man_output().map(|man| man.record().clone())
    };
    for attr in ["good", "named", "replaced"] {
        let man = record(attr).unwrap();
        assert_eq!((man.attr.as_str(), man.output.as_str()), (attr, "man"));
        let good = select(&source, SYSTEM, "good", "man").unwrap();
        assert_eq!(man.store_path, good.record().store_path);
        assert_eq!(man.drv_path, good.record().drv_path);
    }
    for attr in [
        "unlisted", "absent", "text", "throws", "element", "plain", "nometa",
    ] {
        assert_eq!(record(attr), None, "{attr}");
    }
}

// As mkDerivation does, `split.dev` is the same package with another default output.
#[test]
fn a_named_output_that_is_not_selected_is_reported() {
    let module = r#"{ system, ... }:
      let
        mk = outputs: derivation {
          name = "demo-tool-2.0"; inherit system outputs; builder = "/never-run";
        };
        split = mk [ "bin" "dev" "out" ];
        plain = mk [ "out" "dev" ];
      in {
        inherit split plain;
        set = { inherit split; dev = plain; };
      }"#;
    let nar = archive(module);
    let source = source(&nar);
    for (attr, output, ignored) in [
        ("split", "bin", None),
        ("split.bin", "bin", None),
        ("split.dev", "bin", Some("dev")),
        ("split.out", "bin", Some("out")),
        ("plain", "out", None),
        ("plain.out", "out", None),
        ("plain.dev", "out", Some("dev")),
        ("set.split", "bin", None),
        ("set.split.dev", "bin", Some("dev")),
        // A package of that name, not an output.
        ("set.dev", "out", None),
    ] {
        let tool = select_tool(&source, SYSTEM, attr).unwrap();
        assert_eq!(tool.output().record().output, output, "{attr}");
        assert_eq!(tool.ignored_output(), ignored, "{attr}");
        // A lock goes on working.
        assert!(select_tool_locked(&source, SYSTEM, attr, &tool.record()).is_ok());
    }
}

// As nixpkgs' `lib.extendDerivation` does, each output of a package is the whole package with
// `outputSpecified`. `nc` stands for `netcat`, which is `libressl.nc` with another `meta`.
const NAMED: &str = r#"{ system, ... }:
  let
    mk = outputs: extra: let
      drv = derivation { name = "demo-tool-2.0"; inherit system outputs; builder = "/never-run"; };
      common = drv // builtins.listToAttrs list // extra;
      list = map (name: { inherit name; value = common // {
        inherit (drv.${name}) outputName outPath;
        outputSpecified = true;
      }; }) outputs;
    in common;
    split = mk [
      "bin" "data" "debug" "dev" "devdoc" "devman" "dist" "doc" "info" "lib" "libgcc" "man" "nc"
      "out" "static" "terminfo" "udev" "webfont"
    ] { meta.outputsToInstall = [ "bin" "man" ]; };
    server = mk [ "out" "tools" ] { };
    kubectl = mk [ "out" "convert" ] { meta.mainProgram = "kubectl"; };
  in {
    inherit split server kubectl;
    nc = split.nc // { meta = split.meta // { mainProgram = "nc"; }; };
    tools = server.tools;
    first = mk [ "libs" "bin" "out" ] { };
    lz4 = mk [ "dev" "lib" "man" "out" ] { meta.mainProgram = "lz4"; };
    gone = mk [ "out" ] { meta.mainProgram = "gone"; };
    text = server.tools // { outputSpecified = "yes"; };
    throws = server.tools // { outputSpecified = throw "no"; };
    unknown = server.tools // { outputName = "other"; };
    moved = server.tools // { inherit (split) outPath; };
    pathless = server.tools // { outPath = throw "no"; };
    list = server.tools // { outPath = [ server.tools.outPath ]; };
  }"#;

#[test]
fn an_attribute_that_stands_for_an_output_offers_it() {
    let nar = archive(NAMED);
    let source = source(&nar);
    for (attr, output, named) in [
        ("nc", "bin", Some("nc")),
        ("split.nc", "bin", Some("nc")),
        ("tools", "out", Some("tools")),
        ("server.tools", "out", Some("tools")),
        // The usual outputs, and those that are not for programs.
        ("split", "bin", None),
        ("split.bin", "bin", None),
        ("split.out", "bin", None),
        ("server", "out", None),
        ("server.out", "out", None),
        // Nobody asked for the first output, as glibc's `libs` and lz4's `dev`.
        ("first", "bin", None),
        ("lz4", "out", None),
        ("gone", "out", None),
        ("text", "out", None),
        ("throws", "out", None),
        ("unknown", "out", None),
        // Its path is not that of the output.
        ("moved", "out", None),
        ("pathless", "out", None),
        ("list", "out", None),
    ] {
        let tool = select_tool(&source, SYSTEM, attr).unwrap();
        // Callers compare this with their locks, so it stays as it was.
        assert_eq!(tool.output().record().output, output, "{attr}");
        let found = tool.named_output();
        let found = found.as_ref().map(|tool| tool.record());
        let expected = named.map(|name| ToolRecord {
            selection: select(&source, SYSTEM, attr, name)
                .unwrap()
                .record()
                .clone(),
            main_program: tool.record().main_program,
        });
        assert_eq!(found, expected, "{attr}");
    }
    for name in [
        "data", "debug", "dev", "devdoc", "devman", "dist", "doc", "info", "lib", "libgcc", "man",
        "static", "terminfo", "udev", "webfont",
    ] {
        let tool = select_tool(&source, SYSTEM, &format!("split.{name}")).unwrap();
        assert!(tool.named_output().is_none(), "{name}");
        assert_eq!(tool.ignored_output(), Some(name));
    }
    let tool = select_tool(&source, SYSTEM, "split.nc").unwrap();
    assert_eq!(tool.ignored_output(), Some("nc"));
    assert_eq!(tool.named_output().unwrap().ignored_output(), None);
    let tool = select_tool(&source, SYSTEM, "nc").unwrap();
    assert!(tool.man_output().is_some());
    let named = tool.named_output().unwrap();
    assert!(named.man_output().is_none() && named.named_output().is_none());
    assert_eq!(named.record().main_program, "nc");
}

#[test]
fn a_lock_replays_the_output_it_has() {
    let nar = archive(NAMED);
    let source = source(&nar);
    for attr in ["nc", "tools", "server.tools"] {
        let tool = select_tool(&source, SYSTEM, attr).unwrap();
        let named = tool.named_output().unwrap().record();
        // The first is what 1.11 wrote, field by field.
        for lock in [tool.record(), named.clone()] {
            let text = serde_json::to_string(&lock).unwrap();
            let read: ToolRecord = serde_json::from_str(&text).unwrap();
            let again = select_tool_locked(&source, SYSTEM, attr, &read).unwrap();
            assert_eq!(again.record(), lock, "{attr}");
        }
        // Nothing but these two.
        let mut forged = [named.clone(), named.clone(), named];
        forged[0].main_program = "other".into();
        forged[1].selection.output = tool.record().selection.output;
        forged[2].selection.store_path = tool.record().selection.store_path;
        for lock in forged {
            assert!(matches!(
                select_tool_locked(&source, SYSTEM, attr, &lock),
                Err(SelectError::LockMismatch)
            ));
        }
    }
    // An output that isn't offered isn't accepted from a lock either.
    let mut lock = select_tool(&source, SYSTEM, "split.dev").unwrap().record();
    lock.selection = select(&source, SYSTEM, "split.dev", "dev")
        .unwrap()
        .record()
        .clone();
    assert!(matches!(
        select_tool_locked(&source, SYSTEM, "split.dev", &lock),
        Err(SelectError::LockMismatch)
    ));
}

#[test]
fn a_declared_program_can_be_missing_unless_another_output_was_named() {
    let nar = archive(NAMED);
    let source = source(&nar);
    let install = |tool: &Tool, files: &[(&str, &str)]| {
        let object = &tool.output().record().store_path;
        let parent = private_dir();
        let store = parent.path().join("store");
        let prefix = fresh_root(parent.path(), "tool");
        let bytes = directory_with_mode(files, true);
        let (client, cache) = signed_cache(&[(object, bytes, &[])]);
        let result = tool.install(&client, &store, &prefix, |key| Ok(&cache[key][..]));
        writable(&store);
        result.map(|report| {
            assert_eq!(&report.objects[0].source.store_path, object);
            tool.missing_program(&report).map(str::to_owned)
        })
    };
    let select = |attr| select_tool(&source, SYSTEM, attr).unwrap();
    // nixpkgs' cargo-edit declares `cargo-edit`, and has `cargo-add` and others.
    let gone = select("gone");
    let other = [("bin/gone-add", "inert")];
    assert_eq!(install(&gone, &other).unwrap().as_deref(), Some("gone"));
    assert_eq!(install(&gone, &[("bin/gone", "inert")]).unwrap(), None);
    let error = install(&gone, &[("lib/gone", "inert")]).unwrap_err();
    assert!(
        error.to_string().contains("has no program to run"),
        "{error}"
    );
    // `bin` has no `nc`, so this must not pass for netcat.
    let tool = select("nc");
    let error = install(&tool, &[("bin/openssl", "inert")]).unwrap_err();
    assert!(
        error.to_string().contains("cannot resolve tool program"),
        "{error}"
    );
    let named = tool.named_output().unwrap();
    assert_eq!(install(&named, &[("bin/nc", "inert")]).unwrap(), None);
    let error = install(&named, &[("share/nc", "inert")]).unwrap_err();
    assert!(
        error.to_string().contains("has no program to run"),
        "{error}"
    );
    // nixpkgs' kubectl-convert has the main program of the whole package.
    let named = select("kubectl.convert").named_output().unwrap();
    let files = [("bin/kubectl-convert", "inert")];
    assert_eq!(install(&named, &files).unwrap(), None);
    // The name is a guess here, so an old lock goes on installing what it did.
    let tool = select("tools");
    assert_eq!(install(&tool, &[("bin/serve", "inert")]).unwrap(), None);
    let named = tool.named_output().unwrap();
    assert_eq!(install(&named, &[("bin/ask", "inert")]).unwrap(), None);
}

// nixpkgs' nodejs takes over the attributes of nodejs-slim, drvAttrs and all
// included. Its ruby has a set with `__toString` as its version.
#[test]
fn a_package_can_carry_the_attributes_of_another_one() {
    let module = r#"{ system, ... }:
      let
        mk = name: outputs: derivation { inherit name system outputs; builder = "/never-run"; };
        slim = mk "slim-1.0" [ "out" "bin" ] // { version = "1.0"; };
        tool = mk "tool-1.0" [ "out" ];
      in {
        wrapper = tool // {
          inherit (slim) version drvAttrs all;
          pname = "tool";
          npm = throw "use slim.npm";
        };
        text = tool // { version = { major = "4"; __toString = self: "${self.major}.0.10"; }; };
      }"#;
    let nar = archive(module);
    let source = source(&nar);
    let wrapper = select_tool(&source, SYSTEM, "wrapper").unwrap().record();
    let text = select_tool(&source, SYSTEM, "text").unwrap().record();
    assert_eq!(wrapper.main_program, "tool");
    assert_eq!(wrapper.selection.output, "out");
    assert!(wrapper.selection.drv_path.ends_with("-tool-1.0.drv"));
    assert_eq!(wrapper.selection.drv_path, text.selection.drv_path);
    assert_eq!(wrapper.selection.store_path, text.selection.store_path);
    assert_eq!(text.selection.version, "4.0.10");
}

// nixpkgs' check-meta asks the predicate about each unfree package, and checks the rest itself.
const UNFREE: &str = r#"{ system, config, ... }:
  assert !(config ? allowUnfree);
  let
    mk = name: extra: derivation ({ inherit system name; builder = "/never-run"; } // extra);
    check = pkg:
      if !((config.allowUnfreePredicate or (_: false)) pkg) then throw "${pkg.name} has an unfree license"
      else pkg;
    bsl = { fullName = "Business Source License 1.1"; };
    unfree = pname: extra: check (mk "${pname}-1.0" extra
      // { inherit pname; version = "1.0"; meta.license = [ bsl { shortName = "eula"; } ]; });
    chain = builtins.foldl' (dep: i: unfree "p${toString i}" { inherit dep; }) null;
  in {
    tool = unfree "tool" { };
    named = check (mk "old-2.0" { } // { meta.license = "mine"; });
    dependent = unfree "dependent" { dep = unfree "driver" { }; };
    free = mk "free-1.0" { };
    broken = throw "broken-1.0 is marked as broken";
    odd = unfree "a b" { };
    many = chain [ 1 2 3 4 5 6 7 8 ];
    more = chain [ 1 2 3 4 5 6 7 8 9 ];
  }"#;

#[test]
fn the_caller_allows_unfree_packages_by_name() {
    let nar = archive(UNFREE);
    let source = source(&nar);
    let select = |attr| select_tool_allowing(&source, SYSTEM, attr, |_| true);
    let names = |attr| {
        let (_, unfree) = select(attr).unwrap();
        let names: Vec<_> = unfree.into_iter().map(|p| p.name).collect();
        names.join(" ")
    };
    let (tool, unfree) = select("tool").unwrap();
    assert_eq!(tool.record().selection.version, "1.0");
    assert_eq!(unfree[0].licenses, ["Business Source License 1.1", "eula"]);
    assert_eq!(names("tool"), "tool");
    assert_eq!(names("named"), "old");
    assert_eq!(names("dependent"), "dependent driver");
    assert_eq!(names("many"), "p1 p2 p3 p4 p5 p6 p7 p8");
    // The same package as for everybody, and no question about a free one.
    let free = select_tool_allowing(&source, SYSTEM, "free", |_| unreachable!()).unwrap();
    let plain = select_tool(&source, SYSTEM, "free").unwrap();
    assert_eq!(free.0.record(), plain.record());

    for (attr, reason) in [
        (
            "broken",
            "nixpkgs stops with an error: broken-1.0 is marked as broken",
        ),
        (
            "odd",
            "cannot select this nixpkgs package: an unfree package has an invalid name",
        ),
        (
            "more",
            "cannot select this nixpkgs package: it needs more than 8 unfree packages",
        ),
    ] {
        assert_eq!(select(attr).unwrap_err().to_string(), reason);
    }
}

#[test]
fn an_unfree_tool_is_replayed_by_allowing_the_same_names() {
    let nar = archive(UNFREE);
    let source = source(&nar);
    let (tool, unfree) = select_tool_allowing(&source, SYSTEM, "dependent", |_| true).unwrap();
    let lock = serde_json::to_string(&tool.record()).unwrap();
    let lock: ToolRecord = serde_json::from_str(&lock).unwrap();
    let names: Vec<_> = unfree.iter().map(|package| package.name.as_str()).collect();
    let replay = |names: &[&str]| {
        select_tool_allowing(&source, SYSTEM, "dependent", |package| {
            names.contains(&package.name.as_str())
        })
    };
    let (again, same) = replay(&names).unwrap();
    assert_eq!(again.record(), lock);
    assert_eq!(same, unfree);
    // A name that is missing is refused, and one that isn't needed changes nothing.
    assert!(matches!(replay(&names[..1]), Err(ToolError::Unfree(p)) if p.name == "driver"));
    let more = replay(&["driver", "dependent", "tool"]).unwrap();
    assert_eq!((more.0.record(), more.1), (lock.clone(), unfree));
    // The function without names stays strict.
    assert!(matches!(
        select_tool_locked(&source, SYSTEM, "dependent", &lock),
        Err(SelectError::Evaluation(_))
    ));
}

#[test]
fn an_unfree_package_that_nobody_allows_stays_refused() {
    let nar = archive(UNFREE);
    let source = source(&nar);
    let only_the_tool = |unfree: &Unfree| unfree.name == "dependent";
    let error = select_tool_allowing(&source, SYSTEM, "dependent", only_the_tool).unwrap_err();
    assert_eq!(
        error.to_string(),
        "driver is unfree (Business Source License 1.1, eula)"
    );
    // Without a caller that decides, nothing changed.
    let error = select_tool_explained(&source, SYSTEM, "tool").unwrap_err();
    assert_eq!(
        error.to_string(),
        "nixpkgs stops with an error: tool-1.0 has an unfree license"
    );
}

#[test]
fn a_package_without_a_version_has_the_one_in_its_name() {
    let module = r#"{ system, ... }:
      let mk = name: derivation { inherit name system; builder = "/never-run"; };
      in {
        named = mk "demo-tool-2.7.12";
        dated = mk "demo-unstable-2024-01-02";
        versioned = mk "demo-tool-2.7.12" // { version = "rolling"; };
        bare = mk "demo-tool";
        trailing = mk "demo-tool-";
        empty = mk "demo-tool-2.7.12" // { version = ""; };
        null = mk "demo-tool-2.7.12" // { version = null; };
        broken = mk "demo-tool-2.7.12" // { version = throw "no version"; };
      }"#;
    let nar = archive(module);
    let source = source(&nar);
    for (attr, version, program) in [
        ("named", "2.7.12", "demo-tool"),
        ("dated", "2024-01-02", "demo-unstable"),
        ("versioned", "rolling", "demo-tool"),
    ] {
        let lock = select_tool(&source, SYSTEM, attr).unwrap().record();
        assert_eq!(lock.selection.version, version);
        assert_eq!(lock.main_program, program);
        assert!(select_tool_locked(&source, SYSTEM, attr, &lock).is_ok());
        let named = select(&source, SYSTEM, attr, "out").unwrap();
        assert_eq!(named.record(), &lock.selection);
        let library = select_library(&source, SYSTEM, attr).unwrap();
        assert_eq!(library[0].record(), &lock.selection);
    }
    let missing = "it has no version, and its name does not contain one";
    let unusable = "its version is not a printable string";
    for (attr, reason) in [
        ("bare", missing),
        ("trailing", missing),
        // The package has its say, even if that is no version.
        ("empty", unusable),
        ("null", unusable),
    ] {
        let error = select_tool_explained(&source, SYSTEM, attr).unwrap_err();
        assert!(
            matches!(error, ToolError::Invalid(found) if found == reason),
            "{attr}: {error}"
        );
        let error = select_tool(&source, SYSTEM, attr).unwrap_err();
        if reason == missing {
            assert_eq!(
                error.to_string(),
                format!("cannot evaluate nixpkgs: invalid package: {missing}")
            );
            assert!(matches!(error, SelectError::Evaluation(_)));
        } else {
            assert!(matches!(error, SelectError::InvalidOutput));
        }
    }
    let error = select_tool_explained(&source, SYSTEM, "broken").unwrap_err();
    assert!(matches!(error, ToolError::Refused(_)), "{error}");
}

#[test]
fn a_wrong_name_gets_a_suggestion() {
    let module = r#"{ system, ... }:
      let tool = derivation { name = "a-1"; inherit system; builder = "/never-run"; };
      in { hello = tool; ripgrep = throw "not evaluated"; sets.numpy = tool; }"#;
    let nar = archive(module);
    let source = source(&nar);
    let suggestions = Suggestions::default();
    for (attr, expected) in [
        ("helllo", Some("did you mean hello?")),
        ("ripgerp", Some("did you mean ripgrep?")),
        // Only the part that is wrong.
        ("sets.nunpy", Some("did you mean numpy?")),
        ("unrelated", None),
    ] {
        let error = select_tool_suggesting(&source, SYSTEM, attr, &suggestions).unwrap_err();
        // The error is the one without suggestions.
        let plain = select_tool_explained(&source, SYSTEM, attr).unwrap_err();
        assert_eq!(error.to_string(), plain.to_string());
        let found = suggestions.find(&error.to_string());
        assert_eq!(found.map(|found| found.to_string()).as_deref(), expected);
    }
    // The same text as before, but for a set that has nothing like it.
    for (attr, expected) in [
        ("sets.helllo", None),
        (
            "helllo",
            Some(Suggestion::SimilarNames(vec!["hello".into()])),
        ),
        ("sets.helllo", None),
    ] {
        let error = select_tool_suggesting(&source, SYSTEM, attr, &suggestions).unwrap_err();
        assert_eq!(suggestions.find(&error.to_string()), expected, "{attr}");
    }
}

#[test]
fn the_error_says_which_condition_failed() {
    let module = r#"{ system, ... }:
      let
        mk = attrs: derivation ({ name = "a-1"; inherit system; builder = "/never-run"; } // attrs)
          // { version = "1"; };
        tool = mk {};
        other = mk { name = "b-1"; };
        split = mk { outputs = [ "out" "bin" ]; };
      in {
        inherit tool;
        text = "tool";
        plain = { type = "text"; };
        path = tool // { outPath = other.outPath; };
        drv = tool // { drvPath = "/nix/store/00000000000000000000000000000000-a-1.drv"; };
        swapped = tool // { drvPath = other.drvPath; };
        out = tool // { out = other.out; };
        hidden = split // { outputs = [ "out" ]; };
        invented = tool // { outputs = [ "out" "bin" ]; bin = tool.out // { outputName = "bin"; }; };
        system = mk { system = "other"; };
        relabeled = mk { system = "other"; } // { inherit system; };
        none = mk { outputs = [ "lib" ]; };
        version = tool // { version = null; };
        set = tool // { version = { major = "1"; }; };
        program = tool // { meta.mainProgram = null; };
        escape = tool // { meta.mainProgram = "../a"; };
        unfree = throw "Refusing to evaluate package 'a-1' because it has an unfree license\na) To allow it, set X";
        loop = let f = x: f x; in f 1;
      }"#;
    let nar = archive(module);
    let source = source(&nar);
    let explain = |attr: &str| select_tool_explained(&source, SYSTEM, attr).unwrap_err();
    assert!(select_tool_explained(&source, SYSTEM, "tool").is_ok());
    let outputs = "its outputs differ from those of its derivation";
    for (attr, reason) in [
        ("plain", "it is not a derivation"),
        ("path", "its outPath differs from that of its derivation"),
        ("drv", "its drvPath does not come from a derivation"),
        ("swapped", outputs),
        ("out", outputs),
        ("hidden", outputs),
        ("invented", outputs),
        ("system", "it is for another system"),
        ("relabeled", "it is for another system"),
        ("none", "its derivation does not have the requested output"),
        ("version", "its version is not a printable string"),
        ("program", "its main program is not a string"),
        ("escape", "its main program is not a plain file name"),
    ] {
        let error = explain(attr);
        assert!(
            matches!(error, ToolError::Invalid(found) if found == reason),
            "{attr}: {error}"
        );
        assert!(
            matches!(
                select_tool(&source, SYSTEM, attr),
                Err(SelectError::InvalidOutput)
            ),
            "{attr}"
        );
    }
    let error = explain("unfree");
    assert!(matches!(error, ToolError::Refused(_)));
    assert_eq!(
        error.to_string(),
        "nixpkgs stops with an error: \
         Refusing to evaluate package 'a-1' because it has an unfree license"
    );
    for attr in ["text", "set", "loop", "missing"] {
        let error = explain(attr);
        assert!(
            matches!(error, ToolError::Evaluation(_) | ToolError::Invalid(_)),
            "{attr}: {error}"
        );
    }
    for attr in ["unfree", "loop", "missing"] {
        assert!(matches!(
            select_tool(&source, SYSTEM, attr),
            Err(SelectError::Evaluation(_))
        ));
    }
    assert!(matches!(explain("a..b"), ToolError::InvalidRequest));
}

#[test]
fn a_null_in_place_of_the_package_means_that_nixpkgs_has_none() {
    let nar = archive(
        r#"{ system, ... }:
          let
            tool = derivation { name = "a-1"; inherit system; builder = "/never-run"; };
            for = wanted: if system == wanted then tool else null;
          in {
            linux = for "x86_64-linux";
            nested.linux = for "x86_64-linux";
            invalid = tool // { type = null; };
            uses = tool // { type = null.type; };
            version = tool // { version = null; };
            drv = tool // { drvPath = null; };
            no = false;
          }"#,
    );
    let source = source(&nar);
    let (linux, macos) = ("x86_64-linux", "aarch64-darwin");
    let lock = select_tool(&source, linux, "linux").unwrap().record();
    for attr in ["linux", "nested.linux"] {
        assert!(select_tool(&source, linux, attr).is_ok());
        let errors = [
            select_tool(&source, macos, attr).unwrap_err(),
            select_tool_locked(&source, macos, attr, &lock).unwrap_err(),
            select_tool_explained(&source, macos, attr)
                .unwrap_err()
                .into(),
            select_tool_suggesting(&source, macos, attr, &Suggestions::default())
                .unwrap_err()
                .into(),
            select_tool_allowing(&source, macos, attr, |_| true)
                .unwrap_err()
                .into(),
            select(&source, macos, attr, "out").unwrap_err(),
            select_library(&source, macos, attr).unwrap_err(),
        ];
        for error in errors {
            assert_eq!(
                error.to_string(),
                format!("cannot evaluate nixpkgs: nixpkgs has no package '{attr}' for {macos}")
            );
            assert!(is_no_package(&error));
        }
    }
    // A `null` anywhere else says nothing about the package, nor does one above it.
    for attr in ["invalid", "uses", "version", "drv", "no", "linux.out"] {
        let error = select_tool(&source, macos, attr).unwrap_err();
        assert!(!is_no_package(&error), "{attr}: {error}");
    }
}

fn is_no_package(error: &SelectError) -> bool {
    use jdix_nix_eval::Error::NoPackage;
    matches!(error, SelectError::Evaluation(cause) if matches!(cause.root(), NoPackage { .. }))
}

#[test]
fn replay_rechecks_the_source_output_and_program() {
    let nar = archive(MODULE);
    let snapshot = source(&nar);
    let tool = select_tool(&snapshot, SYSTEM, "nested.demo").unwrap();
    let lock: ToolRecord =
        serde_json::from_slice(&serde_json::to_vec(&tool.record()).unwrap()).unwrap();
    let replay = |source: &LargeSource<'_>, lock: &ToolRecord| {
        select_tool_locked(source, SYSTEM, "nested.demo", lock)
    };
    assert_eq!(replay(&snapshot, &lock).unwrap().record(), lock);
    let changed = archive(&format!("{MODULE}\n"));
    assert!(matches!(
        replay(&source(&changed), &lock),
        Err(SelectError::LockMismatch)
    ));
    let mut forged = lock.clone();
    forged.main_program = "different".into();
    assert!(matches!(
        replay(&snapshot, &forged),
        Err(SelectError::LockMismatch)
    ));
    forged = lock;
    forged.selection = select(&snapshot, SYSTEM, "nested.demo", "out")
        .unwrap()
        .record()
        .clone();
    assert!(matches!(
        replay(&snapshot, &forged),
        Err(SelectError::LockMismatch)
    ));
}

#[test]
fn checks_signed_contents_and_requires_an_executable_without_running_it() {
    let nar = archive(MODULE);
    let tool = select_tool(&source(&nar), SYSTEM, "nested.demo").unwrap();
    let object = &tool.output().record().store_path;
    let executable = directory_with_mode(&[("bin/demo", "inert fixture")], true);
    for (bytes, ok) in [
        (executable, true),
        (directory(&[("bin/demo", "data")]), false),
    ] {
        let parent = private_dir();
        let store = parent.path().join("store");
        let prefix = fresh_root(parent.path(), "tool");
        let (client, cache) = signed_cache(&[(object, bytes, &[])]);
        let fetch = |key: &str| Ok(&cache[key][..]);
        assert!(matches!(
            tool.install(&Client::default(), &store, &prefix, fetch),
            Err(InstallError::Cache(_))
        ));
        assert_eq!(prefix.read_dir().unwrap().count(), 0);
        let result = tool.install(&client, &store, &prefix, fetch);
        writable(&store);
        if ok {
            assert_eq!(result.unwrap().objects[0].source.store_path, *object);
        } else {
            assert!(
                matches!(result, Err(InstallError::Local(e)) if e.kind() == io::ErrorKind::InvalidInput)
            );
        }
    }
}

#[test]
fn a_missing_main_program_does_not_fail_the_install() {
    let nar = archive(MODULE);
    let source = source(&nar);
    let install_nar = |attr: &str, bytes: Vec<u8>| {
        let tool = select_tool(&source, SYSTEM, attr).unwrap();
        let object = &tool.output().record().store_path;
        let parent = private_dir();
        let store = parent.path().join("store");
        let prefix = fresh_root(parent.path(), "tool");
        let (client, cache) = signed_cache(&[(object, bytes, &[])]);
        let result = tool.install(&client, &store, &prefix, |key| Ok(&cache[key][..]));
        writable(&store);
        result.map(|report| report.objects.len())
    };
    let install = |attr: &str, files: &[(&str, &str)], executable| {
        install_nar(attr, directory_with_mode(files, executable))
    };
    // `single` only has its name, `alias` a pname, and the package declares the
    // program of `nested.demo`.
    for attr in ["single", "alias", "python3Packages.demo", "nested.demo"] {
        assert_eq!(install(attr, &[("bin/psql", "inert")], true).unwrap(), 1);
        for (files, executable) in [
            // No program at all, as in a library.
            (&[("lib/psql", "inert")][..], true),
            (&[("bin/psql", "data")], false),
            (&[("bin/.psql-wrapped", "inert")], true),
        ] {
            let error = install(attr, files, executable).unwrap_err();
            let instead = if attr == "python3Packages.demo" {
                "To use a Python module, add it to the dev shell of a flake with \
                 `python3.withPackages`"
            } else {
                "If it is a library, add it to the dev shell of a flake instead"
            };
            assert_eq!(
                error.to_string(),
                format!(
                    "cannot publish a private Nix closure: the package {attr} has no program to \
                     run, so it can't be installed as a tool. {instead}"
                )
            );
            assert!(matches!(error, InstallError::Local(e) if e.kind() == io::ErrorKind::NotFound));
        }
    }
    // A file of the guessed name has to be a program.
    let error = install("single", &[("bin/demo-tool", "data")], false).unwrap_err();
    assert!(
        error.to_string().contains("expected an executable"),
        "{error}"
    );
    // Also if there is another one.
    for (kind, reason) in [
        (["regular", "contents"], "expected an executable"),
        (["symlink", "target"], "cannot resolve tool program"),
    ] {
        let mut tokens = vec!["nix-archive-1", "(", "type", "directory"];
        tokens.extend(["entry", "(", "name", "bin", "node", "("]);
        tokens.extend(["type", "directory"]);
        tokens.extend(["entry", "(", "name", "demo-tool", "node", "("]);
        tokens.extend(["type", kind[0], kind[1], "missing", ")", ")"]);
        tokens.extend(["entry", "(", "name", "psql", "node", "("]);
        tokens.extend(["type", "regular", "executable", ""]);
        tokens.extend(["contents", "inert", ")", ")", ")", ")", ")"]);
        let bytes = nar_tokens(&tokens.iter().map(|s| s.as_bytes()).collect::<Vec<_>>());
        let error = install_nar("single", bytes).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
    // nixpkgs' `buildFHSEnv` links the folder to that of the user.
    let tokens = [
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "bin",
    ];
    let link = [
        "node", "(", "type", "symlink", "target", "/usr/bin", ")", ")", ")",
    ];
    let tokens: Vec<_> = tokens.iter().chain(&link).map(|s| s.as_bytes()).collect();
    for attr in ["single", "nested.demo"] {
        let error = install_nar(attr, nar_tokens(&tokens)).unwrap_err();
        assert!(error.to_string().contains("has no programs"), "{error}");
    }
}
