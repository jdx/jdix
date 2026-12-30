//! Development shell inputs relocated once into a durable private directory
//! and reused, so their paths stay valid on the host between commands.

use crate::BuildError::{self, Invalid};
use crate::derivation::STORE;
use crate::derivation::store::{StorePlan, bound_name, references, relocation_trees, remove_tree};
use jdix_relocate::{RelocatedObject, Report, SharedObjects};
use std::collections::BTreeMap;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Verify an existing relocation in `inputs` against `plan` without modifying
/// the directory.
pub(super) fn verify_reused_inputs(
    plan: &StorePlan,
    inputs: &Path,
) -> Result<Vec<RelocatedObject>, BuildError> {
    let trees = relocation_trees(plan.closure.values());
    let manifest = fingerprint(inputs);
    let check = manifest.as_deref().map_or(
        jdix_relocate::Check::Full,
        jdix_relocate::Check::Fingerprint,
    );
    let report = jdix_relocate::verify_relocated_trees_with(&trees, inputs, check)?;
    Ok(report.objects)
}

/// Relocate the inputs durably into an empty directory, or verify an
/// earlier relocation there: by its fingerprint when one is usable, else by
/// reading every byte.
pub(super) fn reused_inputs(
    plan: &StorePlan,
    inputs: &Path,
) -> Result<Vec<RelocatedObject>, BuildError> {
    if inputs.read_dir()?.next().is_some() {
        return verify_reused_inputs(plan, inputs);
    }
    let trees = relocation_trees(plan.closure.values());
    relocate_reusable(
        inputs,
        || jdix_relocate::relocate_trees(&trees, inputs, inputs),
        |report, manifest| jdix_relocate::record_fingerprint(inputs, report, manifest),
    )
}

/// As [reused_inputs], for the inputs that are not in `shared`, which the caller has
/// checked. There can be none.
pub(super) fn reused_inputs_beside(
    plan: &super::DevShellPlan,
    shared: &SharedObjects,
    inputs: &Path,
) -> Result<Vec<RelocatedObject>, BuildError> {
    let trees = plan.trees_beside(shared);
    let is_empty = inputs.read_dir()?.next().is_none();
    if trees.is_empty() {
        if is_empty {
            return Ok(Vec::new());
        }
        let extra = format!("unexpected files in {}", inputs.display());
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, extra).into());
    }
    if !is_empty {
        let manifest = fingerprint(inputs);
        let check = (manifest.as_deref()).map_or(
            jdix_relocate::Check::Full,
            jdix_relocate::Check::Fingerprint,
        );
        return Ok(shared.verify_trees_with(&trees, inputs, check)?.objects);
    }
    relocate_reusable(
        inputs,
        || shared.relocate_trees(&trees, inputs),
        |report, manifest| shared.record_trees(report, inputs, manifest),
    )
}

/// Fill the empty `inputs` with `relocate`, for later runs to verify, and `record` its
/// fingerprint.
fn relocate_reusable(
    inputs: &Path,
    relocate: impl FnOnce() -> std::io::Result<Report>,
    record: impl FnOnce(&Report, &Path) -> std::io::Result<()>,
) -> Result<Vec<RelocatedObject>, BuildError> {
    // Tidiness only: a fingerprint of an earlier relocation can never
    // vouch for this one, whose entries all have new inodes or change
    // times. So a manifest that cannot be removed, as in a parent
    // another user can write to, does not stop the relocation.
    forget_fingerprint(inputs);
    // A prefix no later run could verify, such as one the host labels, is
    // refused before anything is written, rather than after a first use.
    jdix_relocate::check_reusable_prefix(inputs)?;
    match relocate() {
        Ok(report) => {
            // Files the host labels as they are made, under a prefix it did
            // not label, would pass this run and fail every later one, so
            // they are refused now, while the directory can be emptied.
            if let Err(err) = jdix_relocate::check_reusable_tree(inputs) {
                return Err(rolled_back(inputs, err));
            }
            // Failing to costs only the next reuse a full check.
            if let Some(manifest) = fingerprint(inputs) {
                let _ = record(&report, &manifest);
            }
            Ok(report.objects)
        }
        Err(err) => Err(rolled_back(inputs, err)),
    }
}

/// Relocate the inputs durably into an empty directory, also if a later run could not
/// verify them there.
pub(super) fn relocated_inputs(
    plan: &StorePlan,
    inputs: &Path,
) -> Result<Vec<RelocatedObject>, BuildError> {
    if inputs.read_dir()?.next().is_some() {
        return Err(Invalid(format!("{} is not empty", inputs.display())));
    }
    // See [reused_inputs].
    forget_fingerprint(inputs);
    let trees = relocation_trees(plan.closure.values());
    match jdix_relocate::relocate_trees(&trees, inputs, inputs) {
        Ok(report) => Ok(report.objects),
        Err(err) => Err(rolled_back(inputs, err)),
    }
}

/// The reserved name of the fingerprint kept beside a prefix, which
/// [jdix_relocate::Check::Fingerprint] compares before reading every
/// byte. Never a staging name (`@`, `.mise-pkg-install-`), and reserved
/// against prefix names in the same way.
const FINGERPRINT: &str = ".mise-pkg-fingerprint-";

/// Where reuse keeps the fingerprint of `prefix`: beside it, as
/// `.mise-pkg-fingerprint-<name>`, in the caller's directory. A parent that
/// is not private to its owner leaves it unused, and every reuse reads every
/// byte. A prefix removed and made again at the same path has new inodes
/// and ctimes, so a manifest left behind never matches it, and could only
/// ever vouch for the same relocation of the same closure at that path.
fn fingerprint(prefix: &Path) -> Option<PathBuf> {
    let mut name = std::ffi::OsString::from(FINGERPRINT);
    name.push(prefix.file_name()?);
    Some(prefix.with_file_name(name))
}

/// Remove the fingerprint of `prefix`, which is being emptied or replaced,
/// if it can. A file at that name that is not a fingerprint is left alone.
fn forget_fingerprint(prefix: &Path) {
    if let Some(manifest) = fingerprint(prefix) {
        jdix_relocate::forget_fingerprint(&manifest);
    }
}

/// Empty `inputs` after a failed relocation into it. Report the relocation
/// error, and also any failure to empty the directory: what remains fails
/// the next run's verification until it is removed.
fn rolled_back(inputs: &Path, err: std::io::Error) -> BuildError {
    let empty = || -> std::io::Result<()> {
        for entry in inputs.read_dir()? {
            remove_tree(&entry?.path())?;
        }
        Ok(())
    };
    match empty() {
        Ok(()) => err.into(),
        Err(cleanup) => BuildError::Io(std::io::Error::new(
            cleanup.kind(),
            format!(
                "relocating development inputs failed ({err}), and {} could not be \
                 emptied again: {cleanup}",
                inputs.display()
            ),
        )),
    }
}

#[test]
fn a_failed_relocation_empties_the_inputs_or_says_it_could_not() {
    let tmp = tempfile::tempdir().unwrap();
    let inputs = tmp.path().join("inputs");
    let object = inputs.join("object");
    fs::create_dir_all(&object).unwrap();
    fs::write(object.join("file"), b"sealed").unwrap();
    for path in [object.join("file"), object.clone()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let failed = || std::io::Error::other("relocation failed");
    let error = rolled_back(&inputs, failed());
    assert_eq!(error.to_string(), BuildError::from(failed()).to_string());
    assert_eq!(inputs.read_dir().unwrap().count(), 0);
    // A directory that cannot be listed keeps both errors.
    let file = tmp.path().join("file");
    fs::write(&file, b"").unwrap();
    let message = rolled_back(&file, failed()).to_string();
    assert!(message.contains("relocation failed"), "{message}");
    assert!(message.contains("could not be emptied again"), "{message}");
}

// The shell environment can also contain plain text mentioning the store
// directory. Replace only complete references, once, in the original value.
// Like Nix, and like Linux dev shells, leave a store path outside the
// closure as it is: without string context it is text, and the sandbox
// hides the host's store.
pub(super) fn environment_value(
    value: &str,
    names: &BTreeMap<&str, &str>,
) -> Result<String, BuildError> {
    let mut result = String::with_capacity(value.len());
    let mut copied = 0;
    // Bind references as planning checked them, so text right after a
    // store path stays text.
    for (start, name) in references(value)? {
        let Some(bound) = bound_name(name, |name| names.contains_key(name)) else {
            continue;
        };
        // Relocated aliases are chosen per width, so an alias followed by
        // that text could spell another selected object's path. The text
        // then means something other than in the store: refuse it. Default
        // macOS volumes ignore case, and store names are ASCII, so compare
        // ignoring ASCII case; that only refuses more on other volumes.
        let relocated = names[bound];
        let text = &name[bound.len()..];
        let spelled = format!("{relocated}{text}");
        if !text.is_empty()
            && names
                .values()
                .any(|path| path.eq_ignore_ascii_case(&spelled))
        {
            return Err(Invalid(format!(
                "{STORE}{name} would name another relocated object"
            )));
        }
        result.push_str(&value[copied..start]);
        result.push_str(relocated);
        copied = start + STORE.len() + bound.len();
    }
    result.push_str(&value[copied..]);
    Ok(result)
}

/// `hook` with each path of an input in its relocated place, as the variables and
/// functions of the shell have them, and every other byte as it is. A hook that
/// [environment_value] refuses stays as it is: it may never run, and should not keep the
/// shell from opening.
pub(super) fn relocated_hook(hook: &str, names: &BTreeMap<&str, &str>) -> String {
    environment_value(hook, names).unwrap_or_else(|_| hook.to_owned())
}

#[test]
fn a_hook_changes_only_the_paths_of_inputs() {
    let tool = format!("{STORE}{}-tool", "b".repeat(32));
    let source = format!("{STORE}{}-source", "c".repeat(32));
    // Such as another output of a package, of which the shell has none.
    let outside = format!("{STORE}{}-tool-man", "d".repeat(32));
    let hook = |tool: &str, source: &str| {
        format!(
            "# {tool}.\n\tcat '{source}/my notes' \"{tool}\"/share\\ x\r\n\
             export PATH={tool}/bin:$PATH:{source}:{outside}/bin MANPATH=\"{tool}:{outside}\"\n\
             if [[ $1 == {tool}* ]]; then echo `{tool}/bin/tool`; fi # /nix/store/ é\n\n"
        )
    };
    let names = BTreeMap::from([
        (&tool[STORE.len()..], "/private/tool"),
        (&source[STORE.len()..], "/private/source"),
    ]);
    assert_eq!(
        relocated_hook(&hook(&tool, &source), &names),
        hook("/private/tool", "/private/source")
    );
    // Text that would name another object after the change: none of it is changed.
    let names = BTreeMap::from([
        (&tool[STORE.len()..], "/private/AB"),
        (&source[STORE.len()..], "/private/ABX"),
    ]);
    let refused = format!("cat {source}; cat {tool}X");
    assert!(environment_value(&refused, &names).is_err());
    assert_eq!(relocated_hook(&refused, &names), refused);
}

#[test]
fn rewrites_only_complete_selected_references() {
    let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
    let names = BTreeMap::from([(name, "/private/tool")]);
    let value = format!("/nix/store/:/nix/store/x:/nix/store{STORE}{name}/bin:{STORE}{name}");
    assert_eq!(
        environment_value(&value, &names).unwrap(),
        "/nix/store/:/nix/store/x:/nix/store/private/tool/bin:/private/tool"
    );
    // Text right after a bound path stays, as in `Build with ${ghc}.`.
    assert_eq!(
        environment_value(&format!("{STORE}{name}. {STORE}{name}-other"), &names).unwrap(),
        "/private/tool. /private/tool-other"
    );
    let other = "cccccccccccccccccccccccccccccccc-tool";
    // A path outside the closure is text.
    let outside = format!("{STORE}{other}/bin:{STORE}{name}");
    assert_eq!(
        environment_value(&outside, &names).unwrap(),
        format!("{STORE}{other}/bin:/private/tool")
    );
    // Text that would turn one alias into another selected one is refused.
    let names = BTreeMap::from([(name, "/private/AB"), (other, "/private/ABX")]);
    assert!(environment_value(&format!("{STORE}{name}X"), &names).is_err());
    assert!(environment_value(&format!("{STORE}{name}x"), &names).is_err());
    assert_eq!(
        environment_value(&format!("{STORE}{name}Y"), &names).unwrap(),
        "/private/ABY"
    );
}

/// A reference graph keeps the hash of the store object, not of the copy.
#[test]
fn a_reference_graph_names_the_copy_and_keeps_the_store_objects_hash() {
    let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
    let names = BTreeMap::from([(name, "/private/tool")]);
    let graph = |path: &str| {
        let hash = format!("sha256:{}", "b".repeat(52));
        serde_json::json!({"graph": [{
            "closureSize": 120, "narHash": hash, "narSize": 120,
            "path": path, "references": [path], "valid": true,
        }]})
        .to_string()
    };
    assert_eq!(
        environment_value(&graph(&format!("{STORE}{name}")), &names).unwrap(),
        graph("/private/tool")
    );
}
