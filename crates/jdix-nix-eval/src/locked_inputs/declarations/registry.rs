// Whether Nix 2.36 reads a replaced URL as a registry name: `ID`, `ID/REF`,
// `ID/REV` or `ID/REF/REV`, optionally after `flake:`. The name is never
// looked up. Nix takes most misspelled names as relative paths and ignores
// them once replaced. Refuse those, so that the mistake stays visible.
// Queries, fragments, escapes and authorities are refused as well.
pub(in crate::locked_inputs) fn replaced_name(url: &str) -> bool {
    let path = match url.strip_prefix("flake:") {
        // Nix would skip the authority and take the ID from what follows it.
        Some(path) if path.starts_with("//") => return false,
        Some(path) => path,
        None if bare_form(url) => url,
        None => return false,
    };
    // Nix drops empty parts, so doubled and trailing slashes mean nothing.
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    if !parts.next().is_some_and(flake_id) {
        return false;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (None, ..) => true,
        // Every full revision is also spelled like a ref.
        (Some(pin), None, _) => ref_name(pin),
        (Some(name), Some(rev), None) => ref_name(name) && full_revision(rev),
        _ => false,
    }
}

// Without `flake:`, Nix allows fewer characters after the ID and takes
// anything else as a path.
fn bare_form(url: &str) -> bool {
    let Some((id, rest)) = url.split_once('/') else {
        return flake_id(url);
    };
    flake_id(id)
        && rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@')
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@+._/-".contains(&b))
}

// Unlike an input name, a registry ID has no dots.
pub(super) fn flake_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphabetic())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

// One non-empty part between slashes. The allowed bytes are those that can
// stand unescaped in a URL path and are valid in a ref.
fn ref_name(name: &str) -> bool {
    name != "@"
        && !name.starts_with(['-', '.'])
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._!$&'()+,;=@".contains(&b))
}

// Unlike a revision in a lock, this one can have upper-case digits.
fn full_revision(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::replaced_name;

    const REV: &str = "a3a3dda3bacf61e8a39258a0ed9c924eeca8e293";

    // REV in a spelling stands for a full revision.
    fn check(accepted: bool, urls: &[&str]) {
        for url in urls {
            let url = url.replace("REV", REV);
            assert_eq!(replaced_name(&url), accepted, "{url:?}");
        }
    }

    #[test]
    fn ids_are_ascii_and_start_with_a_letter() {
        for id in ["n", "Nix", "nix-a_9", "nix-", "flake"] {
            check(true, &[id, &format!("flake:{id}")]);
        }
        check(false, &["", "flake:"]);
        for id in ["9nix", "_nix", "-nix", "nix.x", "nix+x", "é", "nix\n"] {
            check(false, &[id, &format!("flake:{id}")]);
            check(false, &[&format!("{id}/a"), &format!("flake:{id}/a")]);
        }
    }

    #[test]
    fn refs_follow_the_rules_of_nix() {
        for name in [
            "some-branch",
            "HEAD",
            "v1.2",
            "2024",
            "cafe",
            "a_b",
            "a+b",
            "a-",
            "@a",
            "a@",
            "@@",
            "a.lockb",
            "a.LOCK",
        ] {
            check(
                true,
                &[&format!("nix/{name}"), &format!("flake:nix/{name}")],
            );
        }
        for name in [
            "@", ".a", "-a", "a.", "a..b", "a.lock", "a*b", "a:b", "a~b", "a^b", "a@{b", "a b",
            "a\\b", "a[b", "a\n", "é",
        ] {
            for url in [format!("nix/{name}"), format!("nix/{name}/REV")] {
                check(false, &[&url, &format!("flake:{url}")]);
            }
        }
    }

    #[test]
    fn the_bare_form_allows_fewer_ref_characters() {
        for name in [
            "_a", "+a", "a!b", "a$b", "a&b", "a'b", "a(b", "a)b", "a,b", "a;b", "a=b",
        ] {
            check(true, &[&format!("flake:nix/{name}")]);
            check(false, &[&format!("nix/{name}")]);
        }
    }

    #[test]
    fn a_third_part_must_be_a_full_revision() {
        let upper = REV.to_uppercase();
        let (short, long) = (&REV[1..], format!("{REV}a"));
        let not_hex = format!("{short}g");
        for prefix in ["", "flake:"] {
            for rev in [REV, &upper] {
                check(
                    true,
                    &[
                        &format!("{prefix}nix/{rev}"),
                        &format!("{prefix}nix/x/{rev}"),
                        &format!("{prefix}nix/{rev}/{rev}"),
                    ],
                );
            }
            // Any other length is a ref, which cannot come last of three.
            for name in [short, &long, &not_hex] {
                check(true, &[&format!("{prefix}nix/{name}")]);
                check(false, &[&format!("{prefix}nix/x/{name}")]);
            }
            for path in ["nix/a/b", "nix/REV/x", "nix/a/b/c", "nix/a/REV/c"] {
                check(false, &[&format!("{prefix}{path}")]);
            }
        }
    }

    #[test]
    fn empty_parts_are_dropped_where_nix_reads_a_name() {
        check(true, &["nix/a/", "nix/a//", "nix/a//REV", "nix/REV/"]);
        check(false, &["nix/", "nix//", "nix//a", "/nix", "/", "//nix"]);
        check(
            true,
            &[
                "flake:nix/",
                "flake:nix//a",
                "flake:/nix",
                "flake:nix/a//REV",
            ],
        );
        check(false, &["flake:/", "flake:nix//a//b"]);
    }

    #[test]
    fn only_a_plain_lower_case_flake_scheme_is_a_name() {
        check(
            false,
            &["Flake:nix", "FLAKE:nix", "flake:flake:nix", "indirect:nix"],
        );
        // Paths, even though Nix accepts them once they are replaced.
        check(false, &[".", "..", "./nix", "../nix", "~/nix", "nix/a:b"]);
    }

    #[test]
    fn queries_fragments_escapes_and_authorities_are_refused() {
        for suffix in ["?", "?dir=x", "?ref=x", "#", "#x"] {
            for name in ["nix", "nix/a", "nix/a/REV"] {
                let url = format!("{name}{suffix}");
                check(false, &[&url, &format!("flake:{url}")]);
            }
        }
        check(false, &["nix/a%2Fb", "flake:nix/a%2Fb", "flake:n%69x"]);
        check(
            false,
            &[
                "flake://nix",
                "flake://nix/a",
                "flake:///nix",
                "flake:////nix",
            ],
        );
    }
}
