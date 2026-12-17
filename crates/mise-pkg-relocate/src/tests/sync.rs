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
