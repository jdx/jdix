//! The modes that a build's output has in the store, and that the next build
//! sees there.
use super::*;

const MADE_DRV: &str = "88888888888888888888888888888888-made.drv";
const MADE: &str = "/nix/store/99999999999999999999999999999999-made";
const SEEN_DRV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-seen.drv";
const SEEN: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-seen";
const TOOL: &str = "/nix/store/11111111111111111111111111111111-tool";

/// Static, so that it runs without any other input. `make` leaves modes that
/// builders do, and `look` lists those of an earlier output.
const HELPER: &str = r#"
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
static const struct { const char *name; int mode; } all[] = {
    {"plain", 0755}, {"private", 0700}, {"group", 0775}, {"sticky", 01777},
    {"sealed", 0555}, {"closed", 0}, {"data", 0644}, {"secret", 0600},
    {"tool", 0755}, {"unreadable", 0}, {"others", 0611},
};
int main(int argc, char **argv) {
    if (argc != 4) return 1;
    int make = !strcmp(argv[1], "make");
    FILE *seen = NULL;
    if (make ? mkdir(argv[2], 0700) || chdir(argv[2])
             : chdir(argv[2]) || !(seen = fopen(argv[3], "w"))) return 2;
    for (unsigned i = 0; i < sizeof all / sizeof *all; i++) {
        struct stat st;
        if (!make) {
            if (lstat(all[i].name, &st)) return 3;
            fprintf(seen, "%s %o %ld\n", all[i].name, st.st_mode & 07777, (long)st.st_mtime);
            continue;
        }
        if (i < 6 ? mkdir(all[i].name, 0700)
                  : close(open(all[i].name, O_CREAT | O_WRONLY, 0600))) return 4;
        if (chmod(all[i].name, all[i].mode)) return 5;
    }
    struct stat st;
    if (make) return chmod(".", 0750) != 0;
    if (stat(".", &st)) return 6;
    fprintf(seen, ". %o %ld\n", st.st_mode & 07777, (long)st.st_mtime);
    return fclose(seen) != 0;
}
"#;

#[test]
fn the_next_build_sees_the_modes_that_nix_gives_an_output() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let source = root.join("helper.c");
    fs::write(&source, HELPER).unwrap();
    let tool = root.join("objects").join(&TOOL[11..]);
    fs::create_dir_all(&tool).unwrap();
    let status = std::process::Command::new("cc")
        .args(["-static", "-O2"])
        .arg(&source)
        .arg("-o")
        .arg(tool.join("helper"))
        .status();
    if !status.is_ok_and(|status| status.success()) {
        return;
    }
    fs::set_permissions(tool.join("helper"), fs::Permissions::from_mode(0o555)).unwrap();
    let inputs = StoreInputs {
        objects: vec![object(TOOL, tool, &[])],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: BUSYBOX_DRV.into(),
                output: "out".into(),
            },
            TOOL.into(),
        )]),
        sandbox_paths: BTreeMap::new(),
        cores: None,
    };
    let system = format!("{}-linux", std::env::consts::ARCH);
    let derivation = |name: &str, args: Value, out: &str, drvs: &[&str]| {
        let drvs: serde_json::Map<_, _> = drvs
            .iter()
            .map(|drv| {
                let output = json!({ "outputs": ["out"], "dynamicOutputs": {} });
                (drv.to_string(), output)
            })
            .collect();
        json!({
            "version": 4,
            "name": name,
            "system": system,
            "builder": format!("{TOOL}/helper"),
            "args": args,
            "env": {
                "builder": format!("{TOOL}/helper"),
                "name": name,
                "system": system,
                "outputs": "out",
                "out": out,
            },
            "inputs": { "srcs": [], "drvs": drvs },
            "outputs": { "out": { "path": &out[11..] } }
        })
    };
    let made = derivation("made", json!(["make", MADE, "-"]), MADE, &[BUSYBOX_DRV]);
    let look = json!(["look", MADE, SEEN]);
    let seen = derivation("seen", look, SEEN, &[BUSYBOX_DRV, MADE_DRV]);
    let job = json!({ "version": 4, "derivations": { MADE_DRV: made, SEEN_DRV: seen } });
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let job = serde_json::to_vec(&job).unwrap();
    let outputs = BuildGraph::from_json(&job, SEEN_DRV, &builds, &inputs)
        .unwrap()
        .execute_trusted(&mut BuildCache::default())
        .unwrap();
    // What Nix 2.36 shows for the same output, built or substituted.
    assert_eq!(
        fs::read_to_string(&outputs["out"].object.path).unwrap(),
        "plain 555 1\nprivate 555 1\ngroup 555 1\nsticky 555 1\nsealed 555 1\nclosed 555 1\n\
         data 444 1\nsecret 444 1\ntool 555 1\nunreadable 444 1\nothers 444 1\n. 555 1\n"
    );
    jdix_relocate::remove_tree(&builds).unwrap();
    assert!(!builds.exists());
}
