use super::{Error, closure, json, lock, names};

fn countdown(start: i32) -> Result<String, Error> {
    let flake = r#"{ outputs = { self }: {
        packages.x86_64-linux.default = derivation {
            name = let
                label = "countdown";
                go = n: if n == 0 then label else
                    let next = n - 1; in
                    with { step = next; label = throw "shadowed"; };
                    assert step >= 0;
                    if label == "countdown" then go step else throw "unselected";
            in go (START);
            system = "x86_64-linux";
            builder = "/ignore";
        };
    }; }"#;
    let lock = lock(json!({}), json!({}));
    let plan = closure(
        &flake.replace("START", &start.to_string()),
        &lock,
        &[],
        "default",
    )?;
    Ok(names(&plan)[0].to_owned())
}

#[test]
fn branches_reuse_their_frame_without_losing_their_scope() {
    assert_eq!(countdown(260).unwrap(), "countdown");
    assert_eq!(countdown(0).unwrap(), "countdown");
    assert_eq!(countdown(-1).unwrap_err().root(), &Error::AssertionFailed);
}

#[test]
fn calls_still_consume_depth_in_tail_position() {
    assert_eq!(countdown(1100).unwrap_err().root(), &Error::Limit);
}
