/// Whether a symbolic link's target is exactly `/dev/null`, byte for byte.
///
/// NixOS disables a systemd unit with such a link. No other spelling counts, such
/// as `/dev//null`, `/dev/null/` or a relative path to the device.
/// [is_system_link] says how to treat one.
pub fn is_null_device_link(target: &[u8]) -> bool {
    target == b"/dev/null"
}

/// The targets that [is_system_link] accepts byte for byte. The last one has
/// its slash in nixpkgs too.
const SYSTEM_TARGETS: [&[u8]; 7] = [
    b"/dev/null",
    b"/proc/mounts",
    b"/etc/fonts/fonts.conf",
    b"/var/lib/cups",
    b"/run/systemd/resolve/stub-resolv.conf",
    b"/run/systemd/resolve/resolv.conf",
    b"/run/opengl-driver/share/egl/egl_external_platform.d/",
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
/// - a path below `/etc/zoneinfo/`, for `/etc/localtime`: at least one name,
///   no empty, `.` or `..` component, only UTF-8 without control characters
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

#[cfg(test)]
mod tests {
    use super::{is_null_device_link, is_system_link};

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
