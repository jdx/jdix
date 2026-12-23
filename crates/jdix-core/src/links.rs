/// Whether a symbolic link's target is exactly `/dev/null`, byte for byte.
///
/// NixOS disables a systemd unit with such a link. It is the only link out of
/// the Nix store that a build may leave in its output. No other spelling counts, such
/// as `/dev//null`, `/dev/null/` or a relative path to the device. Callers
/// keep the link as it is and never follow it, and refuse one that is itself
/// the root of a store object.
pub fn is_null_device_link(target: &[u8]) -> bool {
    target == b"/dev/null"
}

#[cfg(test)]
mod tests {
    use super::is_null_device_link;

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
}
