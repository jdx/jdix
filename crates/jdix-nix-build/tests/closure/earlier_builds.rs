//! Planning with the downloads that earlier builds left.
use super::*;
use jdix_nix_build::{EarlierBuilds, PlanOptions};

/// Build directories in which an earlier build left `text` as the source.
fn left(dirs: &Dirs, text: &[u8]) -> (EarlierBuilds, PathBuf) {
    let build = dirs.builds.join("earlier");
    fs::create_dir(&build).unwrap();
    let path = build.join(base(src()));
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    (EarlierBuilds::new([&dirs.builds]), path)
}

fn plan(
    closure: &FlakeClosure,
    shell: bool,
    cache: &FakeCache,
    earlier: &EarlierBuilds,
) -> (Dirs, ClosurePlan) {
    let (root, _) = super::replay::package("root\n");
    let (dirs, client) = (Dirs::new(), cache.client());
    let options = PlanOptions::new().with_earlier_builds(earlier);
    let fetch = |key: &str| cache.fetch(key);
    let plan = match shell {
        true => root.plan_dev_shell(closure, &client, dirs.build_dirs(), options, fetch),
        false => root.plan(
            closure,
            Some("out"),
            &client,
            dirs.build_dirs(),
            options,
            fetch,
        ),
    };
    (dirs, plan.unwrap())
}

#[test]
fn plans_without_a_receipt_take_an_earlier_download_too() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"unused", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let before = Dirs::new();
    let (earlier, _) = left(&before, SRC_TEXT);
    for shell in [false, true] {
        let (_dirs, plan) = plan(&closure(), shell, &cache, &earlier);
        assert_eq!(plan.reused(), [SRC_DRV]);
        assert!(plan.fetches().is_empty() && plan.damaged_downloads().is_empty());
        if shell {
            let inputs = plan
                .execute_dev_shell_trusted(&mut BuildCache::default(), no_upstream)
                .unwrap();
            let copy = inputs.objects.iter().find(|o| o.store_path == src());
            let copy = &copy.unwrap().path;
            assert!(!copy.starts_with(&before.builds));
            assert_eq!(fs::read(copy).unwrap(), SRC_TEXT);
        }
    }
}

/// A damaged copy is worth a word only if the plan would have used it.
#[test]
fn only_a_needed_download_that_the_cache_lacks_is_looked_for() {
    let needed = [BUSYBOX, BUILDER, STDENV, TOOL];
    let before = Dirs::new();
    let (earlier, path) = left(&before, b"damaged");
    // Two derivations share the output, which is read once.
    let closure = with_second_source();
    for (more, shell, looked) in [
        (None, false, true),
        (None, true, true),
        // The source is in the cache.
        (Some(src()), false, false),
        (Some(src()), true, false),
        // The package is, so nothing needs the source.
        (Some(OUT), false, false),
    ] {
        let mut cache = FakeCache::new();
        let wanted: Vec<_> = needed.into_iter().chain(more).collect();
        populate(&mut cache, b"unused", &wanted);
        let (_dirs, plan) = plan(&closure, shell, &cache, &earlier);
        assert!(plan.reused().is_empty());
        let expected: &[&Path] = if looked { &[&path] } else { &[] };
        assert_eq!(plan.damaged_downloads(), expected, "{more:?} {shell}");
        assert_eq!(plan.fetches().len(), usize::from(looked));
    }
}
