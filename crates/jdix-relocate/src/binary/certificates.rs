//! Where OpenSSL finds certificate authorities on a Mac without Nix.
//!
//! The OpenSSL of nixpkgs takes `NIX_SSL_CERT_FILE`, then `SSL_CERT_FILE`, then
//! `/etc/ssl/certs/ca-certificates.crt`, and at last the file in Nix's default
//! profile, which was the only path on macOS before nixpkgs 26.11. A Mac has
//! neither file without Nix, so programs such as Git and curl accept no
//! server. macOS has its own file for this, `/etc/ssl/cert.pem`, so
//! the path of the profile becomes that one. What comes before it stays.
//!
//! This is only for images that run on a Mac here. Linux distributions have
//! the first file. A build must not see it either: it uses the originals.
use memchr::memmem;

const PROFILE: &[u8] = b"/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt";
const SYSTEM: &[u8] = b"/etc/ssl/cert.pem";

/// Rewrites the path where it is a whole C string, with NULs after the shorter
/// one. Text whose length the program knows can have other text around it.
pub(super) fn rewrite(image: &mut [u8]) {
    let found: Vec<usize> = memmem::find_iter(image, PROFILE).collect();
    for start in found {
        let end = start + PROFILE.len();
        if start > 0 && image[start - 1] == 0 && image.get(end) == Some(&0) {
            image[start..end].fill(0);
            image[start..start + SYSTEM.len()].copy_from_slice(SYSTEM);
        }
    }
}
