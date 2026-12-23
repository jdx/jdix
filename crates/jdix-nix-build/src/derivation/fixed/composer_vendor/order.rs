//! The order in which Composer installs packages. It decides which of two
//! binaries with one name wins, and the place of packages that need each other.

use super::{Entry, Links, is_platform};
use std::collections::{BTreeMap, HashSet};

/// Links from a package to one that can satisfy it, all together.
const MAX_LINKS: usize = 20_000_000;

pub(super) struct Order<'a> {
    /// The packages with the ones that others need first, except that plugins and
    /// what they need precede everything else.
    pub(super) packages: Vec<&'a Entry>,
    /// The links of the packages and of their aliases, in the order in which both
    /// are added to the installed ones.
    pub(super) recorded: Vec<(&'a Links, &'a Entry)>,
}

/// `None` if there are too many links.
pub(super) fn installed(packages: &[Entry]) -> Option<Order<'_>> {
    // Both lists go from the last name to the first.
    let mut by_name: Vec<usize> = (0..packages.len()).collect();
    by_name.sort_by(|a, b| packages[*b].name.cmp(&packages[*a].name));
    let mut providers = BTreeMap::<&str, Vec<usize>>::new();
    for index in &by_name {
        for name in packages[*index].names().collect::<HashSet<_>>() {
            providers.entry(name).or_default().push(*index);
        }
    }
    let needs = |index: usize| {
        let requires = packages[index].requires.iter();
        requires
            .filter_map(|name| providers.get(name.as_str()))
            .flatten()
            .copied()
    };
    let mut links = 0;
    for index in &by_name {
        for name in &packages[*index].requires {
            links += providers.get(name.as_str()).map_or(0, Vec::len);
        }
    }
    if links > MAX_LINKS {
        return None;
    }

    // Of packages that need each other, the last name starts the search.
    let mut is_root = vec![true; packages.len()];
    for index in &by_name {
        if is_root[*index] {
            for other in needs(*index).filter(|other| other != index) {
                is_root[other] = false;
            }
        }
    }
    let mut stack = by_name;
    stack.retain(|index| is_root[*index]);
    let mut visited = vec![false; packages.len()];
    let mut done = vec![false; packages.len()];
    let mut order = Vec::with_capacity(packages.len());
    while let Some(index) = stack.pop() {
        if done[index] {
            continue;
        }
        if visited[index] {
            done[index] = true;
            order.push(&packages[index]);
        } else {
            visited[index] = true;
            stack.push(index);
            stack.extend(needs(index));
        }
    }
    let (first, others) = plugins_first(&order);
    let mut recorded = Vec::with_capacity(order.len());
    // Composer waits before and after each plugin. Until then it adds the packages that need
    // no unpacking at once, and the others when they are unpacked.
    for batch in first.chunk_by(|a, b| !is_plugin(a) && !is_plugin(b)) {
        for unpacked in [false, true] {
            let batch = batch.iter().filter(|entry| entry.has_files == unpacked);
            recorded.extend(batch.map(|entry| (&entry.links, *entry)));
        }
    }
    // An alias follows its package, but does not move with it. It is added at once.
    let last: HashSet<_> = others.iter().map(|entry| &entry.name).collect();
    for entry in &order {
        if !entry.has_files && last.contains(&entry.name) {
            recorded.push((&entry.links, *entry));
        }
        if let Some(alias) = &entry.alias {
            recorded.push((&alias.links, *entry));
            // This one also has the links of the branch, with its version.
            if alias.is_default() {
                recorded.push((&entry.links, *entry));
            }
        }
    }
    let unpacked = others.iter().filter(|entry| entry.has_files);
    recorded.extend(unpacked.map(|entry| (&entry.links, *entry)));
    Some(Order {
        packages: [first, others].concat(),
        recorded,
    })
}

fn is_plugin(package: &Entry) -> bool {
    matches!(
        package.kind.as_str(),
        "composer-plugin" | "composer-installer"
    )
}

/// Plugins with what they need, and the other packages.
fn plugins_first<'a>(order: &[&'a Entry]) -> (Vec<&'a Entry>, Vec<&'a Entry>) {
    /// Packages in reverse, and what they need.
    #[derive(Default)]
    struct Group<'a> {
        alone: Vec<&'a Entry>,
        with_others: Vec<&'a Entry>,
        needed: HashSet<&'a str>,
    }
    let mut downloaders = Group::default();
    let mut plugins = Group::default();
    let mut others = Vec::new();
    for package in order.iter().copied().rev() {
        let mut group = None;
        for (candidate, member) in [
            (&mut downloaders, package.modifies_downloads),
            (&mut plugins, is_plugin(package)),
        ] {
            if member || package.names().any(|name| candidate.needed.contains(name)) {
                group = Some((candidate, member));
                break;
            }
        }
        let Some((group, member)) = group else {
            others.push(package);
            continue;
        };
        let requires = package.requires.iter().map(String::as_str);
        let requires: Vec<_> = requires.filter(|name| !is_platform(name)).collect();
        if member && requires.is_empty() {
            group.alone.push(package);
        } else {
            group.needed.extend(requires);
            group.with_others.push(package);
        }
    }
    let groups = [
        downloaders.alone,
        downloaders.with_others,
        plugins.alone,
        plugins.with_others,
    ];
    let first = groups.into_iter().flat_map(|group| group.into_iter().rev());
    others.reverse();
    (first.collect(), others)
}

#[cfg(test)]
mod tests {
    use super::super::super::composer_deps;
    use super::super::{Budget, ComposerVendor, Installed};
    use serde_json::{Value, json};

    /// The order of packages given as `(name, more of its entry)`, and the versions that
    /// they and their aliases provide `y/y` with, as recorded.
    fn orders(packages: &[(&str, Value)]) -> (Vec<String>, Vec<String>) {
        let packages: Vec<_> = packages
            .iter()
            .map(|(name, more)| {
                let mut entry = json!({"name": name, "version": "1.0.0", "type": "metapackage"});
                let more = more.as_object().expect("an object").clone();
                entry.as_object_mut().expect("an object").extend(more);
                entry
            })
            .collect();
        let lock = json!({"packages": packages}).to_string();
        let vendor = ComposerVendor::for_tests();
        let packages = composer_deps::packages(lock.as_bytes(), true, &Value::Null)
            .expect("packages of the lock");
        let installed =
            Installed::parse(lock.as_bytes(), &packages, &vendor, Budget::new()).expect("a lock");
        let order = super::installed(&installed.packages).expect("few links");
        let names = order.packages.iter().map(|package| package.name.clone());
        let versions = order.recorded.iter();
        let versions = versions.filter_map(|(links, _)| links.provide.get("y/y").cloned());
        (names.collect(), versions.collect())
    }

    fn order(packages: &[(&str, Value)]) -> Vec<String> {
        orders(packages).0
    }

    fn requires(names: &[&str]) -> Value {
        let names = names.iter().map(|name| ((*name).to_owned(), json!("*")));
        json!({"require": names.collect::<serde_json::Map<_, _>>()})
    }

    #[test]
    fn installs_dependencies_first() {
        let packages = [
            ("z/last", requires(&["b/two", "php", "virtual/v"])),
            ("a/one", requires(&["z/last"])),
            ("b/two", requires(&[])),
            ("d/provider", json!({"provide": {"virtual/v": "1"}})),
            ("c/provider", json!({"replace": {"Virtual/V": "1"}})),
        ];
        assert_eq!(
            order(&packages),
            ["c/provider", "d/provider", "b/two", "z/last", "a/one"]
        );
    }

    #[test]
    fn starts_a_cycle_with_the_last_name() {
        let packages = [
            ("x/a", requires(&["x/b"])),
            ("x/b", requires(&["x/a", "m/other"])),
            ("m/other", requires(&[])),
        ];
        // `x/b` is seen again below `x/a`, and is installed there.
        assert_eq!(order(&packages), ["x/b", "x/a", "m/other"]);
    }

    /// As Composer 2.7.9 does.
    #[test]
    fn records_aliases_at_once_and_packages_when_unpacked() {
        let entry = |kind: &str, version: &str, alias: Option<&str>, requires: &[&str]| {
            let alias = alias.map(|alias| (version.to_owned(), json!(alias)));
            let requires = requires.iter().map(|name| ((*name).to_owned(), json!("*")));
            let mut entry = json!({
                "type": kind,
                "version": version,
                "provide": {"y/y": "self.version"},
                "require": requires.collect::<serde_json::Map<_, _>>(),
                "extra": {
                    "branch-alias": alias.into_iter().collect::<serde_json::Map<_, _>>(),
                    "plugin-modifies-downloads": version == "dev-ptwo",
                },
            });
            if kind != "metapackage" {
                entry["dist"] = json!({
                    "type": "zip",
                    "url": format!("https://example.invalid/{version}.zip"),
                    "reference": "0".repeat(40),
                    "shasum": "",
                });
            }
            entry
        };
        let (meta, files, plugin) = ("metapackage", "library", "composer-plugin");
        let api = "composer-plugin-api";
        let packages = [
            ("m/a", entry(meta, "dev-ma", Some("11.x-dev"), &[])),
            ("m/b", entry(meta, "3.0", None, &[])),
            ("z/m", entry(meta, "dev-zm", Some("16.x-dev"), &[])),
            ("f/a", entry(files, "dev-fa", Some("12.x-dev"), &[])),
            ("f/b", entry(files, "6.0", None, &[])),
            (
                "g/plugin",
                entry(
                    plugin,
                    "dev-gp",
                    Some("13.x-dev"),
                    &[api, "f/need", "m/need"],
                ),
            ),
            ("f/need", entry(files, "dev-need", Some("14.x-dev"), &[])),
            ("m/need", entry(meta, "4.0", None, &[])),
            ("p/two", entry(plugin, "dev-ptwo", Some("15.x-dev"), &[api])),
            ("z/last", entry(files, "5.0", None, &["m/a"])),
        ];
        let (names, versions) = orders(&packages);
        assert_eq!(
            names,
            [
                "p/two", "m/need", "f/need", "g/plugin", "f/a", "f/b", "m/b", "m/a", "z/last",
                "z/m"
            ]
        );
        assert_eq!(
            versions,
            [
                "dev-ptwo", "4.0", "dev-need", "dev-gp", "12.x-dev", "14.x-dev", "13.x-dev", "3.0",
                "15.x-dev", "dev-ma", "11.x-dev", "dev-zm", "16.x-dev", "dev-fa", "6.0", "5.0"
            ]
        );
    }
}
