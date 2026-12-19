use super::*;

#[test]
fn accepts_single_element_module_paths() {
    for path in ["go.opencensus.io", "go4.org", "rsc.io", "go-x.example.com"] {
        let module = GoModule::new(path, "v0.22.5").unwrap_or_else(|| panic!("{path}"));
        assert_eq!(
            module.url(),
            format!("https://proxy.golang.org/{path}/@v/v0.22.5.zip")
        );
    }
    let module = GoModule::new("go.opencensus.io", "v0.22.5").unwrap();
    assert_eq!(
        module.url(),
        "https://proxy.golang.org/go.opencensus.io/@v/v0.22.5.zip"
    );
}

#[test]
fn escapes_multi_element_module_paths() {
    let module = GoModule::new("github.com/BurntSushi/toml", "v1.2.3-Pre+Meta").unwrap();
    assert_eq!(
        module.url(),
        "https://proxy.golang.org/github.com/!burnt!sushi/toml/@v/v1.2.3-!pre+!meta.zip"
    );
}

#[test]
fn rejects_invalid_module_paths() {
    let long = format!("example.org/{}", "a".repeat(4096));
    for path in [
        "",
        "/",
        "opencensus",
        "opencensus/go",
        "-go.example",
        "go-.example",
        "Go.Example",
        "go_x.example",
        "go~x.example",
        ".go.example",
        "go.example.",
        "go..example",
        "go.example/",
        "/go.example",
        "go.example//x",
        "go.example/.",
        "go.example/..",
        "go.example/../x",
        "go.example/.x",
        "go.example/x.",
        "go.example/a b",
        "go.example/a%2f",
        "go.example/a\\b",
        "go.example/a@b",
        "go.example/a:b",
        "go.example/a!b",
        "go.example/é",
        "go.example/a\0b",
        &long,
    ] {
        assert!(GoModule::new(path, "v1.0.0").is_none(), "{path:?}");
    }
}

#[test]
fn rejects_invalid_versions() {
    for version in [
        "",
        "1.0.0",
        "v1.0",
        "v1.0.0.0",
        "v1..0",
        "va.0.0",
        "v1.0.0/x",
        "v1.0.0@x",
        "v1.0.0 x",
        &format!("v1.0.0-{}", "a".repeat(255)),
    ] {
        assert!(
            GoModule::new("go.opencensus.io", version).is_none(),
            "{version:?}"
        );
    }
}
