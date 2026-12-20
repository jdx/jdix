use super::{Error, MODULE, plan};

fn manifest(s: &str) -> Vec<u8> {
    let mut data = s.as_bytes().to_vec();
    data.resize(data.len().max(MODULE + 1), b' ');
    data
}

const FIRST: &str = "(builtins.fromJSON (builtins.readFile ./a)).entries.x.name";

#[test]
fn large_tables_validate_every_record_before_lookup() {
    let text = manifest(r#"{"unused":{},"entries":{"x":{"name":"first"},"x":{"name":"last"}}}"#);
    assert_eq!(plan(FIRST, &[("a", &text)]), Ok("last".into()));
    for invalid in [
        r#"{"key":"\u0000"}"#,
        r#"{"n":18446744073709551615}"#,
        r#"{"x":1e999}"#,
        r#"{"$serde_json::private::Number":"3"}"#,
        r#"{"x":}"#,
    ] {
        let data = manifest(&format!(
            r#"{{"entries":{{"x":{invalid},"x":{{"name":"ok"}}}}}}"#
        ));
        assert!(plan(FIRST, &[("a", &data)]).is_err(), "{invalid}");
    }
}

#[test]
fn only_one_verified_document_can_use_the_manifest_allowance() {
    let data = manifest(r#"{"entries":{"x":{"name":"a"}}}"#);
    let other = manifest(r#"{"entries":{"x":{"name":"b"}}}"#);
    let files = [("a", data.as_slice()), ("b", other.as_slice())];
    assert_eq!(plan(&format!("{FIRST} + {FIRST}"), &files), Ok("aa".into()));
    assert_eq!(
        plan(
            &format!("{FIRST} + {}", FIRST.replace("./a", "./b")),
            &files
        )
        .unwrap_err()
        .root(),
        &Error::Limit
    );
    assert_eq!(
        plan(
            r#"(builtins.fromJSON ((builtins.readFile ./a) + " ")).entries.x.name"#,
            &files
        )
        .unwrap_err()
        .root(),
        &Error::Limit
    );
}

#[test]
fn manifest_indices_and_forced_records_are_bounded() {
    let body = "a".repeat(8100);
    let row = format!(r#"{{"name":"{body}"}}"#);
    let entries = (0..160)
        .map(|i| format!(r#""r{i}":{row}"#))
        .collect::<Vec<_>>()
        .join(",");
    let data = manifest(&format!(
        r#"{{"entries":{{"x":{{"name":"ok"}},{entries}}}}}"#
    ));
    let files = [("a", data.as_slice())];
    assert_eq!(plan(FIRST, &files), Ok("ok".into()));
    assert_eq!(
        plan(
            r#"let r = builtins.fromJSON (builtins.readFile ./a); in builtins.deepSeq r "bad""#,
            &files
        )
        .unwrap_err()
        .root(),
        &Error::Limit
    );

    let entries = r#""r":{},"#.repeat(40_960);
    let data = manifest(&format!(
        r#"{{"entries":{{{entries}"x":{{"name":"ok"}}}}}}"#
    ));
    assert_eq!(
        plan(FIRST, &[("a", &data)]).unwrap_err().root(),
        &Error::Limit
    );
}

#[test]
fn catalogs_share_one_byte_allowance_in_either_read_order() {
    let mut data = manifest(r#"{"entries":{"x":{"name":"ok"}}}"#);
    let mut companion = br#"{"meta":{"version":"2"}}"#.to_vec();
    companion.resize(64 << 10, b' ');
    data.resize((8 << 20) - companion.len(), b' ');
    let pad = vec![b' '; (12 << 20) - 1024];
    let after = format!(
        r#"builtins.seq (builtins.readFile ./pad) ({FIRST} + (builtins.fromJSON (builtins.readFile ./b)).meta.version)"#
    );
    let before = format!(
        r#"builtins.seq ({FIRST}) (builtins.seq (builtins.readFile ./pad) (builtins.fromJSON (builtins.readFile ./b)).meta.version)"#
    );
    let files = [("a", data.as_slice()), ("b", &companion), ("pad", &pad)];
    assert_eq!(plan(&after, &files), Ok("ok2".into()));
    assert_eq!(plan(&before, &files), Ok("2".into()));

    companion.push(b' ');
    let files = [("a", data.as_slice()), ("b", &companion), ("pad", &pad)];
    assert_eq!(plan(&after, &files).unwrap_err().root(), &Error::Limit);
}

#[test]
fn raw_or_oversized_records_do_not_qualify() {
    let pad = vec![b' '; 9 << 20];
    let invalid = format!(r#"{{"entries":{{"x":{{"name":"{}"}}}}}}"#, "a".repeat(8192));
    for input in [r#"{"name":"ordinary"}"#, "not JSON", &invalid] {
        let data = manifest(input);
        let files = [("a", data.as_slice()), ("pad", &pad)];
        assert_eq!(plan(r#"builtins.seq (builtins.readFile ./pad) (builtins.seq (builtins.readFile ./a) "bad")"#, &files).unwrap_err().root(), &Error::Limit);
    }
}
