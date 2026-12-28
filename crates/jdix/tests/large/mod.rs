//! The project's own source, which goes to a file in the cache if it is large.
use crate::support::{Fixture, assert_success, stderr, stdout};
use std::fs;
use std::path::Path;
use std::process::Command;

fn info(fx: &Fixture, cache: &Path) -> Command {
    let mut command = fx.jdix();
    command.env("JDIX_CACHE_DIR", cache).args(["info", "-v"]);
    command
}

fn enlarge(fx: &Fixture) {
    fs::write(fx.flake.join("large"), vec![7; 9 << 20]).unwrap();
}

#[test]
fn info_makes_the_cache_only_for_a_large_project() {
    let fx = Fixture::new();
    let cache = fx.base.join("new-cache");
    let out = info(&fx, &cache).output().unwrap();
    assert_success(&out);
    assert!(!stderr(&out).contains("in memory"), "{}", stderr(&out));
    assert!(!cache.exists());

    enlarge(&fx);
    // One in the project would be a part of what it shows.
    let inside = fx.flake.join("new-cache");
    let first = info(&fx, &inside).output().unwrap();
    let around = fx
        .base
        .join("missing/..")
        .join(inside.strip_prefix(&fx.base).unwrap());
    for out in [&first, &info(&fx, &around).output().unwrap()] {
        assert_success(out);
        assert!(!inside.exists());
        assert_eq!(stdout(out), stdout(&first));
        let text = stderr(out);
        assert!(text.contains("would change the source"), "{text}");
    }

    let out = info(&fx, &cache).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), stdout(&first));
    assert!(!stderr(&out).contains("in memory"), "{}", stderr(&out));
    assert_eq!(fs::read_dir(cache.join("inputs")).unwrap().count(), 0);
}

// The system kills a program that writes more than this limit allows.
#[test]
fn a_large_project_works_under_a_limit_for_the_size_of_files() {
    let fx = Fixture::new();
    enlarge(&fx);
    let cache = fx.base.join("new-cache");
    let expected = info(&fx, &cache).output().unwrap();
    assert_success(&expected);
    let limited = |args: &[&str]| {
        let mut command = fx.command("/bin/sh");
        command
            .env("JDIX_CACHE_DIR", &cache)
            .args(["-c", "ulimit -f 4096 && exec \"$0\" \"$@\""])
            .arg(env!("CARGO_BIN_EXE_jdix"))
            .args(args);
        let out = command.output().unwrap();
        assert_success(&out);
        out
    };
    let out = limited(&["info", "-v"]);
    assert_eq!(stdout(&out), stdout(&expected));
    assert!(stderr(&out).contains("ulimit -f"), "{}", stderr(&out));
    // Without -v nobody has to know.
    assert_eq!(stderr(&limited(&["info"])), "");
    assert_eq!(stdout(&limited(&["eval", ".#number"])), "42\n");
}
