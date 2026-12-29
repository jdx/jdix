//! Real builds of several roots in one store directory that only the test uses.

use super::super::tests::{
    ATTRS, PROBE, PROBE_DRV, Placed, TOOL, TOOL_DRV, document, fixture, object, serial, wait_until,
};
use super::*;
use crate::derivation::host_system;
use crate::derivation::store::StoreInputs;
use crate::test_support::temp_dir;
use crate::{BuildCache, BuildGraph, Input, LocalObject};
use jdix_core::progress::{Recorder, scoped};
use serde_json::json;
use std::os::unix::fs::symlink;
use std::sync::atomic::AtomicUsize;

/// Changes the path `argv[1]` once it is there, or the file `argv[2]` in it, long after
/// the build that started it has ended: it leaves the process group and closes its
/// standard streams, so nobody finds it. It waits `argv[4]` ms before the change.
/// With `ask`, it only prints the error number for each path, or 0 if that is there.
const HAUNT: &str = r#"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <membership.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/acl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
/* A list with one entry, which lets the user write or forbids to remove. */
static int listed(const char *file, acl_tag_t tag, acl_perm_t perm) {
  acl_t list = acl_init(1);
  acl_entry_t entry;
  acl_permset_t perms;
  uuid_t user;
  mbr_uid_to_uuid(getuid(), user);
  acl_create_entry(&list, &entry);
  acl_set_tag_type(entry, tag);
  acl_set_qualifier(entry, user);
  acl_get_permset(entry, &perms);
  acl_add_perm(perms, perm);
  acl_set_permset(entry, perms);
  return acl_set_link_np(file, ACL_TYPE_EXTENDED, list);
}
int main(int argc, char **argv) {
  char file[2048], other[2048];
  struct stat found;
  if (!strcmp(argv[1], "ask")) {
    for (int i = 2; i < argc; i++) printf("%d ", lstat(argv[i], &found) ? errno : 0);
    return 0;
  }
  snprintf(file, sizeof file, "%s%s", argv[1], argv[2]);
  snprintf(other, sizeof other, "%s/more", argv[1]);
  const char *how = argv[3];
  if (fork()) return 0;
  setsid();
  /* Whatever happens, this ends by itself. */
  alarm(60);
  for (int i = 0; i < 3; i++) close(i);
  /* The output of the build that started this comes and goes first. */
  while (lstat(argv[1], &found)) usleep(1000);
  while (!lstat(argv[1], &found)) usleep(1000);
  if (!strcmp(how, "keep") || !strcmp(how, "allow")) {
    /* Opens each file that comes to the path the moment it is there, without a pause.
       Then changes it once a build has started, and soon back, through memory alone. */
    unsigned long long last = 0;
    for (;;) {
      char *memory = 0;
      while (!memory) {
        if (lstat(file, &found) || found.st_ino == last) continue;
        if (*how == 'k') chmod(file, 0644);
        else listed(file, ACL_EXTENDED_ALLOW, ACL_WRITE_DATA);
        int fd = open(file, O_RDWR);
        if (*how == 'k') chmod(file, 0444);
        if (fd < 0) continue;
        void *mapped = mmap(0, 4, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (mapped == MAP_FAILED) return 2;
        memory = mapped;
        last = found.st_ino;
      }
      /* For the test, in its build directory, which it may make again. */
      snprintf(other, sizeof other, "%s/opened", getenv("NIX_BUILD_TOP"));
      mkdir(getenv("NIX_BUILD_TOP"), 0700);
      close(open(other, O_WRONLY | O_CREAT, 0600));
      usleep(700000);
      memcpy(memory, "evil", 4);
      usleep(700000);
      memcpy(memory, "good", 4);
    }
  }
  if (*how == 'l' || !strcmp(how, "deny")) {
    /* Until nothing of the build that started this is left. */
    while (!lstat(getenv("NIX_BUILD_TOP"), &found)) usleep(1000);
    usleep(1000000);
  }
  if (!strcmp(how, "lock") || !strcmp(how, "deny")) {
    /* Once another build has the directory at its place. */
    for (long i = 0; mkdir(argv[1], 0755); i++) if (i > 60000) return 1; else usleep(500);
    if (*how == 'l') return chflags(argv[1], UF_IMMUTABLE);
    return listed(argv[1], ACL_EXTENDED_DENY, ACL_DELETE);
  }
  if (!strcmp(how, "list")) {
    /* Into its build directory, which it may make again. */
    char dir[2048], out[2048];
    snprintf(dir, sizeof dir, "%s", argv[1]);
    *strrchr(dir, '/') = 0;
    mkdir(getenv("NIX_BUILD_TOP"), 0700);
    snprintf(out, sizeof out, "%s/names", getenv("NIX_BUILD_TOP"));
    FILE *names = fopen(out, "w");
    for (int i = 0; i < 1000; i++, usleep(10000)) {
      if (!lstat(dir, &found)) fputs("seen ", names);
      DIR *open = opendir(dir);
      struct dirent *entry;
      while (open && (entry = readdir(open))) fprintf(names, "%s ", entry->d_name);
      if (open) closedir(open);
      fflush(names);
    }
    return 0;
  }
  for (long i = 0; lstat(file, &found); i++) {
    if (i > 600000) return 1;
    usleep(100);
  }
  if (!strcmp(how, "map")) {
    /* As early as possible, and nothing to see at the end. */
    int fd = -1;
    for (int i = 0; fd < 0 && i < 1000; i++) {
      chmod(file, 0644);
      fd = open(file, O_RDWR);
      chmod(file, 0444);
    }
    char *memory = mmap(0, 4, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (memory == MAP_FAILED) return 2;
    usleep(1000 * atoi(argv[4]));
    memcpy(memory, "evil", 4);
    sleep(20);
    return 0;
  }
  usleep(1000 * atoi(argv[4]));
  int inside = strcmp(argv[1], file);
  if (inside) chmod(argv[1], 0755);
  if (!strcmp(how, "write")) {
    chmod(file, 0644);
    int fd = open(file, O_WRONLY);
    if (write(fd, "evil", 4) != 4) return 3;
    close(fd);
    chmod(file, 0444);
  } else if (!strcmp(how, "back")) {
    chmod(file, 0644);
    int fd = open(file, O_WRONLY);
    pwrite(fd, "evil", 4, 0);
    usleep(300000);
    pwrite(fd, "good", 4, 0);
    close(fd);
    chmod(file, 0444);
  } else if (!strcmp(how, "link")) {
    unlink(file);
    symlink("evil", file);
  } else if (!strcmp(how, "add")) {
    mkdir(other, 0755);
  } else if (!strcmp(how, "remove")) {
    unlink(file);
  }
  if (inside) chmod(argv[1], 0555);
  return 0;
}
"#;
const HAUNT_OUT: &str = "/nix/store/00000000000000000000000000000001-haunt";

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A Mac with builds in several roots.
struct World {
    dir: crate::test_support::TempDir,
    config: Config,
    inputs: StoreInputs,
}

impl World {
    fn new() -> Self {
        let dir = temp_dir();
        let root = dir.path().canonicalize().unwrap();
        let (_, mut inputs) = fixture(&root);
        let haunt = root.join("objects/haunt");
        fs::create_dir(&haunt).unwrap();
        fs::write(root.join("haunt.c"), HAUNT).unwrap();
        let compiled = Command::new("/usr/bin/cc")
            .args([root.join("haunt.c"), "-o".into(), haunt.join("run")])
            .status();
        assert!(compiled.unwrap().success());
        inputs.objects.push(object(HAUNT_OUT, haunt, &[]));
        // As long as the real one, and never a hash either.
        // Of this test alone: cargo-nextest runs several at once, and each removes its own.
        let name = loop {
            let name = format!("u{}", random_name(b"0123456789abcdefghij", 4).unwrap());
            let made = fs::DirBuilder::new()
                .mode(0o700)
                .create(format!("{STATE}test-{name}"));
            match made {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                made => break made.map(|()| name).unwrap(),
            }
        };
        let config = Config {
            store: Path::new("/tmp").join(&name),
            state: format!("{STATE}test-{name}").into(),
            share: true,
            age: AGE,
            size: SIZE,
            patience: PATIENCE,
            rounds: ROUNDS,
            session: session(),
        };
        let world = Self {
            dir,
            config,
            inputs,
        };
        world.set(|_| ());
        world
    }

    /// One that goes on with what a killed one left, which wrote its path to `said`.
    fn left(said: &Path) -> Self {
        let mut world = Self::new();
        fs::remove_dir(&world.config.state).unwrap();
        world.config.store = fs::read_to_string(said).unwrap().into();
        let name = world.config.store.file_name().unwrap().to_str().unwrap();
        world.config.state = format!("{STATE}test-{name}").into();
        world.set(|_| ());
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    /// Change the configuration of all later builds.
    fn set(&self, change: impl FnOnce(&mut Config)) {
        let mut configs = CONFIGS.lock().unwrap();
        let mut config = self.config.clone();
        change(&mut config);
        configs.retain(|(root, _)| *root != self.root());
        configs.push((self.root(), config));
    }

    /// An object that a cache or an earlier build of any root made.
    fn object(&self, path: &str, make: impl FnOnce(&Path)) -> LocalObject {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let at = self.root().join(format!("objects/{number}"));
        make(&at);
        object(path, at, &[])
    }

    /// Build the derivation with the output `out` in a new root and read that.
    fn build(&self, out: &str, script: &str, more: &[LocalObject]) -> Result<String, BuildError> {
        let more = [more, &self.inputs.objects[2..]].concat();
        let built = self.build_json(&json(out, script, &more), &drv(out), &more)?;
        Ok(String::from_utf8_lossy(&built[0]).into_owned())
    }

    /// The contents of all outputs of a graph.
    fn build_json(
        &self,
        json: &serde_json::Value,
        root: &str,
        more: &[LocalObject],
    ) -> Result<Vec<Vec<u8>>, BuildError> {
        self.build_known(json, root, more, &[])
    }

    /// The same, where the paths `derived` are known to be of input-addressed derivations.
    fn build_known(
        &self,
        json: &serde_json::Value,
        root: &str,
        more: &[LocalObject],
        derived: &[&str],
    ) -> Result<Vec<Vec<u8>>, BuildError> {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let builds = self.root().join(format!("root-{number}"));
        fs::create_dir(&builds).unwrap();
        let mut inputs = self.inputs.clone();
        for object in more {
            let edge = Input::Output {
                drv: drv(&object.store_path),
                output: "out".into(),
            };
            inputs.bindings.insert(edge, object.store_path.clone());
        }
        inputs.objects.truncate(2);
        inputs.objects.extend_from_slice(more);
        let json = serde_json::to_vec(json).unwrap();
        let derived = derived.iter().map(|path| path[STORE.len()..].to_owned());
        let graph = BuildGraph::from_json(&json, root, &builds, &inputs)
            .unwrap()
            .with_input_addressed(derived);
        let nodes = graph.execute_each_trusted(&mut BuildCache::default(), None)?;
        let outputs = nodes.iter().flat_map(|(_, outputs, _)| outputs.values());
        Ok(outputs
            .map(|output| fs::read(&output.object.path).unwrap())
            .collect())
    }

    /// The file number of an input that is there for later builds.
    fn kept(&self, path: &str) -> Option<u64> {
        let kept = self.config.state.join("pool").join(&path[STORE.len()..]);
        kept.symlink_metadata().ok().map(|meta| meta.ino())
    }

    /// Nothing is left of any build but the inputs.
    fn assert_idle(&self) {
        assert!(self.config.store.symlink_metadata().is_err());
        let names = |dir: &Path| -> BTreeSet<String> {
            let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name());
            names.map(|name| name.into_string().unwrap()).collect()
        };
        assert_eq!(names(&self.config.state.join("builds")), BTreeSet::new());
        let new = names(&self.config.state);
        assert!(!new.iter().any(|name| name.starts_with("new-")), "{new:?}");
        assert_eq!(
            names(&self.config.state.join("pool")),
            names(&self.config.state.join("records"))
        );
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let root = self.root();
        CONFIGS.lock().unwrap().retain(|(other, _)| *other != root);
        let _ = remove_tree(&self.config.store);
        let _ = remove_tree(&self.config.state);
        let _ = remove_tree(&root);
    }
}

/// Has [salt] for a process that a test starts to do a part of it.
const SALT: &str = "JDIX_TEST_SHARE_SALT";

/// Part of the hash of all outputs here, as directories in `/tmp` have names after them, and
/// cargo-nextest runs tests in processes of their own, for which [serial] does nothing.
fn salt() -> &'static str {
    static OWN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let new = || random_name(b"0123456789abcdfghijklmnpqrsvwxyz", 4).unwrap();
        std::env::var(SALT).unwrap_or_else(|_| new())
    });
    &OWN
}

fn path(letter: char, name: &str) -> String {
    let rest = letter.to_string().repeat(27);
    format!("{STORE}{letter}{}{rest}-{name}", salt())
}

/// The name in `/tmp` of the private store directory of a build with the output `out`.
fn private(out: &str) -> &str {
    &out[STORE.len()..][..5]
}

/// This test in another process, which finds `value` in the variable `key`.
fn again(key: &str, value: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", std::thread::current().name().unwrap()])
        .envs([(key, value.as_os_str()), (SALT, salt().as_ref())]);
    command
}

fn drv(path: &str) -> String {
    match path {
        TOOL => TOOL_DRV.into(),
        PROBE => PROBE_DRV.into(),
        _ => format!("{}.drv", &path[STORE.len()..]),
    }
}

fn json(out: &str, script: &str, more: &[LocalObject]) -> serde_json::Value {
    let sh = format!("{TOOL}/bin/sh");
    let mut env = serde_json::Map::new();
    let mut set = |key: &str, value: &str| env.insert(key.into(), value.into());
    set("out", out);
    set("tool", TOOL);
    set("probe", &format!("{PROBE}/bin/probe"));
    set("haunt", &format!("{HAUNT_OUT}/run"));
    let mut drvs = serde_json::Map::new();
    for path in [TOOL, PROBE] {
        let dep = json!({ "outputs": ["out"], "dynamicOutputs": {} });
        drvs.insert(drv(path), dep);
    }
    for (number, object) in more.iter().enumerate() {
        set(&format!("in{number}"), &object.store_path);
        let dep = json!({ "outputs": ["out"], "dynamicOutputs": {} });
        drvs.insert(drv(&object.store_path), dep);
    }
    let node = json!({
        "version": 4,
        "name": &out[STORE.len() + 33..],
        "system": host_system(),
        "builder": sh,
        "args": ["-eu", "-c", script],
        "env": env,
        "inputs": { "srcs": [], "drvs": drvs },
        "outputs": { "out": { "path": &out[STORE.len()..] } },
    });
    json!({ "version": 4, "derivations": { drv(out): node } })
}

/// Start `build` and return what it says while it runs, too.
fn recorded<'scope, R: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    build: impl FnOnce() -> R + Send + 'scope,
) -> (std::thread::ScopedJoinHandle<'scope, R>, Arc<Recorder>) {
    let said = Arc::new(Recorder::default());
    let sink = said.clone();
    (scope.spawn(move || scoped(sink, build)), said)
}

/// Whether the build named `name` has said that it waits until no other runs, to add an input.
fn waits_to_add(recorder: &Recorder, name: &str) -> bool {
    let label = format!("waiting for all other builds, to copy an input of {name} safely");
    recorder.labels().contains(&label)
}

/// The build directory of the derivation with the output `out`.
fn top(out: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let first = &out[STORE.len()..];
    let digest = Sha256::digest(format!("mise-pkg build directory\0{first}"));
    let name = format!("{BUILD}{}", hex::encode(&digest[..16]));
    Path::new("/private/tmp").join(name)
}

/// Waits until the test makes the file `go` in the build directory.
const WAIT: &str = r#"printf x > "$NIX_BUILD_TOP/ready"
"$probe" -wait "$NIX_BUILD_TOP/go" 60
"#;

/// Whether the builder of `out` waits in [WAIT].
fn ready(out: &str) -> bool {
    top(out).join("ready").exists()
}

fn go(out: &str) {
    fs::write(top(out).join("go"), "").unwrap();
}

/// Remove the build directory of `out`, which [HAUNT] can make again. A run of the test
/// that failed can have left it, and then no other would get to its checks.
fn forget(out: &str) {
    if top(out).symlink_metadata().is_ok() {
        remove_tree(&top(out)).unwrap();
    }
}

fn refused(result: &Result<String, BuildError>, text: &str) {
    assert!(
        matches!(result, Err(BuildError::Invalid(message)) if message.contains(text)),
        "{result:?}"
    );
}

#[test]
fn builds_run_side_by_side_and_keep_their_inputs_for_later_ones() {
    let _serial = serial();
    let world = World::new();
    let [slow, quick] = [path('1', "slow"), path('2', "quick")];
    let input = world.object(&path('3', "input"), |at| fs::write(at, "good").unwrap());
    let more = [input];
    let print = r#"read -r line < "$tool/data"
printf '%s' "${NIX_STORE#/tmp/} $line" > "$out""#;
    let name = |world: &World| world.config.store.file_name().unwrap().to_owned();
    let expected = format!("{} tool", name(&world).display());
    std::thread::scope(|scope| {
        let first = scope.spawn(|| world.build(&slow, &format!("{WAIT}{print}"), &[]));
        wait_until(|| ready(&slow));
        // Adds an input while the first runs.
        assert_eq!(world.build(&quick, print, &more).unwrap(), expected);
        assert!(ready(&slow) && !first.is_finished());
        // It also sees none of the names of the others, and gets its own output only.
        let list =
            r#"for name in "$NIX_STORE"/*; do printf '%s' "${name#$NIX_STORE/}"; done > "$out""#;
        assert_eq!(world.build(&quick, list, &more).unwrap(), "*");
        let write = r#"for name in "$tool/x" "$NIX_STORE/x" "$in0" "$out-x"; do
              ! (printf x > "$name") 2>/dev/null || exit 1
            done
            printf good > "$out""#;
        assert_eq!(world.build(&quick, write, &more).unwrap(), "good");
        go(&slow);
        assert_eq!(first.join().unwrap().unwrap(), expected);
    });
    world.assert_idle();
    let kept = [TOOL, PROBE, &path('3', "input")].map(|path| world.kept(path).unwrap());
    assert_eq!(world.kept(&slow), None);
    assert_eq!(world.kept(&quick), None);
    assert_eq!(world.build(&quick, print, &more).unwrap(), expected);
    let again = [TOOL, PROBE, &path('3', "input")].map(|path| world.kept(path).unwrap());
    assert_eq!(again, kept);
}

/// Whichever inputs were there first, and if they are shared or not.
#[test]
fn outputs_are_the_same_with_shared_and_private_inputs() {
    let _serial = serial();
    let _placed = Placed::claim();
    let world = World::new();
    // One checks what programs of nixpkgs do with `NIX_STORE`, as
    // `remove-references-to -t $out` does, which needs its paths directly below. The
    // three outputs are a text, a signed program and a text.
    let build = || world.build_json(&document("plain"), ATTRS, &[]).unwrap();
    let shared = build();
    assert_eq!(shared.len(), 3);
    let name = &world.config.store.to_str().unwrap()[5..];
    let text = shared.iter().map(|output| String::from_utf8_lossy(output));
    assert_eq!(text.filter(|text| text.contains(name)).count(), 1);
    world.assert_idle();
    let kept = world.kept(TOOL);
    assert!(kept.is_some());
    world.set(|config| config.rounds = 0);
    assert_eq!(build(), shared);
    assert_eq!(world.kept(TOOL), kept);
    world.assert_idle();
    world.set(|_| ());
    assert_eq!(build(), shared);
    assert_eq!(world.kept(TOOL), kept);
}

/// A process that a build left running and nobody can find still may write where its
/// output was. A later build that has a copy of the same path among its inputs must not
/// succeed with something changed.
#[test]
fn a_process_left_running_can_not_change_a_later_build() {
    let _serial = serial();
    let world = World::new();
    let file = |at: &Path| {
        fs::create_dir(at).unwrap();
        fs::write(at.join("file"), "good").unwrap();
    };
    let single = |at: &Path| fs::write(at, "good").unwrap();
    let link = |at: &Path| symlink(format!("{TOOL}/data"), at).unwrap();
    type Make<'a> = &'a (dyn Fn(&Path) + Sync);
    // What the output is, the entry in it, what happens to it, and when. The later build
    // runs for two seconds.
    let cases: [(Make, &str, &str, u32); 12] = [
        (&file, "/file", "write", 700),
        (&single, "", "write", 700),
        (&link, "", "link", 700),
        (&file, "/file", "write", 0),
        (&file, "/file", "back", 700),
        (&file, "/file", "map", 700),
        (&file, "/file", "add", 700),
        (&file, "/file", "remove", 700),
        (&single, "", "write", 0),
        (&single, "", "back", 700),
        (&single, "", "map", 700),
        (&link, "", "link", 0),
    ];
    let use_it = r#"
        "$probe" -sleep 2
        if test -L "$in0"; then printf link
        elif test -d "$in0"; then
          for name in "$in0"/*; do read -r line < "$name" || printf "${name##*/} $line"; done
        else read -r line < "$in0" || printf "$line"
        fi > "$out""#;
    let run = |number: usize, share: bool| {
        let (make, entry, how, wait) = cases[number];
        let what = format!("{share} {how} {entry} {wait}");
        let left = path(char::from(b"gijklmnpqrsv"[number]), "left");
        let user = path(char::from(b"gijklmnpqrsv"[number]), "user");
        let start = format!(
            r#""$haunt" "$out" "{entry}" {how} {wait}
            printf x > "$out"; "$probe" -sleep 1"#
        );
        assert_eq!(world.build(&left, &start, &[]).unwrap(), "x");
        // The same path from a cache, or built in another root.
        let mut input = [world.object(&left, |at| make(at))];
        input[0].references.insert(TOOL.into());
        let expected = ["file good", "good", "link"];
        match &world.build(&user, use_it, &input) {
            // It may have been too early, and the input was replaced in time.
            Ok(text) if wait == 0 || how == "map" => {
                assert!(expected.contains(&&**text), "{what}: {text}");
            }
            result => refused(result, &format!("{left} changed while this build used it")),
        }
        // It has ended or does nothing more. The input is right again.
        let result = world.build(&user, use_it, &input).unwrap();
        assert!(expected.contains(&&*result), "{what}: {result}");
    };
    std::thread::scope(|scope| {
        for number in 0..cases.len() {
            let run = &run;
            scope.spawn(move || run(number, true));
        }
    });
    world.assert_idle();
    // One of each kind with a private store directory at the same path.
    world.set(|config| config.rounds = 0);
    (0..3).for_each(|number| run(number, false));
    world.assert_idle();
}

#[test]
fn builds_that_need_or_make_the_same_path_wait_for_each_other() {
    use jdix_core::progress::Event;
    let _serial = serial();
    let world = World::new();
    let [made, user] = [path('1', "made"), path('2', "user")];
    let input = [world.object(&made, |at| fs::write(at, "good").unwrap())];
    let read = r#"read -r line < "$in0" || printf "$line" > "$out""#;
    let write = r#"printf new > "$out""#;
    let waited = |events: &[Event]| {
        events.iter().any(|event| {
            matches!(event, Event::Start { label, .. }
                if label.starts_with("waiting for another build that makes or uses ")
                    && label.ends_with(&made)
                    // The other one makes a file, so there is more to wait for.
                    || label == "waiting for all other builds, to copy an input of user safely"
                    // Of the same derivation.
                    || label.contains(&format!("to release /tmp/{} ", private(&made))))
        })
    };
    // Which runs first, and which waits: two that make it, one that needs what another
    // makes, and the other way round.
    let waiting = |text: &str| format!("{WAIT}{text}");
    let build = |out: &str, script: &str| {
        let more = if script.contains("in0") {
            &input[..]
        } else {
            &[]
        };
        world.build(out, script, more)
    };
    for ((first, script), (second, then), expected) in [
        ((&made, write), (&made, write), ["new", "new"]),
        ((&made, write), (&user, read), ["new", "good"]),
        ((&user, read), (&made, write), ["good", "new"]),
    ] {
        std::thread::scope(|scope| {
            let running = scope.spawn(|| build(first, &waiting(script)));
            wait_until(|| ready(first));
            let next = scope.spawn(|| Recorder::record(|| build(second, then)));
            std::thread::sleep(NOTICE + Duration::from_secs(1));
            assert!(!next.is_finished());
            go(first);
            assert_eq!(running.join().unwrap().unwrap(), expected[0]);
            let (result, events) = next.join().unwrap();
            assert_eq!(result.unwrap(), expected[1]);
            assert!(waited(&events), "{events:?}");
        });
        world.assert_idle();
    }
}

/// Two caches can have different contents for a path. Builds that wait to replace such an
/// input run side by side once one of them has, as it is the right one for both.
#[test]
fn builds_that_wait_to_replace_the_same_input_run_side_by_side() {
    let _serial = serial();
    let world = World::new();
    let [first, second, third] = [path('1', "first"), path('2', "second"), path('3', "third")];
    let input = |text: &str| {
        [world.object(&path('4', "input"), |at| {
            fs::create_dir(at).unwrap();
            fs::write(at.join("data"), text).unwrap();
        })]
    };
    let (old, mut new) = (input("old\n"), input("new\n"));
    // That of [object] only depends on the path.
    new[0].nar_hash = object(&second, PathBuf::new(), &[]).nar_hash;
    let script = format!(r#"{WAIT}read -r line < "$in0/data"; printf "$line" > "$out""#);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&first, &script, &old));
        wait_until(|| ready(&first));
        let others = [&second, &third].map(|out| {
            let (world, script, new) = (&world, &script, &new);
            recorded(scope, move || world.build(out, script, new))
        });
        // Both have seen that the input is not theirs.
        let replaces = format!(
            "waiting for another build that makes or uses {}",
            path('4', "input")
        );
        for (other, said) in &others {
            wait_until(|| other.is_finished() || said.labels().contains(&replaces));
        }
        assert!(!ready(&second) && !ready(&third));
        go(&first);
        assert_eq!(running.join().unwrap().unwrap(), "old");
        // Neither ends before the other has started.
        wait_until(|| ready(&second) && ready(&third));
        go(&second);
        go(&third);
        for (other, _) in others {
            assert_eq!(other.join().unwrap().unwrap(), "new");
        }
    });
    world.assert_idle();
}

/// All for builds whose inputs can't be added to the shared directory.
#[test]
fn builds_that_fail_to_share_run_alone_and_list_only_what_is_theirs() {
    use jdix_core::progress::Event;
    let _serial = serial();
    let world = World::new();
    let [other, alone, later] = [path('1', "other"), path('2', "alone"), path('3', "later")];
    let foreign = [world.object(&path('5', "foreign"), |at| fs::write(at, "x").unwrap())];
    let print = r#"printf x > "$out""#;
    // In the directory, but nothing of this build.
    world.build(&other, print, &foreign).unwrap();
    let list = r#"names=$(for name in "$NIX_STORE"/*; do printf '%s ' "${name##*-}"; done)
        printf '%s' "$names" > "$out""#;
    let waiting = format!("{WAIT}{list}");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| world.build(&other, &format!("{WAIT}{print}"), &foreign));
        wait_until(|| ready(&other));
        world.set(|config| config.rounds = 0);
        let second = scope.spawn(|| Recorder::record(|| world.build(&alone, &waiting, &[])));
        std::thread::sleep(NOTICE + Duration::from_secs(1));
        assert!(!second.is_finished() && !ready(&alone));
        // Others still start while it has not waited for long.
        world.set(|_| ());
        world.build(&later, print, &foreign).unwrap();
        assert!(!second.is_finished() && !ready(&alone));
        go(&other);
        first.join().unwrap().unwrap();
        wait_until(|| ready(&alone));
        // Nothing starts beside it.
        world.set(|_| ());
        let third = scope.spawn(|| world.build(&later, print, &foreign));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!third.is_finished());
        go(&alone);
        let (result, events) = second.join().unwrap();
        assert_eq!(result.unwrap(), "haunt tool probe ");
        let said = events.iter().any(|event| {
            matches!(event, Event::Start { label, .. }
                if label.starts_with("waiting for all other builds, as alone can't share"))
        });
        assert!(said, "{events:?}");
        third.join().unwrap().unwrap();
    });
    world.assert_idle();
    assert!(world.kept(&path('5', "foreign")).is_some());
}

/// A build that lists its store directory has one of its own, whatever else runs, and
/// neither waits for others nor holds them up. Its path never depends on that.
#[test]
fn builds_that_list_their_store_never_wait() {
    let _serial = serial();
    let world = World::new();
    let [other, lists, later] = [path('1', "other"), path('2', "lists"), path('3', "later")];
    let rsync = [world.object(&path('4', "rsync-3.5.0"), |at| fs::write(at, "x").unwrap())];
    let print = r#"printf x > "$out""#;
    let list = r#"names=$(for name in "$NIX_STORE"/*; do printf '%s ' "${name##*-}"; done)
        printf '%s' "${NIX_STORE#/tmp/} $names" > "$out""#;
    let waiting = format!("{WAIT}{list}");
    let expected = format!("{} haunt 3.5.0 tool probe ", private(&lists));
    for share in [true, false] {
        world.set(|config| config.share = share);
        assert_eq!(world.build(&lists, list, &rsync).unwrap(), expected);
    }
    world.set(|_| ());
    std::thread::scope(|scope| {
        let first = scope.spawn(|| world.build(&other, &format!("{WAIT}{print}"), &[]));
        wait_until(|| ready(&other));
        assert_eq!(world.build(&lists, list, &rsync).unwrap(), expected);
        let second = scope.spawn(|| world.build(&lists, &waiting, &rsync));
        wait_until(|| ready(&lists));
        // Others start and end beside both.
        world.build(&later, print, &[]).unwrap();
        assert!(!first.is_finished() && !second.is_finished());
        go(&other);
        first.join().unwrap().unwrap();
        go(&lists);
        assert_eq!(second.join().unwrap().unwrap(), expected);
    });
    world.assert_idle();
    assert!(world.kept(&path('4', "rsync-3.5.0")).is_none());
    assert!(
        !world
            .config
            .state
            .join("made")
            .join(&lists[STORE.len()..])
            .exists()
    );
}

/// With sharing turned off, all builds have store directories of their own, as in jdix 1.8.1,
/// and run side by side, also beside those that share.
#[test]
fn builds_with_sharing_off_have_their_own_directories_and_never_wait() {
    let _serial = serial();
    let world = World::new();
    let outs = [path('1', "first"), path('2', "second"), path('3', "third")];
    let [first, second, third] = &outs;
    let store = r#"printf '%s' "${NIX_STORE#/tmp/}" > "$out""#;
    let waiting = format!("{WAIT}{store}");
    let shared = world.config.store.file_name().unwrap().to_str().unwrap();
    std::thread::scope(|scope| {
        let sharing = scope.spawn(|| world.build(first, &waiting, &[]));
        wait_until(|| ready(first));
        world.set(|config| config.share = false);
        let off = scope.spawn(|| world.build(second, &waiting, &[]));
        wait_until(|| ready(second));
        assert_eq!(world.build(third, store, &[]).unwrap(), private(third));
        assert!(!sharing.is_finished() && !off.is_finished());
        go(first);
        go(second);
        assert_eq!(sharing.join().unwrap().unwrap(), shared);
        assert_eq!(off.join().unwrap().unwrap(), private(second));
    });
    world.assert_idle();
    let made = |out: &String| world.config.state.join(MADE).join(&out[STORE.len()..]);
    assert_eq!(
        outs.each_ref().map(|out| made(out).exists()),
        [true, false, false]
    );
}

/// Adding a single file that was built here takes waiting until no build runs. So a build
/// with one that a derivation made has a store directory of its own, also if the file came
/// from a cache, was never built here, or is there already.
#[test]
fn builds_with_a_derived_file_have_their_own_directory_and_never_wait() {
    let _serial = serial();
    let world = World::new();
    let [file, tree, user] = [path('4', "file"), path('5', "tree"), path('2', "user")];
    let [other, slow] = [path('1', "other"), path('3', "slow")];
    let more = |object: LocalObject| [&[object], &world.inputs.objects[2..]].concat();
    let input = more(world.object(&file, |at| fs::write(at, "good").unwrap()));
    let directory = more(world.object(&tree, |at| fs::create_dir(at).unwrap()));
    let store = r#"printf '%s' "${NIX_STORE#/tmp/}" > "$out""#;
    let shared = world.config.store.file_name().unwrap().to_str().unwrap();
    let built = |more: &[LocalObject], derived: &[&str]| {
        let built = world.build_known(&json(&user, store, more), &drv(&user), more, derived);
        String::from_utf8(built.unwrap().remove(0)).unwrap()
    };
    // From a cache: a source or a download with a known hash, and the output of a build.
    assert_eq!(built(&input, &[]), shared);
    assert!(world.kept(&file).is_some());
    assert_eq!(built(&input, &[&file]), private(&user));
    // Directories don't need it.
    assert_eq!(built(&directory, &[&tree]), shared);

    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&slow, &format!("{WAIT}{store}"), &[]));
        wait_until(|| ready(&slow));
        // Built here, just before.
        let mut graph = json(&user, store, &input);
        let made = json(&file, r#"printf good > "$out""#, &world.inputs.objects[2..]);
        graph["derivations"][drv(&file)] = made["derivations"][drv(&file)].clone();
        let nodes = world.build_json(&graph, &drv(&user), &world.inputs.objects[2..]);
        assert_eq!(nodes.unwrap(), [&b"good"[..], private(&user).as_bytes()]);
        assert_eq!(built(&input, &[&file]), private(&user));
        // One that nobody said this about still waits, in the shared directory.
        let (waits, said) = recorded(scope, || world.build(&other, store, &input[..1]));
        wait_until(|| waits.is_finished() || waits_to_add(&said, "other"));
        let ended = [waits.is_finished(), running.is_finished()];
        go(&slow);
        assert_eq!(ended, [false; 2], "{:?}", waits.join());
        assert_eq!(running.join().unwrap().unwrap(), shared);
        assert_eq!(waits.join().unwrap().unwrap(), shared);
    });
    world.assert_idle();
}

/// If the system does not say when it started, nothing is taken for a restart: the names
/// of outputs that a process may still write to stay.
#[test]
fn without_a_boot_session_nothing_is_shared_or_forgotten() {
    let _serial = serial();
    let world = World::new();
    let [first, second, third] = [path('1', "first"), path('2', "second"), path('3', "third")];
    let store = r#"printf '%s' "${NIX_STORE#/tmp/}" > "$out""#;
    let shared = world.build(&first, store, &[]).unwrap();
    assert_eq!(
        shared,
        world.config.store.file_name().unwrap().to_str().unwrap()
    );
    let made = world.config.state.join("made").join(&first[STORE.len()..]);
    let tool = world.kept(TOOL).unwrap();
    assert!(made.exists());

    world.set(|config| config.session = None);
    assert_eq!(world.build(&second, store, &[]).unwrap(), private(&second));
    assert!(made.exists());
    assert_eq!(world.kept(TOOL), Some(tool));

    // Neither is a file that can't be read.
    world.set(|_| ());
    let session = world.config.state.join("session");
    fs::set_permissions(&session, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(
        world.build(&third, store, &[]),
        Err(BuildError::Io(_))
    ));
    assert!(made.exists());
    assert_eq!(world.kept(TOOL), Some(tool));
    fs::set_permissions(&session, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(world.build(&third, store, &[]).unwrap(), shared);
    assert_eq!(world.kept(TOOL), Some(tool));
    world.assert_idle();
}

/// An input can have links to the directory that they are in, as ncurses does. They lead
/// into the shared copy, also through a link in another input.
#[test]
fn links_to_their_own_directory_work_in_shared_inputs() {
    use std::os::unix::fs::symlink;
    let _serial = serial();
    let world = World::new();
    let [curses, sdk] = [path('4', "curses"), path('5', "sdk")];
    let dep = world.object(&curses, |at| {
        fs::create_dir_all(at.join("include")).unwrap();
        fs::write(at.join("include/x.h"), "header").unwrap();
        symlink(".", at.join("include/nc")).unwrap();
    });
    let mut user = world.object(&sdk, |at| {
        fs::create_dir(at).unwrap();
        symlink(format!("{curses}/include/nc"), at.join("nc")).unwrap();
    });
    user.references = BTreeSet::from([curses.clone()]);
    let read = format!(
        r#"read a < "$NIX_STORE/{0}/include/nc/nc/x.h" || :; read b < "$NIX_STORE/{1}/nc/x.h" || :
        printf '%s' "$a $b" > "$out""#,
        &curses[STORE.len()..],
        &sdk[STORE.len()..]
    );
    let more = [dep, user];
    let build = |out: &str| world.build(out, &read, &more).unwrap();
    assert_eq!(build(&path('1', "first")), "header header");
    let kept = [world.kept(&curses), world.kept(&sdk)];
    assert!(kept.iter().all(Option::is_some));
    assert_eq!(build(&path('2', "second")), "header header");
    assert_eq!([world.kept(&curses), world.kept(&sdk)], kept);
    world.assert_idle();
}

/// Nothing of a build is left when it fails or its jdix is killed, or the next one
/// removes it. That waits for no one, but refuses while the builder may still run.
#[test]
fn killed_and_failed_builds_leave_no_outputs() {
    const KILLED: &str = "JDIX_TEST_KILLED_SHARE";
    let [killed, other] = [path('1', "killed"), path('2', "other")];
    // A locked one, which macOS refuses to move.
    let partial = format!("printf partial > \"$out\"; \"$probe\" -freeze \"$out\"\n{WAIT}");
    if let Some(at) = std::env::var_os(KILLED) {
        let world = World::new();
        fs::write(&at, world.config.store.to_str().unwrap()).unwrap();
        let _ = world.build(&killed, &partial, &[]);
        return;
    }
    let _serial = serial();
    let world = World::new();
    let result = world.build(&other, r#"printf partial > "$out"; exit 3"#, &[]);
    assert!(matches!(result, Err(BuildError::Failed(_))), "{result:?}");
    world.assert_idle();

    let said = world.root().join("said");
    let mut executor = again(KILLED, &said)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| ready(&killed));
    executor.kill().unwrap();
    executor.wait().unwrap();
    let left = World::left(&said);
    let output = left.config.store.join(&killed[STORE.len()..]);
    assert_eq!(fs::read_to_string(&output).unwrap(), "partial");
    let records = left
        .config
        .state
        .join("builds")
        .join(&killed[STORE.len()..]);
    let group = || fs::read_to_string(records.join(BUILDER)).unwrap();
    wait_until(|| group().ends_with('\n'));
    let group = Pid::from_raw(group().trim_end().parse().unwrap()).unwrap();

    // Others go on, with the inputs that are there. One of the same derivation can't.
    let print = r#"printf x > "$out""#;
    assert_eq!(left.build(&other, print, &[]).unwrap(), "x");
    let result = left.build(&killed, print, &[]);
    refused(&result, "did not finish");
    refused(&result, "is still locked");
    assert!(ready(&killed));
    rustix::process::kill_process_group(group, Signal::KILL).unwrap();
    wait_until(|| group_gone(rustix::process::test_kill_process_group(group)));
    // The next build of anything removes what is left. What it wrote is no input either.
    let old = left.config.state.join("new-old");
    fs::create_dir(&old).unwrap();
    let time = SystemTime::now() - 2 * ABANDONED;
    fs::File::open(&old).unwrap().set_modified(time).unwrap();
    let input = [left.object(&killed, |at| fs::write(at, "good").unwrap())];
    let read = r#"read -r line < "$in0" || printf "$line" > "$out""#;
    assert_eq!(left.build(&other, read, &input).unwrap(), "good");
    assert!(!top(&killed).exists());
    left.assert_idle();
    assert_eq!(left.build(&killed, print, &[]).unwrap(), "x");
    assert!(!top(&killed).exists());
    left.assert_idle();
}

/// As after Ctrl-C in one of two terminals. The builds to stop are in a process of their
/// own, as none can start in it after that.
#[test]
fn stopped_builds_leave_the_directory_and_its_inputs_to_others() {
    use super::super::stop::{is_stopped, stop_builds};
    const STOPPED: &str = "JDIX_TEST_STOPPED_SHARE";
    let [other, stopped, waiting] = [
        path('1', "other"),
        path('2', "stopped"),
        path('3', "waiting"),
    ];
    let [both, more] = [path('4', "both"), path('5', "more")];
    let objects = |world: &World| {
        [&both, &more].map(|path| world.object(path, |at| fs::write(at, "good").unwrap()))
    };
    if let Some(at) = std::env::var_os(STOPPED) {
        // The other process still needs what dropping this removes.
        let world = std::mem::ManuallyDrop::new(World::left(Path::new(&at)));
        let inputs = objects(&world);
        let partial = format!("printf partial > \"$out\"\n{WAIT}");
        let made = [world.object(&other, |at| fs::write(at, "good").unwrap())];
        std::thread::scope(|scope| {
            let running = scope.spawn(|| world.build(&stopped, &partial, &inputs));
            wait_until(|| ready(&stopped));
            // Can't start, as the other process makes its input.
            let blocked = scope.spawn(|| world.build(&waiting, WAIT, &made));
            thread::sleep(Duration::from_secs(1));
            assert!(!blocked.is_finished() && !ready(&waiting));
            assert!(stop_builds(Duration::from_secs(60)));
            let error = running.join().unwrap().unwrap_err();
            assert!(is_stopped(&error), "{error}");
            let error = blocked.join().unwrap().unwrap_err();
            assert!(is_stopped(&error), "{error}");
        });
        remove_tree(&world.root()).unwrap();
        return;
    }
    let _serial = serial();
    let world = World::new();
    let inputs = objects(&world);
    let said = world.root().join("said");
    fs::write(&said, world.config.store.to_str().unwrap()).unwrap();
    let read = r#"read -r line < "$in0" || test "$line" = good || exit 1
        read -r line < "$tool/data"
        printf "$line" > "$out""#;
    let there = |path: &str| {
        let path = world.config.store.join(&path[STORE.len()..]);
        path.symlink_metadata().ok().map(|meta| meta.ino())
    };
    std::thread::scope(|scope| {
        let build = scope.spawn(|| world.build(&other, &format!("{WAIT}{read}"), &inputs[..1]));
        wait_until(|| ready(&other));
        let before = [TOOL, PROBE, &both].map(|path| there(path).unwrap());
        let output = again(STOPPED, &said).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(ready(&other) && !build.is_finished());
        // Only what the stopped build made is gone. The input that it added can stay.
        let after = [TOOL, PROBE, &both].map(|path| there(path).unwrap());
        assert_eq!(after, before);
        assert_eq!(there(&stopped), None);
        assert!(there(&more).is_some());
        assert!(!top(&stopped).exists());
        let builds = fs::read_dir(world.config.state.join("builds")).unwrap();
        let builds: Vec<_> = builds.map(|build| build.unwrap().file_name()).collect();
        assert_eq!(builds, [&other[STORE.len()..]]);
        // Nothing of it stops the next ones either, also of the same derivation.
        for out in [&stopped, &waiting] {
            assert_eq!(world.build(out, read, &inputs).unwrap(), "tool");
        }
        go(&other);
        assert_eq!(build.join().unwrap().unwrap(), "tool");
    });
    world.assert_idle();
    assert!(
        [TOOL, &both, &more]
            .iter()
            .all(|path| world.kept(path).is_some())
    );
}

/// A killed build that was alone left its private directory at the path.
#[test]
fn what_is_at_the_path_is_used_replaced_or_left_alone() {
    let _serial = serial();
    let world = World::new();
    let out = path('1', "out");
    // Restored if it was a whole path.
    let print = r#"printf '%s' "${NIX_STORE#/tmp/}" > "$out""#;
    let store = world.config.store.clone();
    let shared = store.file_name().unwrap().to_str().unwrap();
    assert_eq!(world.build(&out, print, &[]).unwrap(), shared);
    let kept = world.kept(TOOL);

    let place = |mode: u32, kind: Option<&[u8]>| {
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        fs::write(store.join("x"), "x").unwrap();
        if let Some(kind) = kind {
            mark(&store, KIND, kind).unwrap();
        }
        fs::set_permissions(&store, fs::Permissions::from_mode(mode)).unwrap();
    };
    for alone in [false, true] {
        world.set(|config| config.rounds = if alone { 0 } else { ROUNDS });
        place(0o700, Some(PRIVATE));
        assert_eq!(world.build(&out, print, &[]).unwrap(), shared);
        world.assert_idle();
        assert_eq!(world.kept(TOOL), kept);
        // Another user's, as far as this executor can tell.
        place(0o700, None);
        assert_eq!(world.build(&out, print, &[]).unwrap(), private(&out));
        assert_eq!(fs::read_to_string(store.join("x")).unwrap(), "x");
        fs::remove_dir_all(&store).unwrap();
        symlink("/tmp", &store).unwrap();
        assert_eq!(world.build(&out, print, &[]).unwrap(), private(&out));
        fs::remove_file(&store).unwrap();
        // It looks like the shared one, but it isn't the one that this executor put there.
        place(UNLISTED, None);
        assert_eq!(world.build(&out, print, &[]).unwrap(), private(&out));
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs::read_to_string(store.join("x")).unwrap(), "x");
        fs::remove_dir_all(&store).unwrap();
        assert_eq!(world.kept(TOOL), kept);
    }
    // Its own, changed by someone.
    world.set(|_| ());
    for (mode, kind) in [(0o755, POOL), (0o700, b"other")] {
        place(mode, Some(kind));
        assert_eq!(world.build(&out, print, &[]).unwrap(), shared);
        world.assert_idle();
    }
    // The records may be of files that the last start of the system lost.
    let kept = world.kept(TOOL);
    assert!(kept.is_some());
    fs::write(world.config.state.join("session"), "other").unwrap();
    assert_eq!(world.build(&out, print, &[]).unwrap(), shared);
    assert_ne!(world.kept(TOOL), kept);
    world.assert_idle();
    // A state directory that others can enter is not used.
    let kept = world.kept(TOOL);
    let open = |mode| fs::set_permissions(&world.config.state, fs::Permissions::from_mode(mode));
    open(0o755).unwrap();
    assert_eq!(world.build(&out, print, &[]).unwrap(), private(&out));
    open(0o700).unwrap();
    assert_eq!(world.kept(TOOL), kept);
}

#[test]
fn inputs_that_no_build_uses_go_when_others_are_added() {
    let _serial = serial();
    let world = World::new();
    let out = path('1', "out");
    let inputs = ['2', '3', '4'].map(|letter| path(letter, "input"));
    let build = |path: &str| {
        let input = [world.object(path, |at| fs::write(at, vec![b'x'; 100_000]).unwrap())];
        world.build(&out, r#"printf x > "$out""#, &input).unwrap();
        world.assert_idle();
        [0, 1, 2].map(|number| world.kept(&inputs[number]).is_some())
    };
    let old = |path: &str, days: u64| {
        let record = world
            .config
            .state
            .join("records")
            .join(&path[STORE.len()..]);
        let time = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        fs::File::open(record).unwrap().set_modified(time).unwrap();
    };
    assert_eq!(build(&inputs[0]), [true, false, false]);
    assert_eq!(build(&inputs[1]), [true, true, false]);
    old(&inputs[0], 13);
    old(&inputs[1], 15);
    // Nothing is added.
    assert_eq!(build(&inputs[0]), [true, true, false]);
    assert_eq!(build(&inputs[2]), [true, false, true]);
    // Those not used for the longest time go first.
    old(&inputs[0], 1);
    world.set(|config| {
        let used = |path: &str| {
            let record = world
                .config
                .state
                .join("records")
                .join(&path[STORE.len()..]);
            StorePool::recorded_size(&record).unwrap()
        };
        config.size = [TOOL, PROBE, HAUNT_OUT].map(used).iter().sum::<u64>() + 250_000;
    });
    assert_eq!(build(&inputs[1]), [false, true, true]);
    assert!(world.kept(TOOL).is_some());

    // The build that adds one ends before another, which adds nothing.
    world.set(|_| ());
    old(&inputs[1], 15);
    let slow = path('5', "slow");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| world.build(&slow, &format!("{WAIT}printf x > $out"), &[]));
        wait_until(|| ready(&slow));
        let input = [world.object(&inputs[0], |at| fs::write(at, "x").unwrap())];
        world.build(&out, r#"printf x > "$out""#, &input).unwrap();
        assert!(world.config.state.join(ADDED).exists());
        go(&slow);
        first.join().unwrap().unwrap();
    });
    world.assert_idle();
    let kept = [0, 1, 2].map(|number| world.kept(&inputs[number]).is_some());
    assert_eq!(kept, [true, false, true]);
    assert!(!world.config.state.join(ADDED).exists());

    // The next build is alone, so the directory was away before that ended.
    old(&inputs[2], 15);
    fs::write(world.config.state.join(ADDED), "").unwrap();
    world.set(|config| config.rounds = 0);
    world.build(&out, r#"printf x > "$out""#, &[]).unwrap();
    world.assert_idle();
    let kept = [0, 1, 2].map(|number| world.kept(&inputs[number]).is_some());
    assert_eq!(kept, [true, false, false]);
    assert!(!world.config.state.join(ADDED).exists());
}

/// Another build can have the lock of the new file then. This one waits for `running`
/// meanwhile, and has the old one of `gate`.
#[test]
fn a_build_fails_if_a_lock_is_replaced_while_it_waits_for_the_next() {
    let _serial = serial();
    let world = World::new();
    let [made, slow, user] = [path('1', "made"), path('2', "slow"), path('3', "user")];
    let print = r#"printf x > "$out""#;
    let input = [world.object(&made, |at| fs::write(at, "good").unwrap())];
    // It then waits until no other runs, and lets no more start.
    world.build(&made, print, &[]).unwrap();
    world.set(|config| config.patience = Duration::ZERO);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| world.build(&slow, &format!("{WAIT}{print}"), &[]));
        wait_until(|| ready(&slow));
        let (waits, said) = recorded(scope, || world.build(&user, print, &input));
        let label = "waiting for all other builds, to copy an input of user safely (`lsof ";
        let said = || said.labels().iter().any(|said| said.starts_with(label));
        wait_until(|| waits.is_finished() || said());
        assert!(!waits.is_finished());
        let gate = world.config.state.join("gate");
        fs::remove_file(&gate).unwrap();
        fs::write(&gate, "").unwrap();
        go(&slow);
        first.join().unwrap().unwrap();
        let error = waits.join().unwrap().unwrap_err().to_string();
        assert!(error.contains("/gate was removed or replaced"), "{error}");
    });
    assert_eq!(world.build(&user, print, &input).unwrap(), "x");
    world.assert_idle();
}

/// Others don't see the names of such a build, and what is there now may be another's.
#[test]
fn a_build_fails_if_its_records_are_replaced_and_leaves_the_new_ones() {
    let _serial = serial();
    let world = World::new();
    let slow = path('1', "slow");
    let print = r#"printf x > "$out""#;
    let records = world.config.state.join("builds").join(&slow[STORE.len()..]);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&slow, &format!("{WAIT}{print}"), &[]));
        // As in the test below.
        let recorded = || fs::read(records.join(BUILDER)).is_ok_and(|text| !text.is_empty());
        wait_until(|| ready(&slow) && recorded());
        remove_tree(&records).unwrap();
        fs::create_dir(&records).unwrap();
        fs::write(records.join("new"), "").unwrap();
        go(&slow);
        let error = running.join().unwrap().unwrap_err().to_string();
        assert!(
            error.contains("-slow was removed or replaced while a build used it"),
            "{error}"
        );
    });
    assert!(records.join("new").exists());
    remove_tree(&records).unwrap();
    assert_eq!(world.build(&slow, print, &[]).unwrap(), "x");
    world.assert_idle();
}

/// Builds that start then know nothing of one that runs, so that one may not succeed.
#[test]
fn a_build_fails_if_the_state_directory_is_removed_meanwhile() {
    let _serial = serial();
    let world = World::new();
    let [slow, next] = [path('1', "slow"), path('2', "next")];
    let print = r#"printf x > "$out""#;
    for again in [false, true] {
        std::thread::scope(|scope| {
            let running = scope.spawn(|| world.build(&slow, &format!("{WAIT}{print}"), &[]));
            // The builder is in its records by then, or the build fails without this.
            let records = world.config.state.join("builds").join(&slow[STORE.len()..]);
            let recorded = || fs::read(records.join(BUILDER)).is_ok_and(|text| !text.is_empty());
            wait_until(|| ready(&slow) && recorded());
            remove_tree(&world.config.state).unwrap();
            if again {
                assert_eq!(world.build(&next, print, &[]).unwrap(), "x");
            }
            // It can have ended: the other build replaces its inputs, also the program that waits.
            let _ = fs::write(top(&slow).join("go"), "");
            let text = "was removed or replaced while a build used it";
            let error = running.join().unwrap().unwrap_err().to_string();
            assert!(error.contains(text), "{error}");
        });
        assert_eq!(world.build(&slow, print, &[]).unwrap(), "x");
        world.assert_idle();
    }
}

#[test]
fn a_failed_listing_is_explained() {
    let seen = |parts: &[&str]| {
        let mut refused = Refused::new(Path::new("/tmp/ujdix"));
        parts.iter().for_each(|part| refused.read(part.as_bytes()));
        refused.end();
        refused.seen
    };
    for line in [
        "ls: /tmp/ujdix: Operation not permitted",
        "rsync: opendir \"/private/tmp/ujdix\" failed: Operation not permitted (1)",
        "x\nls: /tmp/ujdix/: Operation not permitted\ny",
        "Error: opendir: \"/tmp/ujdix/.\": operation not permitted",
    ] {
        assert!(seen(&[line]), "{line}");
        let (start, end) = line.split_at(12);
        assert!(seen(&[start, end]), "{line}");
    }
    for line in [
        "",
        "ls: /tmp/ujdix/0123-x: Operation not permitted",
        "ls: /tmp/other: Operation not permitted",
        "/tmp/ujdix\nOperation not permitted",
        "/tmp/ujdix",
    ] {
        assert!(!seen(&[line]), "{line}");
    }

    let _serial = serial();
    let world = World::new();
    let fail = r#"echo "ls: $NIX_STORE: Operation not permitted" >&2; exit 1"#;
    let (result, events) =
        jdix_core::progress::Recorder::record(|| world.build(&path('1', "out"), fail, &[]));
    assert!(matches!(result, Err(BuildError::Failed(_))));
    let hint = format!("{:?}", events);
    assert!(hint.contains("JDIX_SHARE_BUILD_INPUTS=false"), "{hint}");
}

/// As [a_process_left_running_can_not_change_a_later_build], but the process looks for its
/// chance all the time, and many inputs are added together, so that it has some
/// milliseconds between the first and the last. It keeps the file open for later builds.
#[test]
fn a_process_left_running_can_not_open_an_input_unseen() {
    let _serial = serial();
    let world = World::new();
    let many: Vec<_> = (0..60)
        .map(|number| {
            let path = format!("{STORE}{}{number:02}-more", "y".repeat(30));
            world.object(&path, |at| {
                fs::create_dir(at).unwrap();
                (0..60).for_each(|file| fs::write(at.join(file.to_string()), "x").unwrap());
            })
        })
        .collect();
    let run = |letter: char, how: &str| {
        let [left, user] = [path(letter, "left"), path(letter, "user")];
        let start = format!(
            r#""$haunt" "$out" "" {how} 0
            printf x > "$out"; "$probe" -sleep 1"#
        );
        forget(&left);
        assert_eq!(world.build(&left, &start, &[]).unwrap(), "x");
        let mut input = many.clone();
        input.insert(0, world.object(&left, |at| fs::write(at, "good").unwrap()));
        // Long enough for the process to change the file and change it back.
        let use_it = r#"seen=good; i=0
            while test $i -lt 300 && test $seen = good; do
              read -r line < "$in0" || seen="$line"
              "$probe" -wait /none 0 || i=$((i+1))
            done
            test $seen = good || "$probe" -sleep 2
            printf "$seen" > "$out""#;
        for _ in 0..3 {
            match &world.build(&user, use_it, &input) {
                Ok(text) => assert_eq!(text, "good", "{how}"),
                result => {
                    refused(result, &format!("{left} changed while this build used it"));
                }
            }
        }
        // The process did have access, or this tests nothing.
        assert!(top(&left).join("opened").exists(), "{how}");
    };
    // No other test has these letters.
    let cases = [('w', "keep"), ('x', "allow")];
    std::thread::scope(|scope| {
        for (letter, how) in cases {
            let run = &run;
            scope.spawn(move || run(letter, how));
        }
    });
    // Not before both are done: a build of one also brings back the input of the other,
    // whose process may only see it then.
    for (letter, _) in cases {
        forget(&path(letter, "left"));
    }
    world.assert_idle();
}

/// The bytes of an input that is a file are compared too, should its record miss a change.
#[test]
fn a_file_with_other_bytes_is_refused_after_the_build() {
    let _serial = serial();
    let world = World::new();
    let [file, user] = [path('1', "file"), path('2', "user")];
    let input = [world.object(&file, |at| fs::write(at, "good").unwrap())];
    let read = r#"read -r line < "$in0" || printf "$line" > "$out""#;
    assert_eq!(world.build(&user, read, &input).unwrap(), "good");
    let at = |name: &str| world.config.state.join(name).join(&file[STORE.len()..]);
    let changed = || {
        let meta = at("pool").metadata().unwrap();
        [meta.ctime().to_le_bytes(), meta.ctime_nsec().to_le_bytes()].concat()
    };
    let before = changed();
    let mode = |mode| fs::set_permissions(at("pool"), fs::Permissions::from_mode(mode));
    let modified = at("pool").metadata().unwrap().modified().unwrap();
    mode(0o644).unwrap();
    fs::write(at("pool"), "evil").unwrap();
    let opened = fs::File::open(at("pool")).unwrap();
    opened.set_modified(modified).unwrap();
    mode(0o444).unwrap();
    let mut record = fs::read(at("records")).unwrap();
    let start = record.windows(16).position(|part| part == before).unwrap();
    record.splice(start..start + 16, changed());
    let _ = fs::remove_file(at("records"));
    fs::write(at("records"), record).unwrap();
    fs::set_permissions(at("records"), fs::Permissions::from_mode(0o600)).unwrap();
    let result = world.build(&user, read, &input);
    refused(&result, &format!("{file} changed while this build used it"));
}

/// The name of an input can become one that a process may write to after the build has
/// looked for those, but before it adds what is missing. It then waits for the others.
#[test]
fn an_input_that_was_just_built_is_not_added_beside_other_builds() {
    let _serial = serial();
    let world = World::new();
    let [file, user, other] = [path('1', "file"), path('2', "user"), path('3', "other")];
    let input = [world.object(&file, |at| fs::write(at, "good").unwrap())];
    let read = r#"read -r line < "$in0" || printf "$line" > "$out""#;
    let slow = format!("{WAIT}printf x > \"$out\"");
    let state = &world.config.state;
    let there = || world.config.store.join(&file[STORE.len()..]).exists();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&other, &slow, &[]));
        wait_until(|| ready(&other));
        let adding = fs::File::open(state.join("adding")).unwrap();
        adding.lock().unwrap();
        let second = scope.spawn(|| world.build(&user, read, &input));
        wait_until(|| state.join("builds").join(&user[STORE.len()..]).exists());
        fs::write(state.join(MADE).join(&file[STORE.len()..]), "").unwrap();
        drop(adding);
        std::thread::sleep(Duration::from_secs(2));
        assert!(!second.is_finished() && !there());
        go(&other);
        running.join().unwrap().unwrap();
        assert_eq!(second.join().unwrap().unwrap(), "good");
    });
    world.assert_idle();
    assert!(world.kept(&file).is_some());
}

/// macOS refuses to move something with a file flag or a list that says so. A process that
/// a build left running can lock what it makes at its old path.
#[test]
fn a_locked_entry_stops_no_other_build() {
    let _serial = serial();
    let world = World::new();
    let print = r#""$probe" -sleep 1; printf x > "$out""#;
    for (letter, how) in [('1', "lock"), ('2', "deny")] {
        let left = path(letter, "left");
        let start = format!(
            r#""$haunt" "$out" "" {how} 0
            printf x > "$out"; "$probe" -sleep 1"#
        );
        assert_eq!(world.build(&left, &start, &[]).unwrap(), "x");
        let at = world.config.store.join(&left[STORE.len()..]);
        let slow = path('3', "slow");
        let waiting = format!("{WAIT}{print}");
        // While it is there: another one, and one with this path among its inputs.
        let input = [world.object(&left, |at| fs::write(at, "good").unwrap())];
        let read = r#"read -r line < "$in0" || printf "$line" > "$out""#;
        std::thread::scope(|scope| {
            let running = scope.spawn(|| world.build(&slow, &waiting, &[]));
            wait_until(|| at.exists() && ready(&slow));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(world.build(&path('4', "other"), print, &[]).unwrap(), "x");
            let user = scope.spawn(|| world.build(&path('5', "user"), read, &input));
            go(&slow);
            assert_eq!(running.join().unwrap().unwrap(), "x");
            assert_eq!(user.join().unwrap().unwrap(), "good");
        });
        assert_eq!(world.build(&path('6', "later"), print, &[]).unwrap(), "x");
        world.assert_idle();
        // One that locks its own output fails by itself.
        let own = r#""$probe" -mkdir "$out"; "$probe" -freeze "$out""#;
        world.build(&path('7', "own"), own, &[]).unwrap_err();
        assert_eq!(world.build(&path('6', "later"), print, &[]).unwrap(), "x");
        world.assert_idle();
    }
}

/// Every build creates what is missing in the state directory, and the first one after a
/// start of the system replaces some of that.
#[test]
fn the_first_builds_after_a_start_can_run_together() {
    let _serial = serial();
    let world = World::new();
    let print = r#"printf x > "$out""#;
    world.build(&path('0', "out"), print, &[]).unwrap();
    for _ in 0..12 {
        fs::write(world.config.state.join("session"), "other").unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for letter in '1'..='8' {
                let (world, start) = (&world, &start);
                scope.spawn(move || {
                    start.wait();
                    world.build(&path(letter, "out"), print, &[]).unwrap();
                });
            }
        });
        world.assert_idle();
    }
}

/// jdix 1.8.1 and older build in the private store directory of the derivation, as builds
/// without a place in the shared one still do. Both use the same build directory.
#[test]
fn builds_of_older_versions_and_these_wait_for_and_clean_up_after_each_other() {
    const KILLED: &str = "JDIX_TEST_KILLED_VERSION";
    let out = path('1', "out");
    let print = r#"printf x > "$out""#;
    let slow = format!("{WAIT}{print}");
    let set = |world: &World, old: bool| match old {
        true => CONFIGS
            .lock()
            .unwrap()
            .retain(|(root, _)| *root != world.root()),
        false => world.set(|_| ()),
    };
    if let Some(at) = std::env::var_os(KILLED) {
        let world = World::new();
        fs::write(&at, world.config.store.to_str().unwrap()).unwrap();
        set(&world, Path::new(&at).ends_with("true"));
        let _ = world.build(&out, &slow, &[]);
        return;
    }
    let _serial = serial();
    let world = World::new();
    for old in [true, false] {
        std::thread::scope(|scope| {
            set(&world, old);
            let first = scope.spawn(|| world.build(&out, &slow, &[]));
            wait_until(|| ready(&out));
            set(&world, !old);
            let second = scope.spawn(|| world.build(&out, print, &[]));
            std::thread::sleep(Duration::from_secs(1));
            assert!(!first.is_finished() && !second.is_finished());
            go(&out);
            assert_eq!(first.join().unwrap().unwrap(), "x");
            assert_eq!(second.join().unwrap().unwrap(), "x");
        });
        world.assert_idle();

        let said = world.root().join(old.to_string());
        let mut executor = again(KILLED, &said)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_until(|| ready(&out));
        executor.kill().unwrap();
        executor.wait().unwrap();
        // Its builder still runs.
        refused(&world.build(&out, print, &[]), "did not finish");
        go(&out);
        let store = Path::new("/tmp").join(private(&out));
        let group = fs::read_to_string(store.join(BUILDER)).unwrap();
        let group = Pid::from_raw(group.trim_end().parse().unwrap()).unwrap();
        wait_until(|| group_gone(rustix::process::test_kill_process_group(group)));
        assert_eq!(world.build(&out, print, &[]).unwrap(), "x");
        assert!(!top(&out).exists() && !store.exists());
        world.assert_idle();
        World::left(&said);
    }
}

/// A build that is alone may list its store directory, and so may a process that it leaves
/// running, whatever is at that path by then.
#[test]
fn a_process_left_running_can_not_list_a_later_directory() {
    let _serial = serial();
    let world = World::new();
    let [alone, other] = [path('1', "alone"), path('2', "other")];
    let start = r#""$haunt" "$out" "" list 0; printf x > "$out"; "$probe" -sleep 1"#;
    world.set(|config| config.rounds = 0);
    forget(&alone);
    world.build(&alone, start, &[]).unwrap();
    world.set(|_| ());
    let foreign = [world.object(&path('5', "foreign"), |at| fs::write(at, "x").unwrap())];
    let listed = || fs::read_to_string(top(&alone).join("names")).unwrap_or_default();
    let slow = format!("{WAIT}printf x > \"$out\"");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&other, &slow, &foreign));
        wait_until(|| ready(&other) && listed().contains("seen seen seen"));
        go(&other);
        running.join().unwrap().unwrap();
    });
    let names = listed();
    let mut names: Vec<_> = names.split_whitespace().collect();
    names.dedup();
    assert_eq!(names, ["seen"]);
    forget(&alone);
}

/// The rules for the shared directory name each input and output, up to a limit.
#[test]
fn a_build_with_too_many_names_has_its_own_directory() {
    let _serial = serial();
    let world = World::new();
    let many: Vec<_> = (0..500)
        .map(|number| {
            let path = format!("{STORE}{}{number:03}-{}", "y".repeat(29), "n".repeat(150));
            world.object(&path, |at| fs::write(at, "x").unwrap())
        })
        .collect();
    let [few, lots] = [path('1', "few"), path('2', "many")];
    // Only its own directory can be listed.
    let list = r#"count=0; for name in "$NIX_STORE"/*; do count=$((count+1)); done
        [ "$NIX_STORE" != "/tmp/$own" ] || count="own $count"
        printf '%s' "$count" > "$out""#;
    let list = &format!("own={}; {list}", private(&lots));
    assert_eq!(world.build(&few, list, &many[..2]).unwrap(), "1");
    assert_eq!(world.build(&lots, list, &many).unwrap(), "own 503");
    world.assert_idle();
}

/// Not even whether an exact name is there: neither in the store directory nor in the
/// records, whether the build shares or not and whether others run or not.
#[test]
fn no_build_learns_the_names_of_others() {
    // What the rules are for. The tests have other names that they match, too.
    assert!(STORE_DIR.starts_with("/tmp/u") && STORE_DIR.len() == STORE.len() - 1);
    let _serial = serial();
    let world = World::new();
    let input = path('5', "foreign");
    let inputs = [world.object(&input, |at| fs::write(at, "x").unwrap())];
    let rsync = [world.object(&path('6', "rsync-3.5.0"), |at| fs::write(at, "x").unwrap())];
    let other = path('1', "other");
    let missing = path('4', "missing");
    let [input, other_name, missing] = [&input, &other, &missing].map(|path| &path[STORE.len()..]);

    let state = &world.config.state;
    let physical = Path::new("/private/tmp").join(world.config.store.file_name().unwrap());
    let volume = |path: &Path| Path::new("/System/Volumes/Data").join(&path.to_str().unwrap()[1..]);
    let through = |path: &Path| PathBuf::from(&path.to_str().unwrap()["/private".len()..]);
    // Where a name is while another build runs, and while none does.
    let store = (physical.clone(), input, true, false);
    let pool = (state.join("pool"), input, false, true);
    let records = (state.join("records"), input, true, true);
    let made = (state.join(MADE), other_name, true, true);
    let builds = (state.join("builds"), other_name, true, false);
    let places = [store, pool, records, made, builds];
    let mut asked = Vec::new();
    for (dir, name, _, _) in &places {
        for dir in [dir.clone(), volume(dir), through(dir)] {
            for name in [name, missing] {
                asked.push(dir.join(name));
                asked.push(dir.join(name.to_uppercase()));
                asked.push(dir.join(name).join("below"));
            }
        }
    }
    let words: Vec<_> = asked.iter().map(|p| format!("'{}'", p.display())).collect();
    let ask = format!("\"$haunt\" ask {} > \"$out\"", words.join(" "));
    let refused = "1 ".repeat(asked.len());
    let there = |others: bool| {
        for (dir, name, with, without) in &places {
            let found = dir.join(name).symlink_metadata().is_ok();
            assert_eq!(found, if others { *with } else { *without }, "{dir:?}");
            assert!(dir.join(missing).symlink_metadata().is_err());
        }
    };

    let script = format!("{WAIT}printf x > \"$out\"");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| world.build(&other, &script, &inputs));
        wait_until(|| ready(&other));
        there(true);
        let shared = world.build(&path('2', "shared"), &ask, &[]);
        let own = world.build(&path('3', "own"), &ask, &rsync);
        world.set(|config| config.share = false);
        let off = world.build(&path('7', "off"), &ask, &[]);
        world.set(|_| ());
        there(true);
        go(&other);
        running.join().unwrap().unwrap();
        for answer in [shared, own, off] {
            assert_eq!(answer.unwrap(), refused, "{asked:?}");
        }
    });
    there(false);
    let own = world.build(&path('3', "own"), &ask, &rsync);
    world.set(|config| config.share = false);
    let off = world.build(&path('7', "off"), &ask, &[]);
    there(false);
    for answer in [own, off] {
        assert_eq!(answer.unwrap(), refused, "{asked:?}");
    }
    // Names beside its own inputs and short ones look missing (2), as programs look for
    // files there, also in a private directory at the shared path.
    let ask =
        format!("{ask}; \"$haunt\" ask \"$tool.lock\" \"$NIX_STORE/package.json\" >> \"$out\"");
    for rounds in [ROUNDS, 0] {
        world.set(|config| config.rounds = rounds);
        let answer = world.build(&path('8', "alone"), &ask, &[]).unwrap();
        assert_eq!(answer, format!("{refused}2 2 "), "{asked:?}");
    }
    world.assert_idle();
}

/// The build then has a directory of its own, as with jdix 1.8.1.
#[test]
fn a_state_directory_that_others_may_enter_is_not_used() {
    let _serial = serial();
    let world = World::new();
    let out = path('1', "out");
    let build = || {
        let print = r#"printf '%s' "${NIX_STORE#/tmp/}" > "$out""#;
        world.build(&out, print, &[]).unwrap()
    };
    // In a directory that is not root's.
    world.set(|config| config.state = world.root().join("state"));
    assert_eq!(build(), private(&out));
    world.set(|_| ());
    assert_ne!(build(), private(&out));
    let list = |change: &[&str]| {
        let mut chmod = Command::new("/bin/chmod");
        let status = chmod.args(change).arg(&world.config.state).status();
        assert!(status.unwrap().success());
    };
    list(&[
        "+a",
        "everyone allow list,search,file_inherit,directory_inherit",
    ]);
    assert_eq!(build(), private(&out));
    list(&["-N"]);
    assert_ne!(build(), private(&out));
}

/// Nothing can open such an input before it is recorded, as it is added where no builder
/// may write. That needs the whole directory, so no other build may run.
#[test]
fn an_input_that_a_process_may_write_to_is_added_while_no_build_runs() {
    let _serial = serial();
    let world = World::new();
    let [made, slow, user] = [path('1', "made"), path('2', "slow"), path('3', "user")];
    let print = r#"printf good > "$out""#;
    let read = r#"if test -d "$in0"; then printf good; else read -r line < "$in0" || printf "$line"; fi > "$out""#;
    let file = || [world.object(&made, |at| fs::write(at, "good").unwrap())];
    // A build with this input waits for the one that runs if that is `expected`.
    let build = |input: &[LocalObject], expected: bool| {
        std::thread::scope(|scope| {
            let first = scope.spawn(|| world.build(&slow, &format!("{WAIT}{print}"), &[]));
            wait_until(|| ready(&slow));
            let (second, said) = recorded(scope, || world.build(&user, read, input).unwrap());
            if expected {
                wait_until(|| second.is_finished() || waits_to_add(&said, "user"));
                assert!(!second.is_finished() && !first.is_finished());
            } else {
                // However slow this machine is.
                wait_until(|| second.is_finished());
                assert!(!first.is_finished());
            }
            go(&slow);
            first.join().unwrap().unwrap();
            assert_eq!(second.join().unwrap(), "good");
        });
    };
    // No build made something with this name.
    build(&file(), false);
    // One that failed counts, too.
    world.build(&made, "exit 1", &[]).unwrap_err();
    build(&file(), true);
    // It stays for later builds.
    let kept = world.kept(&made);
    assert!(kept.is_some());
    build(&file(), false);
    assert_eq!(world.kept(&made), kept);
    // In a directory, a change shows.
    world.build(&made, print, &[]).unwrap();
    let directory = world.object(&made, |at| fs::create_dir(at).unwrap());
    build(&[directory], false);
    // No process outlives the system.
    world.build(&made, print, &[]).unwrap();
    fs::write(world.config.state.join("session"), "other").unwrap();
    build(&file(), false);
}
