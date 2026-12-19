//! Development shell inputs relocated once into a durable private directory
//! and reused, so their paths stay valid on the host between commands.

use crate::BuildError::{self, Invalid};
use crate::derivation::STORE;
use crate::derivation::store::{StorePlan, bound_name, references, relocation_trees, remove_tree};
use mise_pkg_relocate::RelocatedObject;
use std::collections::BTreeMap;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Relocate the inputs durably into an empty directory, or verify an
/// earlier relocation there, reading every byte.
pub(super) fn reused_inputs(
    plan: &StorePlan,
    inputs: &Path,
) -> Result<Vec<RelocatedObject>, BuildError> {
    let trees = relocation_trees(plan.closure.values());
    if inputs.read_dir()?.next().is_some() {
        return Ok(mise_pkg_relocate::verify_relocated_trees(&trees, inputs)?.objects);
    }
    match mise_pkg_relocate::relocate_trees(&trees, inputs, inputs) {
        Ok(report) => Ok(report.objects),
        Err(err) => Err(rolled_back(inputs, err)),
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
