use std::path::Path;

/// Whether a symbolic link's target is exactly `/dev/null`, byte for byte.
///
/// NixOS disables a systemd unit with such a link. No other spelling counts, such
/// as `/dev//null`, `/dev/null/` or a relative path to the device.
/// [is_system_link] says how to treat one.
pub fn is_null_device_link(target: &[u8]) -> bool {
    target == b"/dev/null"
}

/// The targets that [is_system_link] accepts byte for byte. The one with a
/// slash at its end has it in nixpkgs too.
const SYSTEM_TARGETS: [&[u8]; 11] = [
    b"/dev/null",
    b"/proc/mounts",
    b"/etc/fonts/fonts.conf",
    b"/var/lib/cups",
    b"/run/systemd/resolve/stub-resolv.conf",
    b"/run/systemd/resolve/resolv.conf",
    b"/run/opengl-driver/share/egl/egl_external_platform.d/",
    b"/etc/environment",
    b"/etc/bluetooth/input.conf",
    b"/etc/bluetooth/main.conf",
    b"/etc/bluetooth/network.conf",
];

/// Whether a symbolic link's target is a path of the running system that a
/// NixOS system links to. These are the only links out of the Nix store that a
/// build may leave in its output:
///
/// - exactly `/dev/null`, for a disabled systemd unit
/// - exactly `/proc/mounts`, for `/etc/mtab`
/// - exactly `/etc/fonts/fonts.conf`, for Fontconfig's versioned directory
/// - exactly `/var/lib/cups`, for `/etc/cups`
/// - exactly `/run/systemd/resolve/stub-resolv.conf`, for `/etc/resolv.conf`
///   with systemd-resolved
/// - exactly `/run/systemd/resolve/resolv.conf`, for
///   `/etc/dnsmasq-resolv.conf`
/// - exactly `/run/opengl-driver/share/egl/egl_external_platform.d/`, with the
///   slash, for the directory of that name that NVIDIA's driver needs in
///   `/etc/egl`
/// - exactly `/etc/environment`, for the file in systemd's
///   `lib/environment.d`, which links to it relatively: see
///   [is_system_link_at]
/// - exactly `/etc/bluetooth/input.conf`, `/etc/bluetooth/main.conf` and
///   `/etc/bluetooth/network.conf`, for the files of those names in BlueZ
/// - a path below `/etc/zoneinfo/`, for `/etc/localtime`: at least one name,
///   no empty, `.` or `..` component, only UTF-8 without control characters
///
/// Any package may have such a link, not only the one named here.
///
/// The target is a path of the user's computer, not of the package. Callers
/// keep the link as text and never follow it, do not count it as a reference,
/// and refuse one that is itself the root of a store object.
pub fn is_system_link(target: &[u8]) -> bool {
    SYSTEM_TARGETS.contains(&target)
        || target
            .strip_prefix(b"/etc/zoneinfo/")
            .and_then(|zone| std::str::from_utf8(zone).ok())
            .is_some_and(|zone| {
                !zone.contains(char::is_control)
                    && !zone.split('/').any(|part| matches!(part, "" | "." | ".."))
            })
}

/// Like [is_system_link], but for a link `depth` levels below the root of an
/// object in `/nix/store`, so that a relative target has a meaning. Besides
/// the absolute targets it accepts one relative target, as in systemd's
/// `lib/environment.d/99-environment.conf`: exactly as many `../` as lead from
/// the link to `/`, then `etc/environment`. No other spelling counts.
///
/// The root itself has depth 0, where nothing is accepted.
///
/// Only text that is kept for `/nix/store` may pass this check. Anywhere else
/// a relative target leads to another file, maybe one that somebody else
/// controls, so whoever moves the object must write `/etc/environment`.
pub fn is_system_link_at(target: &[u8], depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    if is_system_link(target) {
        return true;
    }
    // Out of the object's inner directories, the object, `store` and `nix`.
    target
        .strip_suffix(b"etc/environment")
        .is_some_and(|climb| {
            climb.chunks(3).all(|part| part == b"../") && climb.len() / 3 == depth + 2
        })
}

/// Whether a link at `place` in a store object is one that nixpkgs' `buildFHSEnv`
/// makes in the root of its environment. `place` is relative to the object, and both
/// count byte for byte:
///
/// - `bin`, `sbin`, `lib`, `lib32`, `lib64` or `libexec`, to that name in `/usr`
/// - `usr/lib`, to `/usr/lib64` or `/usr/lib32`
/// - `usr/lib64/ld-linux.so.2`, to `/usr/lib32/ld-linux.so.2`
///
/// Any package may have such a link, not only one from `buildFHSEnv`.
///
/// The environment's start script makes the same links in a new root, where `/usr` is
/// the package's own. Anywhere else they lead to programs and libraries of the user's
/// computer. So treat one as [is_system_link] says, and take a folder that is such a
/// link for one that the package doesn't have: see [is_fhs_directory_link].
pub fn is_fhs_link(place: &[u8], target: &[u8]) -> bool {
    matches!(
        (place, target),
        (b"bin", b"/usr/bin")
            | (b"sbin", b"/usr/sbin")
            | (b"lib", b"/usr/lib")
            | (b"lib32", b"/usr/lib32")
            | (b"lib64", b"/usr/lib64")
            | (b"libexec", b"/usr/libexec")
            | (b"usr/lib", b"/usr/lib64" | b"/usr/lib32")
            | (b"usr/lib64/ld-linux.so.2", b"/usr/lib32/ld-linux.so.2")
    )
}

/// [is_fhs_link] for the link at `path`, which is `depth` levels below the root of its
/// object.
pub fn is_fhs_link_at(path: &Path, depth: usize, target: &Path) -> bool {
    // The longest place has three names.
    if !(1..=3).contains(&depth) {
        return false;
    }
    let mut names: Vec<_> = path.iter().rev().take(depth).collect();
    names.reverse();
    let names: Vec<_> = names.iter().map(|name| name.as_encoded_bytes()).collect();
    names.len() == depth && is_fhs_link(&names.join(&b'/'), target.as_os_str().as_encoded_bytes())
}

/// The part of the absolute path `target` below `root`, also if the two are written in
/// another way because a folder above the object is a link.
fn below<'a>(root: &Path, target: &'a Path) -> Option<&'a Path> {
    if let Ok(inside) = target.strip_prefix(root) {
        return Some(inside);
    }
    let real = root.canonicalize().ok()?;
    let own = |path: &&Path| path.canonicalize().is_ok_and(|path| path == real);
    target.strip_prefix(target.ancestors().find(own)?).ok()
}

/// Whether the folder `name` at the top of the installed object `root` is a link that
/// [is_fhs_link] describes, or leads to one by way of other links in the object, such as
/// `lib64` to `lib` to `/usr/lib`. The object then has no such folder: what is there
/// belongs to the user's computer.
pub fn is_fhs_directory_link(root: &Path, name: &str) -> bool {
    use std::path::Component;

    // Where the walk is, below `root`, and the names that are still ahead, last one first.
    let mut place = std::path::PathBuf::new();
    let mut ahead = vec![std::ffi::OsString::from(name)];
    let mut links = 0;
    while let Some(next) = ahead.pop() {
        if next == ".." {
            if !place.pop() {
                return false; // out of the object
            }
            continue;
        }
        place.push(next);
        let Ok(target) = std::fs::read_link(root.join(&place)) else {
            continue;
        };
        if is_fhs_link_at(&place, place.components().count(), &target) {
            return true;
        }
        links += 1;
        let inside = if target.is_absolute() {
            below(root, &target)
        } else {
            Some(target.as_path())
        };
        let Some(inside) = inside.filter(|_| links <= 40) else {
            return false;
        };
        if target.is_absolute() {
            place.clear();
        } else {
            place.pop();
        }
        ahead.extend(inside.components().rev().filter_map(|part| match part {
            Component::Normal(_) | Component::ParentDir => Some(part.as_os_str().to_owned()),
            _ => None,
        }));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        is_fhs_directory_link, is_fhs_link, is_fhs_link_at, is_null_device_link, is_system_link,
        is_system_link_at,
    };
    use std::path::Path;

    const FHS: [(&str, &str); 9] = [
        ("bin", "/usr/bin"),
        ("sbin", "/usr/sbin"),
        ("lib", "/usr/lib"),
        ("lib32", "/usr/lib32"),
        ("lib64", "/usr/lib64"),
        ("libexec", "/usr/libexec"),
        ("usr/lib", "/usr/lib64"),
        ("usr/lib", "/usr/lib32"),
        ("usr/lib64/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
    ];

    #[test]
    fn fhs_links_count_only_as_an_exact_pair() {
        // Every target at every place, and near misses of both.
        let mut places = vec!["", "etc", "share/bin", "usr/bin", "usr/sbin", "usr/libexec"];
        places.extend([
            "bin/",
            "/bin",
            "./bin",
            "bin/bin",
            "BIN",
            "bin2",
            "usr",
            "usr/lib64",
        ]);
        places.extend([
            "usr/lib32",
            "usr/lib32/ld-linux.so.2",
            "lib64/ld-linux.so.2",
            "x/usr/lib",
        ]);
        places.extend(FHS.map(|(place, _)| place));
        let mut targets: Vec<String> =
            vec!["".into(), "/usr".into(), "/usr/".into(), "/bin".into()];
        for (_, target) in FHS {
            targets.push(target.into());
            for other in ["/", "/.", "//", "/x", "\n", "\0", "2"] {
                targets.push(format!("{target}{other}"));
            }
            targets.push(format!("/{target}"));
            targets.push(target.replace("/usr/", "/usr//"));
            targets.push(target.replace("/usr/", "/usr/./"));
            targets.push(target.replace("/usr/", "/usr/../usr/"));
            targets.push(target.replace("/usr/", "/USR/"));
            targets.push(target.replace("/usr/", "/usr/local/"));
            targets.push(target[1..].into());
            for climb in 1..6 {
                targets.push(format!("{}{}", "../".repeat(climb), &target[1..]));
            }
        }
        for place in &places {
            for target in &targets {
                let expected = FHS.contains(&(*place, target.as_str()));
                let accepted = is_fhs_link(place.as_bytes(), target.as_bytes());
                assert_eq!(accepted, expected, "{place:?} -> {target:?}");
                // None of them is a link that counts at any place.
                assert!(!is_system_link_at(target.as_bytes(), 1), "{target:?}");
            }
        }
    }

    #[test]
    fn the_place_of_an_fhs_link_is_counted_from_its_object() {
        for (place, target) in FHS {
            let path = Path::new("/usr/lib64/store/object").join(place);
            let depth = place.split('/').count();
            for at in 0..8 {
                let accepted = is_fhs_link_at(&path, at, Path::new(target));
                assert_eq!(accepted, at == depth, "{place} at {at}");
            }
        }
        // An object can have the name of a folder. It isn't one.
        assert!(!is_fhs_link_at(
            Path::new("/store/bin"),
            0,
            Path::new("/usr/bin")
        ));
        assert!(!is_fhs_link_at(Path::new("bin"), 2, Path::new("/usr/bin")));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_an_fhs_link_is_recognized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sbin")).unwrap();
        std::os::unix::fs::symlink("/usr/bin", dir.path().join("bin")).unwrap();
        std::os::unix::fs::symlink("/usr/bin", dir.path().join("lib")).unwrap();
        assert!(is_fhs_directory_link(dir.path(), "bin"));
        for other in ["sbin", "lib", "libexec"] {
            assert!(!is_fhs_directory_link(dir.path(), other), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_leads_to_an_fhs_link_is_recognized() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("object");
        let link = |target: &str, place: &str| {
            std::os::unix::fs::symlink(target, root.join(place)).unwrap();
        };
        std::fs::create_dir_all(root.join("usr/lib64")).unwrap();
        std::fs::create_dir(root.join("own")).unwrap();
        link("/usr/lib64", "usr/lib");
        link("/usr/bin", "bin");
        for (place, target) in [
            ("lib", "usr/lib"),
            ("lib64", "lib"),
            ("a", "./usr/../bin"),
            ("b", "own/../usr/lib/dri"),
            ("c", root.join("lib64").to_str().unwrap()),
        ] {
            link(target, place);
            assert!(is_fhs_directory_link(&root, place), "{place}");
        }
        for (place, target) in [
            ("d", "own"),
            ("e", "usr/lib64"),
            ("f", "missing"),
            ("g", "../object/bin"),
            ("h", "/usr/bin"),
            ("i", "i"),
            ("j", "."),
        ] {
            link(target, place);
            assert!(!is_fhs_directory_link(&root, place), "{place}");
        }
        // An absolute link inside the object, when a folder above it is a link.
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        for (place, installed) in [("k", alias.join("object")), ("l", root.clone())] {
            link(installed.join("usr/lib").to_str().unwrap(), place);
            for root in [&root, &alias.join("object"), &root.canonicalize().unwrap()] {
                assert!(is_fhs_directory_link(root, place), "{place} {root:?}");
            }
        }
    }

    #[test]
    fn a_relative_link_must_lead_to_etc_environment_from_its_place() {
        for depth in 1..=64 {
            let exact = format!("{}etc/environment", "../".repeat(depth + 2));
            for at in 0..=70 {
                let accepted = is_system_link_at(exact.as_bytes(), at);
                assert_eq!(accepted, at == depth, "{exact} at {at}");
            }
        }
        assert!(is_system_link_at(b"../../../../../etc/environment", 3));
        for other in [
            "",
            "etc/environment",
            "../../../../etc/environment",
            "../../../../../../etc/environment",
            "./../../../../../etc/environment",
            "../.././../../../etc/environment",
            "../..//../../../etc/environment",
            "../../../../..//etc/environment",
            "../../../../.././etc/environment",
            "/../../../../../etc/environment",
            "../../../../../etc//environment",
            "../../../../../etc/./environment",
            "../../../../../etc/../etc/environment",
            "../../../../../etc/environment/",
            "../../../../../etc/environment/.",
            "../../../../../etc/environment\n",
            "../../../../../etc/environment\0",
            "../../../../../etc/environment.d",
            "../../../../../etc/environmen",
            "../../../../../etc/passwd",
            "../../../../../etc",
            "../../../../../dev/null",
            "../../../../../proc/mounts",
            "../../../../../etc/zoneinfo/UTC",
            "../../../../../ETC/environment",
            "../../../../../nix/../etc/environment",
            "../../../../nix/../../etc/environment",
            "../x/../../../../../etc/environment",
            "x/../../../../../../etc/environment",
            "..x../../../../etc/environment",
            "../../../etc/environment",
            "../../../store/../../etc/environment",
        ] {
            assert!(!is_system_link_at(other.as_bytes(), 3), "{other:?}");
        }
    }

    #[test]
    fn absolute_system_links_count_at_any_depth_but_the_root() {
        for target in [
            "/dev/null",
            "/proc/mounts",
            "/etc/environment",
            "/etc/bluetooth/input.conf",
            "/etc/bluetooth/main.conf",
            "/etc/bluetooth/network.conf",
            "/etc/zoneinfo/UTC",
        ] {
            assert!(!is_system_link_at(target.as_bytes(), 0), "{target}");
            for depth in [1, 2, 3, 64] {
                assert!(is_system_link_at(target.as_bytes(), depth), "{target}");
            }
        }
        assert!(!is_system_link_at(b"/etc/passwd", 3));
        // Only `/etc/environment` has a relative form.
        let relative = b"../../../../../etc/bluetooth/main.conf";
        for depth in 0..=8 {
            assert!(!is_system_link_at(relative, depth), "{depth}");
        }
        assert!(!is_system_link_at(b"../../etc/environment", 0));
    }

    #[test]
    fn only_the_exact_bytes_count() {
        assert!(is_null_device_link(b"/dev/null"));
        for other in [
            "",
            "/",
            "/dev",
            "/dev/",
            "/dev//null",
            "/dev/./null",
            "/dev/null/",
            "/dev/null/.",
            "/dev/null/x",
            "/dev/null\n",
            "/dev/null\0",
            "//dev/null",
            "/./dev/null",
            "/dev/../dev/null",
            "/dev/nul",
            "/dev/zero",
            "/DEV/NULL",
            "dev/null",
            "../../dev/null",
            "../../../../dev/null",
        ] {
            assert!(!is_null_device_link(other.as_bytes()), "{other:?}");
        }
    }

    #[test]
    fn system_links_are_exact_or_time_zones() {
        for target in [
            "/dev/null",
            "/proc/mounts",
            "/etc/fonts/fonts.conf",
            "/var/lib/cups",
            "/run/systemd/resolve/stub-resolv.conf",
            "/run/systemd/resolve/resolv.conf",
            "/run/opengl-driver/share/egl/egl_external_platform.d/",
            "/etc/environment",
            "/etc/bluetooth/input.conf",
            "/etc/bluetooth/main.conf",
            "/etc/bluetooth/network.conf",
            "/etc/zoneinfo/UTC",
            "/etc/zoneinfo/Europe/Berlin",
            "/etc/zoneinfo/America/Argentina/Buenos_Aires",
            "/etc/zoneinfo/Etc/GMT+1",
            "/etc/zoneinfo/..x",
        ] {
            assert!(is_system_link(target.as_bytes()), "{target:?}");
        }
        for other in [
            "",
            "/dev//null",
            "/proc/mounts/",
            "/proc//mounts",
            "/proc/./mounts",
            "//proc/mounts",
            "/proc/self/mounts",
            "/proc/mounts/x",
            "/proc/mountinfo",
            "/proc",
            "proc/mounts",
            "../../../../proc/mounts",
            "/etc/fonts/fonts.conf/",
            "/etc/fonts//fonts.conf",
            "/etc/fonts/./fonts.conf",
            "/etc/fonts/../fonts/fonts.conf",
            "/etc/fonts/local.conf",
            "/etc/fonts",
            "../../../../etc/fonts/fonts.conf",
            "/var/lib/cups/",
            "/var/lib/cups/.",
            "/var/lib/cups/cupsd.conf",
            "/var/lib/cups/..",
            "/var/lib/cups/../cups",
            "/var/lib/cups\n",
            "/var/lib//cups",
            "//var/lib/cups",
            "/var/./lib/cups",
            "/var/lib/cups2",
            "/var/lib",
            "var/lib/cups",
            "../../../../var/lib/cups",
            "/etc/cups",
            "/run/cups",
            "/run/systemd/resolve/stub-resolv.conf/",
            "/run/systemd/resolve/resolv.conf/",
            "/run/systemd/resolve/resolv.conf/x",
            "/run/systemd/resolve//resolv.conf",
            "/run/systemd/resolve/../resolve/resolv.conf",
            "/run/systemd/resolve/other.conf",
            "/run/systemd/resolve",
            "/run/systemd/resolve/",
            "../../../../run/systemd/resolve/stub-resolv.conf",
            "../../../../run/systemd/resolve/resolv.conf",
            "/run/opengl-driver/share/egl/egl_external_platform.d",
            "/run/opengl-driver/share/egl/egl_external_platform.d//",
            "/run/opengl-driver/share/egl/egl_external_platform.d/.",
            "/run/opengl-driver/share/egl/egl_external_platform.d/x",
            "/run/opengl-driver/share/egl/egl_external_platform.d/..",
            "/run/opengl-driver//share/egl/egl_external_platform.d/",
            "/run/opengl-driver/share/egl/",
            "/run/opengl-driver",
            "../../../../run/opengl-driver/share/egl/egl_external_platform.d/",
            "/etc/environment/",
            "/etc//environment",
            "/etc/./environment",
            "/etc/../etc/environment",
            "//etc/environment",
            "/etc/environment\n",
            "/etc/environment.d",
            "/etc/environment/x",
            "/etc",
            "etc/environment",
            "../../../etc/environment",
            "../../../../../etc/environment",
            "/etc/bluetooth",
            "/etc/bluetooth/",
            "/etc/bluetooth/.",
            "/etc/bluetooth/..",
            "/etc/bluetooth/main.conf/",
            "/etc/bluetooth/main.conf/.",
            "/etc/bluetooth/main.conf/x",
            "/etc/bluetooth/main.conf/../main.conf",
            "/etc/bluetooth/main.conf.d",
            "/etc/bluetooth/main.conf\n",
            "/etc/bluetooth/main.conf\0",
            "/etc/bluetooth/main.con",
            "/etc/bluetooth/Main.conf",
            "/etc/bluetooth/mesh.conf",
            "/etc/bluetooth//main.conf",
            "/etc/bluetooth/./main.conf",
            "/etc/bluetooth/../bluetooth/main.conf",
            "/etc//bluetooth/main.conf",
            "//etc/bluetooth/main.conf",
            "/etc/main.conf",
            "etc/bluetooth/main.conf",
            "main.conf",
            "../../../../etc/bluetooth/main.conf",
            "../../../../../etc/bluetooth/main.conf",
            "/etc/zoneinfo",
            "/etc/zoneinfo/",
            "/etc/zoneinfo//UTC",
            "/etc//zoneinfo/UTC",
            "/etc/./zoneinfo/UTC",
            "/etc/zoneinfo/UTC/",
            "/etc/zoneinfo/Europe//Berlin",
            "/etc/zoneinfo/.",
            "/etc/zoneinfo/./UTC",
            "/etc/zoneinfo/UTC/.",
            "/etc/zoneinfo/..",
            "/etc/zoneinfo/../passwd",
            "/etc/zoneinfo/Europe/../../passwd",
            "/etc/zoneinfo/UTC\n",
            "/etc/zoneinfo/U\0TC",
            "/etc/zoneinfo/U\u{7f}TC",
            "/etc/zoneinfo/U\u{85}TC",
            "/etc/zoneinfo-other/UTC",
            "/etc/passwd",
            "/etc/localtime",
            "/usr/share/zoneinfo/UTC",
            "../../../../etc/zoneinfo/UTC",
        ] {
            assert!(!is_system_link(other.as_bytes()), "{other:?}");
        }
        assert!(!is_system_link(b"/etc/zoneinfo/U\xffTC"));
    }
}
