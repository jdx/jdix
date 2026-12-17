use super::{input, jq, private, relocate};
use std::fs;

#[test]
fn completed_trees_match_the_ordered_report_before_publication() {
    let objects = jq();
    let source = private();
    let output = private();
    for (i, object) in objects.iter().enumerate() {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        for j in 0..3 {
            fs::write(root.join(j.to_string()), format!("{i}-{j}")).unwrap();
        }
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    report.verify_at(prefix).unwrap();
    assert_eq!(report.objects.len(), objects.len());
    for (i, relocated) in report.objects.iter().enumerate() {
        assert_eq!(relocated.source, objects[i]);
        for j in 0..3 {
            let file = relocated.path.join(j.to_string());
            assert_eq!(fs::read_to_string(file).unwrap(), format!("{i}-{j}"));
        }
    }
    let last = report.objects.last().unwrap().path.join("2");
    fs::write(last, "bad").unwrap();
    assert!(report.verify_at(prefix).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn scratch_never_reuses_an_existing_tree() {
    use crate::{relocate_scratch, relocate_trees};
    use std::os::unix::fs::PermissionsExt;

    let object = jq().remove(0);
    let source = private();
    let file = source.path().join("tool");
    fs::write(&file, format!("{}/bin/tool", object.store_path)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let trees = [(object, source.path().to_path_buf())];
    let output = private();
    let prefix = output.path();

    let installed = relocate_trees(&trees, prefix, prefix).unwrap();
    let dir = &installed.objects[0].path;
    let tool = dir.join("tool");
    let expected = fs::read(&tool).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    fs::write(&tool, "edited").unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    assert_eq!(fs::read(&tool).unwrap(), b"edited");

    fs::remove_dir_all(dir).unwrap();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(relocate_scratch(&trees, prefix).unwrap(), installed.objects);
    assert_eq!(fs::read(&tool).unwrap(), expected);
    installed.verify_at(prefix).unwrap();
}
