//! What a plan says about dependencies that can't be relocated.
use super::*;

/// [closure] with the tool in `variable` and nowhere else.
fn with_tool(variable: &str, value: Value) -> FlakeClosure {
    let mut closure = closure();
    let root = closure.derivations.get_mut(ROOT_DRV).unwrap();
    let env = root.json["env"].as_object_mut().unwrap();
    env.remove("tool");
    env.insert(variable.into(), value);
    closure
}

/// The tool refers to the shell where nobody can change that.
fn cache(wanted: &[&str]) -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    populate(&mut cache, b"", wanted);
    let bytes = [b"\x01\x00\xff", BUSYBOX.as_bytes(), b"\x00\xff"].concat();
    let tool = Node::Dir(vec![("rom", Node::File(bytes, false))]);
    cache.add(TOOL, tool, &[BUSYBOX]);
    cache
}

fn found(closure: &FlakeClosure, cache: &FakeCache) -> Vec<String> {
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(closure, cache).unwrap();
    let known = tempfile::tempdir().unwrap();
    let known = known.path().join("known");
    let look = || {
        plan.unrelocatable_inputs(closure, &dirs.prefix, &known)
            .unwrap()
    };
    let found = look();
    assert_eq!(fs::read_dir(&dirs.prefix).unwrap().count(), 0);
    // A result is kept if there was something to read. A damaged one is found again.
    assert!(known.exists() || found.is_empty());
    if known.exists() {
        let text = fs::read_to_string(&known).unwrap();
        fs::write(&known, text.replace("unsupported", "kept unsupported")).unwrap();
        let kept = look();
        assert_eq!(
            kept.keys().collect::<Vec<_>>(),
            found.keys().collect::<Vec<_>>()
        );
        assert!(kept.values().all(|reason| reason.contains("kept")));
        for damaged in ["", "{}", "[[1]]"] {
            fs::write(&known, damaged).unwrap();
            assert_eq!(look(), found);
            assert_eq!(fs::read_to_string(&known).unwrap(), text);
        }
    }
    for reason in found.values() {
        assert!(reason.contains("unsupported binary format"), "{reason}");
    }
    found.into_keys().collect()
}

#[test]
fn only_what_the_result_probably_refers_to_is_looked_at() {
    for (variable, value, reported) in [
        ("buildInputs", json!(format!("{TOOL} {STDENV}")), true),
        ("postInstall", json!(format!("ln -s {TOOL} $out")), true),
        ("nativeBuildInputs", json!(TOOL), false),
        ("disallowedReferences", json!(TOOL), false),
    ] {
        let closure = with_tool(variable, value);
        let expected: &[&str] = if reported { &[TOOL] } else { &[] };
        assert_eq!(found(&closure, &cache(&[])), expected, "{variable}");
    }
    // Nothing is built, so the relocation says it right away.
    let closure = with_tool("buildInputs", json!(TOOL));
    assert!(found(&closure, &cache(&[OUT])).is_empty());
}
