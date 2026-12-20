use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};

#[derive(Deserialize)]
struct RawEntry {
    pub name: String,
    pub aliases: Vec<String>,
    #[serde(default)]
    pub variations: HashMap<String, Map<String, Value>>,
    #[serde(flatten)]
    pub base: Map<String, Value>,
}

pub(super) struct Variants {
    pub base: Formula,
    pub overrides: HashMap<String, Formula>,
}

// Reduce each entry before reading the next one. Most of formula.json is
// unrelated to bottle selection and need not stay in memory.
#[derive(Deserialize)]
#[serde(try_from = "RawEntry")]
pub(super) struct Entry {
    pub name: String,
    pub aliases: Vec<String>,
    pub variants: Variants,
}

impl TryFrom<RawEntry> for Entry {
    type Error = String;

    fn try_from(raw: RawEntry) -> Result<Self, String> {
        let RawEntry {
            name,
            aliases,
            base,
            variations,
        } = raw;
        let parse = |fields: Map<String, Value>| {
            serde_json::from_value(fields.into()).map_err(|e| format!("{name}: {e}"))
        };
        let mut overrides = HashMap::new();
        for (tag, fields) in variations {
            // Variations replace top-level fields, including explicit null and [].
            let mut merged = base.clone();
            merged.extend(fields);
            overrides.insert(tag, parse(merged)?);
        }
        let variants = Variants {
            base: parse(base)?,
            overrides,
        };
        Ok(Self {
            name,
            aliases,
            variants,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Formula {
    pub versions: Versions,
    pub revision: u32,
    pub disabled: bool,
    pub post_install_defined: bool,
    #[serde(default)]
    pub post_install_steps: Vec<Value>,
    pub pour_bottle_only_if: Option<String>,
    pub bottle: Bottles,
    pub dependencies: Vec<String>,
    uses_from_macos: Vec<Dependency>,
    #[serde(default)]
    uses_from_macos_bounds: Vec<Bound>,
}

#[derive(Deserialize)]
pub(super) struct Versions {
    pub stable: String,
}

#[derive(Deserialize)]
pub(super) struct Bottles {
    pub stable: Option<Stable>,
}

#[derive(Deserialize)]
pub(super) struct Stable {
    pub rebuild: u32,
    pub files: HashMap<String, File>,
}

#[derive(Deserialize)]
pub(super) struct File {
    pub cellar: String,
    pub url: String,
    pub sha256: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Dependency {
    Name(String),
    Tagged(BTreeMap<String, Tags>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Tags {
    One(String),
    Many(Vec<String>),
}

impl Tags {
    fn runtime(&self) -> bool {
        let tags = match self {
            Self::One(tag) => std::slice::from_ref(tag),
            Self::Many(tags) => tags,
        };
        !tags
            .iter()
            .any(|t| matches!(t.as_str(), "build" | "test" | "optional"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    since: Option<String>,
}

/// Apple silicon bottle releases and their macOS major versions, oldest first.
pub(super) const MACOS_ARM64: [(&str, u32); 7] = [
    ("big_sur", 11),
    ("monterey", 12),
    ("ventura", 13),
    ("sonoma", 14),
    ("sequoia", 15),
    ("tahoe", 26),
    ("golden_gate", 27),
];

fn macos_release(name: &str) -> Option<usize> {
    [
        "tiger",
        "leopard",
        "snow_leopard",
        "lion",
        "mountain_lion",
        "mavericks",
        "yosemite",
        "el_capitan",
        "sierra",
        "high_sierra",
        "mojave",
        "catalina",
        "big_sur",
        "monterey",
        "ventura",
        "sonoma",
        "sequoia",
        "tahoe",
        "golden_gate",
    ]
    .iter()
    .position(|&release| release == name)
}

impl Formula {
    pub fn runtime_dependencies(&self, tag: &str) -> Result<Vec<&str>, String> {
        let mut deps: Vec<_> = self.dependencies.iter().map(String::as_str).collect();
        let bounds = &self.uses_from_macos_bounds;
        if !bounds.is_empty() && bounds.len() != self.uses_from_macos.len() {
            return Err("misaligned uses_from_macos_bounds".into());
        }
        for (i, dep) in self.uses_from_macos.iter().enumerate() {
            if !tag.ends_with("_linux") {
                let Some(since) = bounds.get(i).and_then(|b| b.since.as_deref()) else {
                    continue;
                };
                let target = tag.strip_prefix("arm64_").unwrap_or(tag);
                let release =
                    |s| macos_release(s).ok_or_else(|| format!("unknown macOS release {s}"));
                if release(target)? >= release(since)? {
                    continue;
                }
            }
            match dep {
                Dependency::Name(name) => deps.push(name),
                Dependency::Tagged(map) => deps.extend(
                    map.iter()
                        .filter(|(_, tags)| tags.runtime())
                        .map(|(name, _)| name.as_str()),
                ),
            }
        }
        Ok(deps)
    }
}
