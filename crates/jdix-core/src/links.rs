/// Whether a symbolic link's target is exactly `/dev/null`, byte for byte.
///
/// NixOS disables a systemd unit with such a link. No other spelling counts, such
/// as `/dev//null`, `/dev/null/` or a relative path to the device.
/// [is_system_link] says how to treat one.
pub fn is_null_device_link(target: &[u8]) -> bool {
    target == b"/dev/null"
}

/// Whether a symbolic link's target is a file of the running system that a
/// NixOS system links to. These are the only links out of the Nix store that a
/// build may leave in its output:
///
/// - exactly `/dev/null`, for a disabled systemd unit
/// - exactly `/proc/mounts`, for `/etc/mtab`
/// - exactly `/etc/fonts/fonts.conf`, for Fontconfig's versioned directory
/// - a path below `/etc/zoneinfo/`, for `/etc/localtime`: at least one name,
///   no empty, `.` or `..` component, only UTF-8 without control characters
///
/// The target is a file of the user's computer, not of the package. Callers
/// keep the link as text and never follow it, do not count it as a reference,
/// and refuse one that is itself the root of a store object.
pub fn is_system_link(target: &[u8]) -> bool {
    is_null_device_link(target)
        || target == b"/proc/mounts"
        || target == b"/etc/fonts/fonts.conf"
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
