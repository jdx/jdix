//! The order in which Composer installs packages. It decides which of two
//! binaries with one name wins, and the place of packages that need each other.

use super::{Entry, is_platform};
use std::collections::{BTreeMap, HashSet};

/// Links from a package to one that can satisfy it, all together.
const MAX_LINKS: usize = 20_000_000;

/// The packages with the ones that others need first, except that plugins and
/// what they need precede everything else. `None` if there are too many links.
pub(super) fn installed(packages: &[Entry]) -> Option<Vec<&Entry>> {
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
    Some(plugins_first(order))
}

fn plugins_first(order: Vec<&Entry>) -> Vec<&Entry> {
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
    for package in order.into_iter().rev() {
        let is_plugin = matches!(
            package.kind.as_str(),
            "composer-plugin" | "composer-installer"
        );
        let mut group = None;
        for (candidate, member) in [
            (&mut downloaders, package.modifies_downloads),
            (&mut plugins, is_plugin),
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
        others,
    ];
    groups
        .into_iter()
        .flat_map(|group| group.into_iter().rev())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::composer_deps;
    use super::super::{Budget, ComposerVendor, Installed};
    use serde_json::{Value, json};

    /// The order of packages given as `(name, more of its entry)`.
    fn order(packages: &[(&str, Value)]) -> Vec<String> {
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
        order.iter().map(|package| package.name.clone()).collect()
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
}
