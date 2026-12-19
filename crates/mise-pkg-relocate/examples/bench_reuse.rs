// Local measurement only: relocate every object of a private store into a
// scratch prefix, a durable prefix, then verify the durable one.
use mise_pkg_relocate::{StoreObject, relocate_trees, verify_relocated_trees};
use std::path::PathBuf;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let store = PathBuf::from(args.next().unwrap());
    let out = PathBuf::from(args.next().unwrap());
    let mut objects = Vec::new();
    for entry in std::fs::read_dir(&store).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.len() < 34 || name.as_bytes()[32] != b'-' {
            continue;
        }
        objects.push((
            StoreObject {
                store_path: format!("/nix/store/{name}"),
                nar_hash: format!("sha256:{}", "0".repeat(52)),
            },
            entry.path(),
        ));
    }
    eprintln!("{} objects", objects.len());
    let mk = |name: &str| {
        let p = out.join(name);
        std::fs::create_dir(&p).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        p
    };
    let s = mk("s");
    let t = Instant::now();
    let scratch = mise_pkg_relocate::relocate_scratch(&objects, &s).unwrap();
    eprintln!(
        "scratch relocate {:?} ({} objects)",
        t.elapsed(),
        scratch.len()
    );
    let t = Instant::now();
    mise_pkg_relocate::remove_tree(&s).unwrap();
    eprintln!("remove {:?}", t.elapsed());
    let d = mk("d");
    let t = Instant::now();
    let report = relocate_trees(&objects, &d, &d).unwrap();
    eprintln!(
        "durable relocate {:?}, {} signed",
        t.elapsed(),
        report.macho_files_signed
    );
    for _ in 0..2 {
        let t = Instant::now();
        let verified = verify_relocated_trees(&objects, &d).unwrap();
        eprintln!("verify {:?} equal={}", t.elapsed(), verified == report);
    }
}
