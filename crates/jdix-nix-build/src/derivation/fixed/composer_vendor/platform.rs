//! `platform_check.php`: what the installed packages require of PHP.

use super::autoload::Package;
use super::templates::{
    EXTENSIONS_CHECK, PHP_64_BIT_CHECK, PHP_CHECK, PLATFORM_CHECK as TEMPLATE, fill,
};
use super::{export_string, normalize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Composer's `platform-check` setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Check {
    Off,
    Php,
    PhpAndExtensions,
}

/// The file, or nothing if the packages have no requirements.
pub(super) fn check(
    packages: &[Package<'_>],
    check: Check,
    composer: [u32; 3],
) -> Result<Option<String>, String> {
    if check == Check::Off {
        return Ok(None);
    }
    // Each provided extension, and whether a package provides any version of it.
    let mut provided = BTreeMap::new();
    for (target, version) in packages
        .iter()
        .flat_map(|package| [&package.links.replace, &package.links.provide])
        .flatten()
        .filter(|(target, _)| target.starts_with("ext-"))
    {
        *provided.entry(target).or_insert(false) |= version == "*";
    }
    let mut lowest = Bound::zero();
    let mut php_64_bit = false;
    let mut extensions = BTreeMap::new();
    for package in packages.iter().filter(|package| !package.dev) {
        for (target, version) in &package.requires {
            if matches!(target.as_str(), "php" | "php-64bit") {
                let bound = lower_bound(version).ok_or_else(|| {
                    format!(
                        "requirement of {} is unsupported: {target} {version:?}",
                        package.name
                    )
                })?;
                lowest = lowest.max(bound);
                php_64_bit |= target == "php-64bit";
            }
            let Some(extension) = target.strip_prefix("ext-") else {
                continue;
            };
            if check != Check::PhpAndExtensions {
                continue;
            }
            if let Some(any_version) = provided.get(target) {
                if version == "*" || *any_version {
                    continue;
                }
                return Err(format!(
                    "requirement of {} on the provided {target} is unsupported",
                    package.name
                ));
            }
            let name = match extension {
                "zend-opcache" => "zend opcache",
                name => name,
            };
            let name = export_string(name);
            let cli = if matches!(extension, "pcntl" | "readline") {
                "PHP_SAPI !== 'cli' || "
            } else {
                ""
            };
            let line = format!("{cli}extension_loaded({name}) || $missingExtensions[] = {name};\n");
            extensions.insert(name, line);
        }
    }

    let mut php = String::new();
    if lowest != Bound::zero() {
        let operator = if lowest.exclusive { ">" } else { ">=" };
        let [major, minor, patch, _] = lowest.numbers;
        let id = major * 10000 + minor * 100 + patch;
        php = fill(
            PHP_CHECK,
            &[
                ("REQUIRED_PHP", &format!("PHP_VERSION_ID {operator} {id}")),
                (
                    "REQUIRED_PHP_ERROR",
                    &format!("\"{operator} {major}.{minor}.{patch}\""),
                ),
            ],
        );
    }
    if php_64_bit {
        php += PHP_64_BIT_CHECK;
    }
    let mut extensions: String = extensions.into_values().collect();
    if !extensions.is_empty() {
        extensions = fill(EXTENSIONS_CHECK, &[("REQUIRED_EXTENSIONS", &extensions)]);
    }
    if php.is_empty() && extensions.is_empty() {
        return Ok(None);
    }
    let mut template = TEMPLATE.to_owned();
    if composer < [2, 8, 10] {
        template = template
            .replace("throw new \\RuntimeException(", "trigger_error(")
            .replace(
                "implode(' ', $issues)\n",
                "implode(' ', $issues),\n        E_USER_ERROR\n",
            );
    }
    Ok(Some(fill(
        &template,
        &[("REQUIRED_PHP", &php), ("REQUIRED_EXTENSIONS", &extensions)],
    )))
}

/// The lower bound of a version constraint, in Composer's order of versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bound {
    numbers: [u32; 4],
    /// `-dev` and the prereleases are before a release and patches after it.
    stability: (u8, u32),
    exclusive: bool,
}

const DEV: (u8, u32) = (0, 0);
const STABLE: (u8, u32) = (4, 0);

impl Bound {
    /// The bound of a constraint that every version satisfies.
    fn zero() -> Self {
        Self {
            numbers: [0; 4],
            stability: DEV,
            exclusive: false,
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        let key = |bound: &Self| (bound.numbers, bound.stability, bound.exclusive);
        key(self).cmp(&key(other))
    }

    fn max(self, other: Self) -> Self {
        if other.compare(&self).is_gt() {
            other
        } else {
            self
        }
    }

    fn min(self, other: Self) -> Self {
        if other.compare(&self).is_lt() {
            other
        } else {
            self
        }
    }

    /// The bound at a release or prerelease.
    fn at(version: &str) -> Option<Self> {
        let mut bound = Self::parse(version)?;
        // Whether build metadata and other spellings of `-stable` change the order
        // depends on the operator.
        let lowercase = version.to_ascii_lowercase();
        let stable = lowercase.contains("stable");
        if version.contains('+') || (stable && !lowercase.ends_with("-stable")) {
            return None;
        }
        // Composer only knows the lowercase suffix. Another one is before all
        // prereleases, as the version is without a suffix in `>=`.
        if stable && !version.ends_with("-stable") {
            bound.stability = DEV;
        }
        // Composer's message has the numbers as the constraint spells them, so
        // refuse a leading zero rather than leave it out.
        let normalized = normalize(version)?;
        let mut numbers = normalized.split(['.', '-']).take(bound.numbers.len());
        numbers
            .all(|part| part == "0" || !part.starts_with('0'))
            .then_some(bound)
    }

    /// The bound at a version, however its numbers are spelled.
    fn parse(version: &str) -> Option<Self> {
        let version = normalize(version)?;
        let (numbers, stability) = match version.split_once('-') {
            Some((numbers, stability)) => (numbers, Some(stability)),
            None => (version.as_str(), None),
        };
        let numbers: Vec<_> = numbers
            .split('.')
            .map(|part| part.parse::<u32>().ok().filter(|part| *part < 10_000))
            .collect::<Option<_>>()?;
        let stability = match stability {
            None => STABLE,
            Some(text) => {
                let end = text
                    .find(|c: char| c.is_ascii_digit())
                    .unwrap_or(text.len());
                let (name, number) = text.split_at(end);
                let rank = match name {
                    "alpha" => 1,
                    "beta" => 2,
                    "RC" => 3,
                    _ => 5,
                };
                let number = if number.is_empty() {
                    0
                } else {
                    number.parse().ok()?
                };
                (rank, number)
            }
        };
        Some(Self {
            numbers: numbers.try_into().ok()?,
            stability,
            exclusive: false,
        })
    }

    /// The bound before all prereleases of a release, or at a prerelease.
    fn before(version: &str) -> Option<Self> {
        let mut bound = Self::at(version)?;
        if bound.stability == STABLE && !version.ends_with("-stable") {
            bound.stability = DEV;
        }
        Some(bound)
    }
}

/// The lowest version that a constraint allows. Nothing for one that is not
/// supported here.
fn lower_bound(constraint: &str) -> Option<Bound> {
    let mut alternatives = constraint
        .split('|')
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            let words: Vec<_> = text
                .split([',', ' '])
                .filter(|word| !word.is_empty())
                .collect();
            let mut bound = Bound::zero();
            let mut words = words.into_iter().peekable();
            while let Some(word) = words.next() {
                let mut word = word.to_owned();
                // An operator can have a space after it.
                if word.bytes().all(|b| b"<>=!~^".contains(&b)) {
                    word += words.next()?;
                }
                let next = if words.peek() == Some(&"-") {
                    words.nth(1)?;
                    Bound::before(&word)?
                } else {
                    single(&word)?
                };
                bound = bound.max(next);
            }
            Some(bound)
        });
    let first = alternatives.next()??;
    alternatives.try_fold(first, |lowest, bound| Some(lowest.min(bound?)))
}

/// The bound of one comparison with a version.
fn single(text: &str) -> Option<Bound> {
    let wildcard = |part: &str| matches!(part, "*" | "x" | "X");
    let version = text.strip_prefix('v').unwrap_or(text);
    if version.split('.').all(wildcard) {
        return Some(Bound::zero());
    }
    if version.split('.').any(wildcard) {
        let numbers: Vec<_> = version.split('.').collect();
        let end = numbers.iter().position(|part| wildcard(part))?;
        let (numbers, wildcards) = numbers.split_at(end);
        if numbers.len() > 3 || !wildcards.iter().all(|part| wildcard(part)) {
            return None;
        }
        return Bound::before(&numbers.join("."));
    }
    let end = text
        .find(|c: char| !"<>=!~^".contains(c))
        .unwrap_or(text.len());
    let (operator, version) = text.split_at(end);
    match operator {
        "~" | "^" | ">=" => Bound::before(version),
        "" | "=" | "==" => Bound::at(version),
        ">" => Some(Bound {
            exclusive: true,
            ..Bound::at(version)?
        }),
        // The message never has these versions, so their spelling doesn't matter.
        "<" | "<=" | "!=" | "<>" => Bound::parse(version).map(|_| Bound::zero()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Links, php::Value};
    use super::*;

    /// The checks that Composer 2.7.7 and 2.8.11 write for these constraints.
    #[test]
    fn checks_the_version_like_composer() {
        for (constraint, expected) in [
            (">=8.1 >8.1-beta", "> 80100"),
            (">=8.1-stable", ">= 80100"),
            (">=8.1-STABLE", ">= 80100"),
            (">=8.1-stable >8.1-beta", ">= 80100"),
            (">=8.1-STABLE >8.1-beta", "> 80100"),
            ("^8.1-stable >8.1-beta", ">= 80100"),
            ("^8.1-STABLE >8.1-beta", "> 80100"),
            ("~8.1-Stable >8.1-beta", "> 80100"),
            ("8.1-stable >8.1-beta", ">= 80100"),
            ("8.1-STABLE >8.1-beta", "> 80100"),
            ("8.1-stable - 8.3 >8.1-beta", ">= 80100"),
            ("8.1-STABLE - 8.3 >8.1-beta", "> 80100"),
            (">8.1-STABLE >=8.1-stable", ">= 80100"),
            (">=8.1-stable || >8.1-beta", "> 80100"),
            (">=8.0, <08.1", ">= 80000"),
            (">=8.0, <=08.1", ">= 80000"),
            (">=8.0, !=08.1", ">= 80000"),
            (">=8.0 <>08.1", ">= 80000"),
            (">=8.0, <8.1+STABLE", ">= 80000"),
        ] {
            let bound = lower_bound(constraint).expect(constraint);
            let operator = if bound.exclusive { ">" } else { ">=" };
            let [major, minor, patch, _] = bound.numbers;
            let id = major * 10000 + minor * 100 + patch;
            assert_eq!(format!("{operator} {id}"), expected, "{constraint}");
        }
        // It writes `> 80100` for the first and `>= 80100` for the second.
        for constraint in [
            ">=8.1+STABLE >8.1-beta",
            "^8.1+STABLE >8.1-beta",
            "8.1+build",
            ">=8.1stable",
            "^8.1-stable+build",
        ] {
            assert_eq!(lower_bound(constraint), None, "{constraint}");
        }
    }

    #[test]
    fn leaves_out_the_extensions_that_packages_provide() {
        let json: Value = serde_json::from_str("{}").expect("an object");
        let json = json.as_object().expect("an object");
        let links = |links: &[(&str, &str)]| -> BTreeMap<String, String> {
            let links = links.iter();
            links.map(|(a, b)| ((*a).into(), (*b).into())).collect()
        };
        let one = Links {
            provide: links(&[("ext-a", "1.0"), ("ext-b", "1.0")]),
            ..Links::default()
        };
        let two = Links {
            replace: links(&[("ext-a", "*")]),
            ..Links::default()
        };
        let check = |requires: &[(&str, &str)]| {
            let package = |name, links, requires| {
                Package::new(name, None, json, links, requires, false, false).expect("a package")
            };
            let packages = [
                package("a/one", &one, links(requires)),
                package("a/two", &two, BTreeMap::new()),
            ];
            check(&packages, Check::PhpAndExtensions, [2, 8, 11])
        };
        let provided = [("ext-a", "^1"), ("ext-b", "*")];
        assert_eq!(check(&provided), Ok(None));
        let file = check(&[("ext-a", "^1"), ("ext-c", "*")]).expect("a file");
        let file = file.expect("a file");
        assert!(file.contains("extension_loaded('c')"), "{file}");
        assert!(!file.contains("extension_loaded('a')"), "{file}");
        let error = check(&[("ext-b", "^1")]).unwrap_err();
        assert!(error.contains("on the provided ext-b"), "{error}");
    }

    #[test]
    fn finds_the_lowest_version() {
        for (constraint, numbers, exclusive) in [
            (">=7.4", [7, 4, 0, 0], false),
            ("^8.1", [8, 1, 0, 0], false),
            ("~7.2.5 || ^8.0", [7, 2, 5, 0], false),
            ("^8.0|^7.1.3", [7, 1, 3, 0], false),
            (">= 5.6, <9", [5, 6, 0, 0], false),
            (">7.0 <8.0", [7, 0, 0, 0], true),
            ("7.*", [7, 0, 0, 0], false),
            ("7.3 - 8.1", [7, 3, 0, 0], false),
            ("8.2.1", [8, 2, 1, 0], false),
        ] {
            let bound = lower_bound(constraint).expect(constraint);
            assert_eq!((bound.numbers, bound.exclusive), (numbers, exclusive));
        }
        for constraint in ["*", "<9", "0.*", "^7.0 || *", "!=7.0", "<08.0", "!=08.0"] {
            assert_eq!(lower_bound(constraint), Some(Bound::zero()), "{constraint}");
        }
        for constraint in [
            "",
            "dev-main",
            "^8.0@dev",
            "~>7.0",
            "8 as 7",
            ">=",
            ">=7.04",
            "08.1",
            "8.00",
            ">08.0",
            "^8.01",
            ">=08.0, <8.1",
            "<08.x-dev",
            "<010000",
        ] {
            assert_eq!(lower_bound(constraint), None, "{constraint}");
        }
        // A bound is before the prereleases of its version.
        let compare = |a, b| lower_bound(a).unwrap().compare(&lower_bound(b).unwrap());
        assert!(compare(">=8.0", "8.0.0RC1").is_lt());
        assert!(compare("8.0.0RC1", "8.0.0RC2").is_lt());
        assert!(compare("8.0.0RC2", "8.0").is_lt());
        assert!(compare("8.0", "8.0.0-p1").is_lt());
        assert!(compare("8.0", ">8.0").is_lt());
        // Unless it names the release, in lowercase.
        assert!(compare(">=8.1-stable", "8.1").is_eq());
        assert!(compare(">=8.1-STABLE", ">=8.1").is_eq());
    }
}
