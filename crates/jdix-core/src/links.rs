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

#[cfg(test)]
mod tests {
    use super::{is_null_device_link, is_system_link, is_system_link_at};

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
