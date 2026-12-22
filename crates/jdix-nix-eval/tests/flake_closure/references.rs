//! The context of text read from an imported output. Store paths and
//! expected contexts were observed with Nix 2.36.
use super::nar::{entry, file, link, tokens};
use super::{Error, LargeSource, SYSTEM, archive, json, lock};
use jdix_nix_eval::Output;
use jdix_nix_eval::verified::{
    Attribute, AttributeRequest, EvaluationStep, FlakeClosure, ImportRequest, ImportedOutput,
    Installable, SourceOptions, evaluate_attribute, plan_installable_at,
};
use serde_json::Value;
use std::collections::BTreeMap;

const BUSYBOX: &str = "/nix/store/n8dj8jab4w99bi3yh19mg8xzdgqgvw1f-busybox-1.37.0/bin/busybox";
const DEP: &str = "/nix/store/4ziy7flad8ykpi4gdf84ariarl9lp4hq-rf-mention-adjacent-dep";
const DEP2: &str = "/nix/store/jbpa71ri5bvh07kf2321lry9xcn6kq3w-rf-mention-adjacent-dep2";

fn flake(expression: &str) -> String {
    r#"{
      outputs = { self }: let
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = "/never-run";
          outputs = [ "out" "dev" ];
        };
        user = v: derivation {
          name = "rf-use-derivation-user";
          system = "x86_64-linux";
          builder = "BUSYBOX";
          args = [ ];
          inherit v;
        };
        # The text and its context, as the observed cases report them.
        s = p: let value = builtins.readFile p; in {
          inherit value;
          context = builtins.getContext value;
        };
      in {
        packages.x86_64-linux.default = EXPR;
        probe = EXPR;
      };
    }"#
    .replace("BUSYBOX", BUSYBOX)
    .replace("EXPR", expression)
}

fn with_root<T>(expression: &str, f: impl FnOnce(&str, &LargeSource<'_>) -> T) -> T {
    let lock = lock(json!({}), json!({}));
    let root = archive(&[("flake.nix", &flake(expression)), ("flake.lock", &lock)]);
    f(&lock, &LargeSource::verify(&root.nar, &root.hash).unwrap())
}

fn step(expression: &str, imports: &[ImportedOutput<'_>]) -> Result<EvaluationStep, Error> {
    let options = SourceOptions {
        imports,
        ..Default::default()
    };
    with_root(expression, |lock, root| {
        let inputs = BTreeMap::new();
        plan_installable_at(
            lock,
            root,
            "",
            &inputs,
            SYSTEM,
            Installable::Package(""),
            options,
        )
    })
}

fn producer() -> FlakeClosure {
    let Ok(EvaluationStep::NeedsOutput { producer, .. }) = step("import generated", &[]) else {
        panic!("expected an import")
    };
    producer
}

/// The value of `expression` as JSON, with `imports` available.
fn probe(expression: &str, imports: &[ImportedOutput<'_>]) -> Result<Value, Error> {
    let options = SourceOptions {
        imports,
        ..Default::default()
    };
    let mut request = AttributeRequest::new(Attribute::Fragment(".probe"));
    request.output = Output::Json;
    let found = with_root(expression, |lock, root| {
        evaluate_attribute(lock, root, "", &BTreeMap::new(), SYSTEM, request, options)
    })?;
    let text = found.value.to_json().unwrap();
    Ok(serde_json::from_str(&text).unwrap())
}

/// Evaluate with `generated` holding `nar` and referencing `references`.
fn read_nar(expression: &str, nar: &[u8], references: &[&str]) -> Result<Value, Error> {
    let producer = producer();
    let source = LargeSource::verify(nar, &super::nar_hash(nar)).unwrap();
    let output =
        ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &source)?
            .with_references(references)?;
    probe(expression, &[output])
}

fn read(expression: &str, files: &[(&str, &str)], references: &[&str]) -> Result<Value, Error> {
    read_nar(expression, &archive(files).nar, references)
}

fn context(paths: &[&str]) -> Value {
    paths
        .iter()
        .map(|path| ((*path).to_owned(), json!({ "path": true })))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn hash(path: &str) -> &str {
    &path["/nix/store/".len()..][..32]
}

#[test]
fn the_context_is_the_references_that_the_file_mentions() {
    let dep = "/nix/store/9n9p6nkn7mq3rmc7fykkv6n9751a1m7c-rf-ref-unmentioned-dep";
    let dep2 = "/nix/store/91klqjzg195my5ymlkvxbdpm2dciv3y0-rf-ref-unmentioned-dep2";
    let mid = "/nix/store/rvi7xw7jgw8db1nyd9bs5qwrc3dwvcr3-rf-mid";
    let leaf = "/nix/store/ia2bvbgjxx5jgyhmdgq8hayby9kjca10-rf-leaf";
    let drv = "/nix/store/vvgfw95s6jhip6926g5ja3k11gfp0mg5-rf-ref-drv-path-dep.drv";
    let unknown = "/nix/store/00000000000000000000000000000000-rf-nope";
    let both = format!("{dep} {dep2}\n");
    let indirect = format!("{mid} {leaf}\n");
    let cases: [(&[&str], &str, &[&str]); 11] = [
        // One file of an output with two references.
        (&[dep, dep2], dep, &[dep]),
        (&[dep, dep2], dep2, &[dep2]),
        (&[dep, dep2], "none\n", &[]),
        (&[dep, dep2], &both, &[dep2, dep]),
        // Paths that are not references, valid or not.
        (&[], dep, &[]),
        (&[], unknown, &[]),
        (&[dep], unknown, &[]),
        // `leaf` is a reference of `mid`. It counts only if it is a direct
        // reference as well.
        (&[mid, leaf], &indirect, &[leaf, mid]),
        (&[mid], &indirect, &[mid]),
        (&[mid], mid, &[mid]),
        // A recipe is a constant element too.
        (&[drv], drv, &[drv]),
    ];
    for (references, text, expected) in cases {
        assert_eq!(
            read(r#"s "${generated}/f""#, &[("f", text)], references).unwrap(),
            json!({ "value": text, "context": context(expected) }),
            "{references:?}: {text}"
        );
    }
}

#[test]
fn the_output_itself_and_its_siblings_count_only_when_mentioned() {
    let producer = producer();
    let out = producer.outputs()["out"].as_str();
    let dev = producer.outputs()["dev"].as_str();
    let files = [("self", out), ("sibling", dev), ("none", "b\n")];
    for (name, expected) in [
        ("self", vec![out]),
        ("sibling", vec![dev]),
        ("none", vec![]),
    ] {
        let found = read(
            &format!(r#"s "${{generated}}/{name}""#),
            &files,
            &[out, dev],
        )
        .unwrap();
        assert_eq!(found["context"], context(&expected), "{name}");
    }
    // Without a self-reference on record, a mention adds nothing, although
    // the output is in the context of the argument.
    let found = read(r#"s "${generated}/self""#, &files, &[dev]).unwrap();
    assert_eq!(found["context"], context(&[]));
}

#[test]
fn a_mention_is_the_exact_hash_anywhere_in_the_file() {
    let (h, h2) = (hash(DEP), hash(DEP2));
    let base = &DEP["/nix/store/".len()..];
    let flip = |c: &str| if c == "0" { "1" } else { "0" };
    let mentions = [
        format!("x {DEP} y"),
        format!("{DEP}/bin/foo"),
        format!("x {base} y"),
        format!("x {h} y"),
        h.to_owned(),
        format!("abc123{h}xyz789"),
        format!("0000000000000000000000000000000000{h}0000"),
        format!("{DEP} tail"),
        format!("head {DEP}"),
        format!("head {h}"),
        format!("{DEP} {DEP}"),
        format!("/nix/store/{h}-something-else"),
        format!("/gnu/store/{base}"),
        format!("\u{e9}{h}\u{e9}"),
    ];
    let others = [
        format!("x {} y", h.to_uppercase()),
        format!("{}{}", flip(&h[..1]), &h[1..]),
        format!("{}{}", &h[..31], flip(&h[31..])),
        format!("{}e{}", &h[..16], &h[17..]),
        format!("{}-rf", &h[..31]),
        format!("{}\n{}", &h[..16], &h[16..]),
        "nothing here".to_owned(),
        h.chars().rev().collect(),
        String::new(),
    ];
    let neighbours = [
        (format!("{h}{h2}"), vec![DEP, DEP2]),
        (format!("{h2}{h}"), vec![DEP, DEP2]),
        (format!("{}{h2}", &h[..31]), vec![DEP2]),
    ];
    let positions = [65504, 65505, 65520, 65535, 65536, 131_056]
        .map(|offset| (format!("{}{h}tail", ".".repeat(offset)), vec![DEP]));
    let cases = mentions
        .into_iter()
        .map(|text| (text, vec![DEP]))
        .chain(others.into_iter().map(|text| (text, vec![])))
        .chain(neighbours)
        .chain(positions);
    for (text, expected) in cases {
        assert_eq!(
            read(r#"s "${generated}/f""#, &[("f", &text)], &[DEP2, DEP]).unwrap(),
            json!({ "value": text, "context": context(&expected) }),
            "{}",
            &text[text.len().saturating_sub(100)..]
        );
    }
}

#[test]
fn references_belong_to_the_whole_output_however_its_file_is_reached() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    entry(&mut nar, "a", b"directory");
    file(&mut nar, "f", DEP.as_bytes());
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "broken", b"missing");
    link(&mut nar, "d", b"a");
    file(
        &mut nar,
        "default.nix",
        b"{ path = ./a/f; text = builtins.readFile ./a/f; }",
    );
    link(&mut nar, "l", b"a/f");
    link(&mut nar, "outside", format!("{DEP2}/f").as_bytes());
    tokens(&mut nar, &[b")"]);
    let text = json!({ "value": DEP, "context": context(&[DEP]) });
    for argument in [
        r#""${generated}/a/f""#,
        r#"(generated + "/a/f")"#,
        r#"{ outPath = "${generated}/a/f"; }"#,
        r#""${generated}/l""#,
        r#""${generated}/d/f""#,
        // Without the context of the output, or as a path value.
        "(import generated).path",
        r#"(let p = "${generated}/a/f"; in
            builtins.seq (builtins.readFile p) (builtins.unsafeDiscardStringContext p))"#,
    ] {
        let found = read_nar(&format!("s {argument}"), &nar, &[DEP, DEP2]);
        assert_eq!(found.as_ref(), Ok(&text), "{argument}");
    }
    // Also when the imported code itself reads the file.
    let found = read_nar(
        "builtins.getContext (import generated).text",
        &nar,
        &[DEP, DEP2],
    );
    assert_eq!(found, Ok(context(&[DEP])));
    // The file behind this link has the references of another object, which
    // the evaluation does not know. It must fail rather than use these.
    for name in ["outside", "broken"] {
        let error = read_nar(&format!(r#"s "${{generated}}/{name}""#), &nar, &[DEP, DEP2]);
        assert!(
            matches!(
                error.as_ref().map_err(Error::root),
                Err(Error::InvalidSourcePath | Error::MissingSource(_))
            ),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn an_output_can_be_one_file_and_its_copied_paths_have_no_references() {
    let mut nar = Vec::new();
    tokens(
        &mut nar,
        &[
            b"nix-archive-1",
            b"(",
            b"type",
            b"regular",
            b"contents",
            DEP.as_bytes(),
            b")",
        ],
    );
    // Only an output can be a single file, never a pinned source archive.
    let dir = std::env::temp_dir().join(format!("jdix-references-{}", std::process::id()));
    std::fs::write(&dir, DEP).unwrap();
    let snapshot = jdix_store::source::SourceSnapshot::capture_output(&dir);
    std::fs::remove_file(&dir).unwrap();
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.nar(), nar);
    let producer = producer();
    let source = snapshot.index().unwrap();
    let output =
        ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &source)
            .unwrap()
            .with_references([DEP])
            .unwrap();
    assert_eq!(
        probe("s generated", &[output]).unwrap(),
        json!({ "value": DEP, "context": context(&[DEP]) })
    );
    // Copying a path value makes a new object without references.
    let files = [("default.nix", "\"${./sub}/f\""), ("sub/f", DEP)];
    let found = read("s (import generated)", &files, &[DEP]).unwrap();
    assert_eq!(found, json!({ "value": DEP, "context": {} }));
}

#[test]
fn a_derivation_using_the_text_has_the_mentioned_references_as_sources() {
    let dep = "/nix/store/g8bib78qnd7ij1rxd9kf7a3pi8a2qlz0-rf-use-derivation-dep";
    let producer = producer();
    let files = archive(&[("f", &format!("{dep} unrelated\n")), ("none", "x")]);
    let source = LargeSource::verify(&files.nar, &files.hash).unwrap();
    // The same checked identity serves every evaluation attempt.
    let request = ImportRequest::new(&producer, &producer.outputs()["out"])
        .unwrap()
        .with_references([dep, DEP])
        .unwrap();
    let plan = |expression: &str| {
        let output = request.bind_trusted(&source);
        let Ok(EvaluationStep::Resolved(found)) = step(expression, &[output]) else {
            panic!("{expression}")
        };
        found.closure
    };
    let found = plan(r#"user (builtins.readFile "${generated}/f")"#);
    assert_eq!(
        found.drv_path,
        "/nix/store/1s9bxp7w5lgjl5hnnyp7xr36mfirvzcc-rf-use-derivation-user.drv"
    );
    assert_eq!(
        found.derivations[&found.drv_path].json["inputs"],
        json!({ "drvs": {}, "srcs": [&dep["/nix/store/".len()..]] })
    );
    assert_eq!(found.sources, [dep.to_owned()].into());
    assert!(!found.derivations.contains_key(&producer.drv_path));
    for expression in [
        r#"user (builtins.readFile "${generated}/none")"#,
        r#"user (builtins.unsafeDiscardStringContext (builtins.readFile "${generated}/f"))"#,
        r#"user (builtins.head (builtins.split " " (builtins.readFile "${generated}/f")))"#,
    ] {
        let found = plan(expression);
        assert_eq!(
            found.derivations[&found.drv_path].json["inputs"],
            json!({ "drvs": {}, "srcs": [] }),
            "{expression}"
        );
    }
}

#[test]
fn string_operations_treat_the_text_like_any_other_with_a_context() {
    let json = format!("[\"{DEP}\"]");
    let files = [("f", DEP), ("j", json.as_str()), ("plain", "[1]")];
    let read = |expression: &str| read(expression, &files, &[DEP]);
    for expression in [
        r#""${r} x""#,
        "builtins.substring 0 0 r",
        "builtins.toJSON r",
        "builtins.baseNameOf r",
    ] {
        let found = read(&format!(
            r#"let r = builtins.readFile "${{generated}}/f"; in builtins.getContext ({expression})"#
        ));
        assert_eq!(found, Ok(context(&[DEP])), "{expression}");
    }
    let parse = |name| {
        read(&format!(
            r#"builtins.fromJSON (builtins.readFile "${{generated}}/{name}")"#
        ))
    };
    assert!(matches!(parse("j").unwrap_err().root(), Error::Type(_)));
    assert_eq!(parse("plain"), Ok(json!([1])));
}

#[test]
fn other_reads_of_the_output_have_no_context() {
    let module = format!("\"{DEP}\"");
    let files = [("default.nix", module.as_str()), ("f", DEP)];
    let found = read(
        r#"{
          import = builtins.hasContext (import generated);
          names = map builtins.hasContext (builtins.attrNames (builtins.readDir generated));
          types = map builtins.hasContext (builtins.attrValues (builtins.readDir generated));
          exists = builtins.pathExists "${generated}/f";
          hash = builtins.hasContext (builtins.hashFile "sha256" "${generated}/f");
        }"#,
        &files,
        &[DEP],
    );
    assert_eq!(
        found,
        Ok(json!({
            "import": false,
            "names": [false, false],
            "types": [false, false],
            "exists": true,
            "hash": false,
        }))
    );
}

#[test]
fn malformed_references_are_rejected() {
    let producer = producer();
    let path = &producer.outputs()["out"];
    let files = archive(&[("f", DEP)]);
    let source = LargeSource::verify(&files.nar, &files.hash).unwrap();
    let long = format!("{DEP}{}", "x".repeat(211));
    for reference in [
        "",
        "/nix/store",
        "/nix/store/",
        &DEP["/nix/store/".len()..],
        &DEP[1..],
        &format!("{DEP}/f"),
        &format!("{DEP}/"),
        &format!("{DEP}\n"),
        &format!("{DEP}\0"),
        &format!(" {DEP}"),
        &format!("/gnu/store/{}", &DEP["/nix/store/".len()..]),
        &format!("/nix/store/./{}", &DEP["/nix/store/".len()..]),
        &format!("/nix/store/{}", hash(DEP)),
        &format!("/nix/store/{}-", hash(DEP)),
        &format!("/nix/store/{}-..", hash(DEP)),
        &format!("/nix/store/{}-dep", &hash(DEP)[1..]),
        &format!("/nix/store/0{}-dep", hash(DEP)),
        &format!("/nix/store/{}-dep", hash(DEP).to_uppercase()),
        &format!("/nix/store/e{}-dep", &hash(DEP)[1..]),
        &long,
    ] {
        // One bad entry among good ones is enough.
        let output = ImportedOutput::from_trusted_output(&producer, path, &source)
            .unwrap()
            .with_references([DEP2, reference]);
        assert!(
            matches!(output, Err(Error::InvalidPackage(_))),
            "{reference:?}"
        );
        let request = ImportRequest::new(&producer, path)
            .unwrap()
            .with_references([reference]);
        assert!(
            matches!(request, Err(Error::InvalidPackage(_))),
            "{reference:?}"
        );
    }
}

#[test]
fn text_with_store_paths_needs_the_references_of_its_output() {
    let producer = producer();
    let path = &producer.outputs()["out"];
    let scrubbed = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-dep";
    let files = archive(&[("f", DEP), ("plain", "x"), ("scrubbed", scrubbed)]);
    let source = LargeSource::verify(&files.nar, &files.hash).unwrap();
    let bind = || ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
    let read = |name: &str, output| probe(&format!(r#"s "${{generated}}/{name}""#), &[output]);
    let error = read("f", bind()).unwrap_err();
    assert!(matches!(error.root(), Error::Unsupported(_)), "{error}");
    for name in ["plain", "scrubbed"] {
        assert_eq!(read(name, bind()).unwrap()["context"], json!({}), "{name}");
    }
    let none = bind().with_references::<&str>([]).unwrap();
    assert_eq!(read("f", none).unwrap()["context"], json!({}));
}

#[test]
fn many_files_of_an_output_with_many_references_fit_the_standard_budget() {
    let references: Vec<_> = (0..2000)
        .map(|i| format!("/nix/store/{i:032}-dep-{i}"))
        .collect();
    let references: Vec<_> = references.iter().map(String::as_str).collect();
    let names: Vec<_> = (0..1000).map(|i| format!("f{i:04}")).collect();
    let files: Vec<_> = names
        .iter()
        .map(String::as_str)
        .zip(references.iter().copied())
        .collect();
    let found = read(
        r#"builtins.length (builtins.attrNames (builtins.getContext (builtins.concatStringsSep ""
          (map (name: builtins.readFile "${generated}/${name}")
            (builtins.attrNames (builtins.readDir generated))))))"#,
        &files,
        &references,
    );
    assert_eq!(found, Ok(json!(1000)));
}
