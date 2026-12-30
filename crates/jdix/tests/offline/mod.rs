//! `--offline` after an edit: the objects are in the shared store, and jdix
//! has kept their signed metadata.
use crate::inputs::{Requests, serve_as};
use crate::sharing::{
    COPY, archives, build, collecting, command, damage, data, edit, fixture, name_of, names,
    record, remove, shared, text,
};
use crate::support::{
    Fixture, KEY_NAME, Node, UNTRUSTED, assert_success, publish_with, stderr, stdout,
};
use ed25519_dalek::SigningKey;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A build of `attr` with `--offline` and only a cache on the network, which
/// then answers nothing. `keys` replaces the trusted ones.
pub(crate) fn offline_command(fx: &Fixture, attr: &str, keys: Option<&str>) -> Command {
    let mut command = command(fx, attr);
    let config = config_of(&command).replace("file://", "https://localhost:1");
    let config = match (keys, config.split_once("trusted-public-keys")) {
        (Some(keys), Some((rest, _))) => format!("{rest}trusted-public-keys = {keys}\n"),
        _ => config,
    };
    command.env("NIX_CONFIG", config).arg("--offline");
    command
}

fn config_of(command: &Command) -> String {
    let mut envs = command.get_envs();
    let config = envs.find(|(name, _)| *name == "NIX_CONFIG");
    let config = config.and_then(|(_, value)| value?.to_str());
    config.unwrap().to_owned()
}

/// [offline_command] without the option: the cache can't be reached.
fn unreachable(fx: &Fixture, attr: &str) -> Command {
    without_offline(&offline_command(fx, attr, None))
}

fn without_offline(command: &Command) -> Command {
    let mut same = Command::new(command.get_program());
    same.args(command.get_args().filter(|arg| *arg != "--offline"));
    same.env_clear();
    same.envs(command.get_envs().filter_map(|(k, v)| Some((k, v?))));
    same.current_dir(command.get_current_dir().unwrap());
    same
}

const NO_CACHE: &str = "a binary cache failed, so using the finished build of local-";

fn offline(fx: &Fixture) -> Output {
    offline_command(fx, "local", None).output().unwrap()
}

fn kept(fx: &Fixture) -> PathBuf {
    fx.root.join("runtime/narinfos")
}

/// The file kept for `attr`.
fn file(fx: &Fixture, attr: &str) -> PathBuf {
    kept(fx).join(format!("{}.narinfo", &name_of(fx, attr)[..32]))
}

/// Everything that is relocated.
fn remove_prefixes(fx: &Fixture) {
    for entry in fs::read_dir(&fx.root).unwrap() {
        let path = entry.unwrap().path();
        if path.join("marker.json").exists() {
            remove(&path);
        }
    }
}

fn refused(out: &Output) -> String {
    let err = stderr(out);
    assert_ne!(out.status.code(), Some(0), "{err}");
    err
}

#[test]
fn an_edit_builds_offline() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    edit(&fx, "second");
    assert_eq!(text(&offline(&fx)), "second\n");
    // What isn't here can't be had.
    refused(&offline_command(&fx, "other", None).output().unwrap());
    // Without the files it is as in jdix 1.5.
    remove(&kept(&fx));
    edit(&fx, "third");
    refused(&offline(&fx));
    assert_eq!(text(&build(&fx)), "third\n");
    edit(&fx, "fourth");
    assert_eq!(text(&offline(&fx)), "fourth\n");
}

#[test]
fn only_known_fields_of_signed_objects_are_kept() {
    let Some(fx) = fixture(COPY) else { return };
    let sh = fx.cache.join(file(&fx, "sh").file_name().unwrap());
    let sent = fs::read_to_string(&sh).unwrap();
    fs::write(&sh, format!("{sent}X-Token: secret\n")).unwrap();
    assert_eq!(text(&build(&fx)), "first\n");
    assert_eq!(fs::read_to_string(file(&fx, "sh")).unwrap(), sent);
    let expected = ["sh", "stdenv"].map(|attr| file(&fx, attr));
    let expected = expected.map(|path| path.file_name().unwrap().to_str().unwrap().to_owned());
    assert_eq!(names(&kept(&fx)), expected.into());
    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(kept(&fx)), 0o700);
    assert_eq!(mode(file(&fx, "sh")), 0o600);
}

#[test]
fn a_damaged_file_is_refused_offline_and_replaced_online() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let path = file(&fx, "sh");
    let good = fs::read_to_string(&path).unwrap();
    let hash = good.split("NarHash: sha256:").nth(1).unwrap();
    let other = if hash.starts_with('0') { '1' } else { '0' };
    let changed = good.replace(&hash[..52], &format!("{other}{}", &hash[1..52]));
    assert_ne!(changed, good);
    let stdenv = fs::read_to_string(file(&fx, "stdenv")).unwrap();
    let long = "x".repeat(70_000);
    let bad = ["", &good[..good.len() / 2], &changed, &stdenv, &long];
    for (round, bad) in bad.into_iter().enumerate() {
        fs::write(&path, bad).unwrap();
        // A build that jdix has already asks for no metadata.
        edit(&fx, &format!("round {round}"));
        let err = refused(&offline(&fx));
        assert!(err.contains("is damaged"), "{err}");
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(err.contains("without --offline"), "{err}");
        // Online nothing reads it.
        assert_eq!(text(&build(&fx)), format!("round {round}\n"));
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
    }
    let elsewhere = fx.base.join("elsewhere");
    fs::write(&elsewhere, &good).unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&elsewhere, &path).unwrap();
    edit(&fx, "fourth");
    assert!(refused(&offline(&fx)).contains("is damaged"));
}

#[test]
fn the_keys_that_are_trusted_now_decide() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    edit(&fx, "second");
    let foreign = "other-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
    let out = offline_command(&fx, "local", Some(foreign)).output();
    let err = refused(&out.unwrap());
    // As if no cache had it. The file is good for whoever trusts its key.
    let missing = format!("{}/bin/sh is not in the binary cache", name_of(&fx, "sh"));
    assert!(err.contains(&missing), "{err}");
    assert!(!err.contains("is damaged"), "{err}");
    // The right name with another key is a wrong signature.
    let trusted = fs::read_to_string(file(&fx, "sh")).unwrap();
    let name = trusted.split("Sig: ").nth(1).unwrap();
    let name = name.split(':').next().unwrap();
    let wrong = foreign.replace("other-1", name);
    let out = offline_command(&fx, "local", Some(&wrong)).output();
    let err = refused(&out.unwrap());
    assert!(err.contains("is damaged"), "{err}");
    assert_eq!(text(&offline(&fx)), "second\n");
}

/// jdix 1.5 has only receipts for the packages that it got from a cache. Using
/// one again keeps its metadata, without asking a cache.
#[test]
fn a_replayed_receipt_keeps_its_metadata() {
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["sh", "stdenv"] {
        assert_success(&command(&fx, attr).output().unwrap());
    }
    remove(&kept(&fx));
    // Once from the finished prefixes, and once without them.
    for round in ["first", "second"] {
        for attr in ["sh", "stdenv"] {
            let out = offline_command(&fx, attr, None).output().unwrap();
            assert_success(&out);
            assert!(file(&fx, attr).exists(), "{round}");
        }
        edit(&fx, round);
        assert_eq!(text(&offline(&fx)), format!("{round}\n"));
        remove(&kept(&fx));
        remove_prefixes(&fx);
    }
}

#[test]
fn a_damaged_object_is_not_used_offline() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    damage(&fx);
    edit(&fx, "second");
    let err = refused(&offline(&fx));
    assert!(err.contains(&name_of(&fx, "sh")), "{err}");
    assert!(err.contains("can't download it again offline"), "{err}");
    assert!(data(&fx).exists());
    assert_eq!(text(&build(&fx)), "second\n");
    edit(&fx, "third");
    assert_eq!(text(&offline(&fx)), "third\n");
}

/// As if another version had installed it.
fn installed_by_another_version(fx: &Fixture) {
    let other = jdix_relocate::TRANSFORM_VERSION - 1;
    let change = |path: &Path| {
        let bytes = fs::read(path).unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        if let Some(version) = json.get_mut("transform_version") {
            *version = other.into();
            fs::write(path, json.to_string()).unwrap();
        }
    };
    for entry in fs::read_dir(fx.root.join("runtime")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json") {
            change(&path);
        }
    }
    for prefix in fx.prefixes() {
        change(&prefix.join("marker.json"));
    }
}

/// The error was only about the build that jdix tried instead.
#[test]
fn a_package_whose_download_is_gone_says_that_it_needs_the_network() {
    let Some(fx) = fixture(COPY) else { return };
    // One from a cache, and one that was built here with inputs from there.
    for (attr, needed, commands) in [
        ("other", &["other"][..], 3),
        ("local", &["sh", "stdenv"], 2),
    ] {
        let out = command(&fx, attr).output().unwrap();
        let first = text_or_file(&out);
        let old = PathBuf::from(stdout(&out).trim());
        installed_by_another_version(&fx);
        // With the download, it needs nothing else.
        let out = offline_command(&fx, attr, None).output().unwrap();
        assert_eq!(text_or_file(&out), first);
        assert_ne!(PathBuf::from(stdout(&out).trim()), old);

        installed_by_another_version(&fx);
        remove(&shared(&fx));
        let again = || offline_command(&fx, attr, None);
        let mut no_build = fx.jdix();
        no_build
            .args(["--offline", "build", "--no-build", ".#other"])
            .env("NIX_CONFIG", config_of(&again()));
        // The second one finds what the first one left.
        for mut command in [again(), again(), no_build].into_iter().take(commands) {
            let err = refused(&command.output().unwrap());
            let store = fx.canonical_root().join("runtime/store");
            let gone = |attr: &&str| {
                let gone = format!("/nix/store/{}, which jdix downloaded", name_of(&fx, attr));
                err.contains(&gone)
            };
            assert!(needed.iter().any(gone), "{err}");
            let place = format!("no longer in {}", store.display());
            assert!(err.contains(&place), "{err}");
            assert!(err.contains("run this once without --offline"), "{err}");
            assert!(err.contains("It can't be built here instead: "), "{err}");
        }
        // Without the option, the reason is that no cache answers.
        let err = refused(&unreachable(&fx, attr).output().unwrap());
        assert!(!err.contains("without --offline"), "{err}");
        // The old copy still works, and once online it can be had again.
        assert!(old.exists());
        assert_eq!(text_or_file(&command(&fx, attr).output().unwrap()), first);
        let out = offline_command(&fx, attr, None).output().unwrap();
        assert_eq!(text_or_file(&out), first);
    }
}

/// A package can be built here first and come from a cache later. Its own download is what
/// it needs then, whether the inputs of the build are still there or not.
#[test]
fn a_download_that_is_gone_is_named_beside_an_older_build() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let tree = Node::File(b"first\n".to_vec(), false);
    fx.publish("local", &tree, &fx.trusted);
    assert_eq!(text(&build(&fx)), "first\n");
    let signed = shared(&fx).join(name_of(&fx, "local"));
    assert!(signed.exists() && record(&fx).exists());

    installed_by_another_version(&fx);
    remove(&signed);
    // Neither the finished build nor a new one can replace it.
    remove(&fx.root.join("local"));
    remove(&kept(&fx));
    let named = format!(
        "/nix/store/{}, which jdix downloaded",
        name_of(&fx, "local")
    );
    let check = || {
        let err = refused(&offline(&fx));
        assert!(err.contains(&named), "{err}");
        assert!(err.contains("run this once without --offline"), "{err}");
    };
    // With the inputs of the build, and without them.
    check();
    remove(&shared(&fx));
    check();
    assert_eq!(text(&build(&fx)), "first\n");
    assert_eq!(text(&offline(&fx)), "first\n");
}

/// [text], or that of the only file in a package that is a directory.
fn text_or_file(out: &Output) -> String {
    assert_success(out);
    let path = PathBuf::from(stdout(out).trim());
    match path.is_dir() {
        true => fs::read_to_string(path.join("file")).unwrap(),
        false => fs::read_to_string(path).unwrap(),
    }
}

/// A cache on this machine can send a damaged object, also if it lacks the
/// metadata. The object stays until its replacement is there.
#[test]
fn a_damaged_object_is_replaced_from_a_local_cache() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let good = fs::read(data(&fx)).unwrap();
    for attr in ["sh", "stdenv"] {
        fs::remove_file(fx.cache.join(file(&fx, attr).file_name().unwrap())).unwrap();
    }
    let offline = || command(&fx, "local").arg("--offline").output().unwrap();
    // For the finished build, which needs the object too, and for a new one.
    for round in ["first", "second"] {
        edit(&fx, round);
        damage(&fx);
        let bad = fs::read(data(&fx)).unwrap();
        archives(&fx, false);
        for _ in 0..2 {
            let err = refused(&offline());
            assert!(err.contains(&name_of(&fx, "sh")), "{err}");
            assert!(err.contains("without --offline repairs it"), "{err}");
            assert_eq!(fs::read(data(&fx)).unwrap(), bad);
        }
        archives(&fx, true);
        let out = offline();
        assert_eq!(text(&out), format!("{round}\n"));
        assert!(stderr(&out).contains("replaced it from a cache"));
        assert_eq!(fs::read(data(&fx)).unwrap(), good);
    }
}

#[test]
fn metadata_that_stays_after_a_collection_is_reported() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    remove(&kept(&fx));
    symlink(&fx.flake, kept(&fx)).unwrap();
    let out = collecting(&mut command(&fx, "stdenv")).output().unwrap();
    assert_success(&out);
    let err = stderr(&out);
    assert!(
        err.contains("could not remove the signed metadata"),
        "{err}"
    );
}

#[test]
fn collection_removes_what_no_object_needs() {
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["local", "other"] {
        assert_success(&command(&fx, attr).output().unwrap());
    }
    assert!(file(&fx, "other").exists());
    let left = kept(&fx).join(".narinfo-left");
    fs::write(&left, "").unwrap();
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    assert_success(&collecting(&mut command(&fx, "stdenv")).output().unwrap());
    assert!(!shared(&fx).join(name_of(&fx, "other")).exists());
    assert!(!file(&fx, "other").exists() && !left.exists());
    assert!(file(&fx, "sh").exists());
    archives(&fx, false);
    edit(&fx, "second");
    assert_eq!(text(&offline(&fx)), "second\n");
}

#[test]
fn a_finished_build_needs_no_cache() {
    let Some(fx) = fixture(COPY) else { return };
    // Nothing to use yet. The cache might have it, so it isn't built.
    let err = refused(&unreachable(&fx, "local").output().unwrap());
    assert!(err.contains("cache request"), "{err}");
    assert!(!err.contains("finished build"), "{err}");
    let built = build(&fx);
    assert_eq!(text(&built), "first\n");
    assert!(!stderr(&built).contains(NO_CACHE));

    let out = unreachable(&fx, "local").output().unwrap();
    assert_eq!(text(&out), "first\n");
    assert_eq!(stdout(&out), stdout(&built));
    let err = stderr(&out);
    assert_eq!(err.matches(NO_CACHE).count(), 1, "{err}");
    // Also if the name of the cache can't be looked up, the usual error without a network.
    let mut unknown = unreachable(&fx, "local");
    unknown.args(["--option", "substituters", "https://cache.invalid"]);
    let out = unknown.output().unwrap();
    assert_eq!(text(&out), "first\n");
    assert!(stderr(&out).contains(NO_CACHE), "{}", stderr(&out));
    // Also if it has to be relocated again, as after an update of jdix.
    remove_prefixes(&fx);
    let out = unreachable(&fx, "local").output().unwrap();
    assert_eq!(text(&out), "first\n");

    // An edit makes it another package.
    edit(&fx, "second");
    let err = refused(&unreachable(&fx, "local").output().unwrap());
    assert!(err.contains("cache request"), "{err}");
    // `--no-build` takes no local build after a miss either.
    edit(&fx, "first");
    let mut jdix = fx.jdix();
    jdix.args(["build", ".#local"]);
    jdix.env("NIX_CONFIG", config_of(&unreachable(&fx, "local")));
    let out = jdix.output().unwrap();
    assert_success(&out);
    assert!(stderr(&out).contains(NO_CACHE), "{}", stderr(&out));
    let err = refused(&jdix.arg("--no-build").output().unwrap());
    assert!(err.contains("cache request"), "{err}");
}

/// The cache got the package after it was built here, with other contents, and jdix
/// installed that. If it is damaged, the older build is no replacement.
#[test]
fn damage_to_what_a_cache_sent_is_not_hidden_by_an_older_build() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let tree = Node::File(b"signed\n".to_vec(), false);
    fx.publish("local", &tree, &fx.trusted);
    assert_eq!(text(&build(&fx)), "signed\n");
    // Without the cache, it needs no other build.
    let out = unreachable(&fx, "local").output().unwrap();
    assert_eq!(text(&out), "signed\n");
    assert!(!stderr(&out).contains(NO_CACHE), "{}", stderr(&out));

    let name = name_of(&fx, "local");
    let object = shared(&fx).join(&name);
    fs::set_permissions(&object, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&object, "Signed\n").unwrap();
    fs::set_permissions(&object, fs::Permissions::from_mode(0o444)).unwrap();
    for relocated in [true, false] {
        if !relocated {
            remove_prefixes(&fx);
        }
        let err = refused(&offline(&fx));
        assert!(err.contains(&name) && err.contains("is damaged"), "{err}");
        let err = refused(&unreachable(&fx, "local").output().unwrap());
        assert!(err.contains("cache request"), "{err}");
        let line = err.lines().find(|line| line.contains("is damaged"));
        assert!(line.is_some_and(|line| line.contains(&name)), "{err}");
        assert!(!err.contains(NO_CACHE), "{err}");
        assert_eq!(fs::read(&object).unwrap(), b"Signed\n");
    }
    assert_eq!(text(&build(&fx)), "signed\n");

    // A receipt that only lost its object is stale, and says nothing is wrong.
    remove(&object);
    remove_prefixes(&fx);
    let out = unreachable(&fx, "local").output().unwrap();
    assert_eq!(text(&out), "first\n");
    assert!(stderr(&out).contains(NO_CACHE), "{}", stderr(&out));
}

#[test]
fn a_failed_check_stops_also_without_a_cache() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");

    // The finished build is not what it was, and its input can't be had again.
    let good = fs::read(data(&fx)).unwrap();
    damage(&fx);
    let bad = fs::read(data(&fx)).unwrap();
    let err = refused(&unreachable(&fx, "local").output().unwrap());
    assert!(err.contains("can't be used instead"), "{err}");
    assert!(err.contains("is damaged"), "{err}");
    assert_eq!(fs::read(data(&fx)).unwrap(), bad);
    assert_eq!(text(&build(&fx)), "first\n");
    assert_eq!(fs::read(data(&fx)).unwrap(), good);

    // A cache that can't be asked for the package now could send that input. It isn't asked.
    damage(&fx);
    let busy = format!("/all/{}", narinfo(&fx, "local"));
    let more = [(busy.clone(), b"status: 503".to_vec())];
    let mirrors = Mirrors::new(&fx, &[("all", &fx.cache)], &more);
    let all = "https://good.example/all";
    let err = refused(&mirrors.run(&fx, &BUILD, &[all]));
    assert!(err.contains("HTTP status 503"), "{err}");
    assert!(err.contains("can't be used instead"), "{err}");
    assert!(err.contains("is damaged"), "{err}");
    assert!(!err.contains(NO_CACHE), "{err}");
    assert_eq!(fs::read(data(&fx)).unwrap(), bad);
    let mut asked = mirrors.requests.lock().unwrap().clone();
    asked.retain(|request| request.starts_with('/') && *request != busy);
    assert_eq!(asked, Vec::<String>::new());
    assert_eq!(text(&build(&fx)), "first\n");

    // A second cache answers, with a signature by a key that isn't trusted.
    let tree = Node::File(b"other\n".to_vec(), false);
    fx.publish("local", &tree, &SigningKey::from_bytes(&UNTRUSTED));
    let mut both = unreachable(&fx, "local");
    let caches = format!("https://localhost:1 file://{}", fx.cache.display());
    both.args(["--option", "substituters", &caches]);
    let err = refused(&both.output().unwrap());
    assert!(err.contains("no valid trusted signature"), "{err}");
    assert!(!err.contains(NO_CACHE), "{err}");
}

/// A fixture whose package `local` is a program. None where the sandbox can't make one.
fn program() -> Option<Fixture> {
    let script = r#"$tool/bin/busybox mkdir -p "$out/bin"
printf '#!%s/bin/sh\necho "hello from the build"\n' "$tool" > "$out/bin/local"
$tool/bin/busybox chmod 755 "$out/bin/local""#;
    if cfg!(target_os = "macos") {
        return None;
    }
    let fx = fixture(script)?;
    let flake = fx.flake.join("flake.nix");
    let source = fs::read_to_string(&flake).unwrap();
    let end = "tool = \"${sh}\";\n      }";
    let named = source.replacen(
        end,
        &format!("{end} // {{ meta.mainProgram = \"local\"; }}"),
        1,
    );
    assert_ne!(named, source);
    fs::write(&flake, named).unwrap();
    Some(fx)
}

#[test]
fn a_built_program_starts_without_a_cache() {
    let Some(fx) = program() else { return };
    assert_success(&build(&fx));
    let mut run = fx.shim();
    run.args(["run", ".#local"]);
    run.env("NIX_CONFIG", config_of(&unreachable(&fx, "local")));
    let out = run.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "hello from the build\n");
    assert!(stderr(&out).contains(NO_CACHE), "{}", stderr(&out));
}

/// Caches on the network, by the path of each on `good.example`. The certificate is wrong
/// for `wrong.example`, and nothing listens on localhost.
struct Mirrors {
    proxy: String,
    requests: Requests,
    ca: PathBuf,
}

const WRONG: &str = "https://wrong.example";
const NOBODY: &str = "https://localhost:1";

impl Mirrors {
    fn new(fx: &Fixture, caches: &[(&str, &Path)], more: &[(String, Vec<u8>)]) -> Self {
        let mut files: BTreeMap<_, _> = more.iter().cloned().collect();
        for (name, dir) in caches {
            for sub in ["", "nar/"] {
                for entry in fs::read_dir(dir.join(sub)).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_file() {
                        let file = entry.file_name().into_string().unwrap();
                        let body = fs::read(entry.path()).unwrap();
                        files.entry(format!("/{name}/{sub}{file}")).or_insert(body);
                    }
                }
            }
        }
        let ca = fx.base.join("mirrors.pem");
        let (proxy, requests) = serve_as(&["good.example"], files, &ca);
        Self {
            proxy,
            requests,
            ca,
        }
    }

    fn run(&self, fx: &Fixture, args: &[&str], caches: &[&str]) -> Output {
        let mut jdix = fx.shim();
        jdix.args(args)
            .args(["--option", "substituters", &caches.join(" ")])
            .env("https_proxy", &self.proxy)
            .env("no_proxy", "localhost")
            .env("SSL_CERT_FILE", &self.ca);
        jdix.output().unwrap()
    }
}

fn narinfo(fx: &Fixture, attr: &str) -> String {
    format!("{}.narinfo", &name_of(fx, attr)[..32])
}

const BUILD: [&str; 3] = ["build", ".#local", "--no-link"];
const RUN: [&str; 2] = ["run", ".#local"];

const CUT: &str = "https://good.example/cut";
const BUSY: &str = "https://good.example/busy";
/// Caches that can't be trusted with an answer, and what the error says.
const REFUSED: [(&str, &str); 5] = [
    (WRONG, "certificate"),
    (
        "https://good.example/signature",
        "no valid trusted signature",
    ),
    ("https://good.example/hash", "mismatch"),
    ("https://good.example/login", "HTTP status 401"),
    ("https://good.example/forbidden", "HTTP status 403"),
];

/// The finished build of `local`, and what the caches of the constants above have for it.
fn refusing() -> Option<(Fixture, Mirrors)> {
    let fx = program()?;
    assert_success(&build(&fx));
    let tree = Node::File(b"other\n".to_vec(), false);
    let (signature, hash) = (fx.base.join("signature"), fx.base.join("hash"));
    let untrusted = SigningKey::from_bytes(&UNTRUSTED);
    fx.publish_to(&signature, "local", &tree, &untrusted, KEY_NAME);
    fx.publish_to(&hash, "local", &tree, &fx.trusted, KEY_NAME);
    for entry in fs::read_dir(hash.join("nar")).unwrap() {
        let path = entry.unwrap().path();
        let mut nar = fs::read(&path).unwrap();
        let at = nar.windows(5).position(|part| part == b"other").unwrap();
        nar[at] ^= 1;
        fs::write(path, nar).unwrap();
    }
    let name = narinfo(&fx, "local");
    let answer = fs::read(hash.join(&name)).unwrap();
    let after = |word: &str| [word.as_bytes(), &answer].concat();
    let more = [
        (format!("/cut/{name}"), after("cut: ")),
        (format!("/busy/{name}"), b"status: 503".to_vec()),
        (format!("/login/{name}"), b"status: 401".to_vec()),
        (format!("/forbidden/{name}"), b"status: 403".to_vec()),
    ];
    let caches = [("signature", &*signature), ("hash", &*hash)];
    let mirrors = Mirrors::new(&fx, &caches, &more);
    Some((fx, mirrors))
}

fn stops(fx: &Fixture, mirrors: &Mirrors, args: &[&str], caches: &[&str], said: &str) {
    let out = mirrors.run(fx, args, caches);
    let err = stderr(&out);
    assert!(!out.status.success(), "{args:?} {caches:?}: {err}");
    assert!(err.contains(said), "{args:?} {caches:?}: {err}");
    assert!(!err.contains(NO_CACHE), "{args:?} {caches:?}: {err}");
    assert_eq!(stdout(&out), "");
}

fn goes_on(fx: &Fixture, mirrors: &Mirrors, args: &[&str], caches: &[&str]) {
    let out = mirrors.run(fx, args, caches);
    assert_success(&out);
    let err = stderr(&out);
    assert!(err.contains(NO_CACHE), "{args:?} {caches:?}: {err}");
}

#[test]
fn a_refusal_by_one_cache_counts_whatever_another_one_does() {
    let Some((fx, mirrors)) = refusing() else {
        return;
    };
    for args in [&BUILD[..], &RUN] {
        for outage in [&[NOBODY][..], &[BUSY], &[NOBODY, BUSY], &[BUSY, NOBODY]] {
            goes_on(&fx, &mirrors, args, outage);
        }
        // An answer that ends early is no outage.
        for caches in [&[CUT][..], &[CUT, NOBODY], &[NOBODY, CUT]] {
            stops(&fx, &mirrors, args, caches, "isconnected");
        }
        for (cache, said) in REFUSED {
            for other in [CUT, NOBODY, BUSY] {
                stops(&fx, &mirrors, args, &[cache, other], said);
                // The first failed request is the error, if both failed for good.
                let answers = ["signature", "mismatch"]
                    .iter()
                    .any(|word| said.contains(word));
                let said = match other {
                    CUT if !answers => "isconnected",
                    _ => said,
                };
                stops(&fx, &mirrors, args, &[other, cache], said);
            }
        }
    }
}

/// The first try finds a damaged shared object. One cache refuses to send it again and the
/// other one does, but then neither can be asked for the package.
#[test]
fn a_refusal_during_a_replacement_counts() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let good = fs::read(data(&fx)).unwrap();
    damage(&fx);
    let cache = fx.base.join("both");
    let tree = Node::File(b"other\n".to_vec(), false);
    let sh = fx.out_path("sh");
    publish_with(
        &cache,
        &fx.out_path("local"),
        &[&sh],
        &tree,
        &fx.trusted,
        KEY_NAME,
    );
    let name = narinfo(&fx, "sh");
    fs::copy(fx.cache.join(&name), cache.join(&name)).unwrap();
    for entry in fs::read_dir(fx.cache.join("nar")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), cache.join("nar").join(entry.file_name())).unwrap();
    }
    let first = |attr: &str, then: &str| {
        let answer = fs::read(cache.join(narinfo(&fx, attr))).unwrap();
        [format!("first, then status: {then}\n").as_bytes(), &answer].concat()
    };
    let more = [
        (
            format!("/a/{}", narinfo(&fx, "local")),
            first("local", "503"),
        ),
        (format!("/a/{name}"), first("sh", "401")),
        (
            format!("/b/{}", narinfo(&fx, "local")),
            b"status: 503".to_vec(),
        ),
    ];
    let mirrors = Mirrors::new(&fx, &[("a", &cache), ("b", &cache)], &more);
    let caches = ["https://good.example/a", "https://good.example/b"];
    let err = refused(&mirrors.run(&fx, &BUILD, &caches));
    // It was replaced.
    assert_eq!(fs::read(data(&fx)).unwrap(), good, "{err}");
    assert!(err.contains("HTTP status 503"), "{err}");
    assert!(err.contains("also wrong"), "{err}");
    assert!(!err.contains(NO_CACHE), "{err}");
}

/// The cache has the package, but not all that it refers to. That refuses nothing, so what
/// happened to the others decides, in every order.
#[test]
fn a_missing_dependency_decides_nothing_in_any_order() {
    let Some((fx, _)) = refusing() else { return };
    let tree = Node::File(b"other\n".to_vec(), false);
    let refs = ["sh", "stdenv"].map(|attr| fx.out_path(attr));
    let cache = fx.base.join("listed");
    let local = fx.out_path("local");
    let refs = refs.each_ref().map(|path| path.as_str());
    publish_with(&cache, &local, &refs, &tree, &fx.trusted, KEY_NAME);
    let answer = |attr: &str, status: &str| {
        let status = format!("status: {status}").into_bytes();
        (format!("/listed/{}", narinfo(&fx, attr)), status)
    };
    let all = ["https://good.example/listed"];
    let with = |more: &[_]| Mirrors::new(&fx, &[("listed", &cache)], more);
    stops(&fx, &with(&[]), &BUILD, &all, "entity not found");
    for attr in ["sh", "stdenv"] {
        goes_on(&fx, &with(&[answer(attr, "503")]), &BUILD, &all);
        let said = "HTTP status 403";
        stops(&fx, &with(&[answer(attr, "403")]), &BUILD, &all, said);
    }
}

/// Each finished build is checked by itself, so what happened to another package says
/// nothing about it.
#[test]
fn a_refusal_for_another_package_does_not_count() {
    let Some(fx) = fixture(COPY) else { return };
    let built = build(&fx);
    assert_eq!(text(&built), "first\n");
    let bad = fx.base.join("bad");
    let tree = Node::File(b"other\n".to_vec(), false);
    let untrusted = SigningKey::from_bytes(&UNTRUSTED);
    fx.publish_to(&bad, "other", &tree, &untrusted, KEY_NAME);
    let busy = format!("/bad/{}", narinfo(&fx, "local"));
    let mirrors = Mirrors::new(&fx, &[("bad", &bad)], &[(busy, b"status: 503".to_vec())]);
    let args = [
        "build",
        ".#other",
        ".#local",
        "--keep-going",
        "--no-link",
        "--print-out-paths",
    ];
    let out = mirrors.run(&fx, &args, &["https://good.example/bad"]);
    let err = refused(&out);
    assert!(err.contains("no valid trusted signature"), "{err}");
    assert_eq!(err.matches(NO_CACHE).count(), 1, "{err}");
    assert_eq!(stdout(&out), stdout(&built));
}
