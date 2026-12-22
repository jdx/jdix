use super::Error;
use serde::de::{self, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lock {
    version: u64,
    pub root: String,
    #[serde(deserialize_with = "nodes")]
    pub nodes: BTreeMap<String, Node>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Node {
    #[serde(default, deserialize_with = "unique")]
    pub inputs: BTreeMap<String, Input>,
    #[serde(default = "is_flake")]
    pub flake: bool,
    #[serde(default, deserialize_with = "attrs")]
    pub locked: Option<Attrs>,
    #[serde(default, deserialize_with = "attrs")]
    pub original: Option<Attrs>,
    // Missing and [] are distinct. An empty parent edge path names
    // the root of the lock graph. Reject null and non-root parents.
    #[serde(default, deserialize_with = "parent")]
    parent: Option<Vec<String>>,
}

fn nodes<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, Node>, D::Error> {
    let nodes: BTreeMap<String, Object<Node>> = unique(d)?;
    Ok(nodes
        .into_iter()
        .map(|(id, Object(node))| (id, node))
        .collect())
}

fn parent<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(d).map(Some)
}

impl Node {
    // Only a pure sequence of 1–64 parent components. The verified
    // snapshot must prove the exact depth before loading the ancestor.
    pub(super) fn ancestor(&self) -> Option<&str> {
        if self.parent.as_ref()?.is_empty() && self.flake && self.original == self.locked {
            let attrs = self.locked.as_ref()?;
            if attrs.len() == 2 && attrs.get("type")?.as_str()? == "path" {
                let path = attrs.get("path")?.as_str()?;
                if path.len() <= 191 && path.split('/').all(|part| part == "..") {
                    return Some(path);
                }
            }
        }
        None
    }
}

fn is_flake() -> bool {
    true
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum Input {
    Direct(String),
    Follows(Vec<String>),
}

pub(super) type Attrs = BTreeMap<String, serde_json::Value>;

fn attrs<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Attrs>, D::Error> {
    let attrs: Attrs = unique(d)?;
    if attrs
        .values()
        .any(|v| !v.is_string() && !v.is_u64() && !v.is_boolean())
    {
        return Err(de::Error::custom("expected flat fetcher attributes"));
    }
    Ok(Some(attrs))
}

// Serde accepts positional arrays for derived structs. Require objects even
// for an empty node, and reject repeated labels, input names and source keys.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(Fields(PhantomData))
    }
}

fn unique<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Unique<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object with unique keys")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut result = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if result.insert(key, value).is_some() {
                    return Err(de::Error::custom("duplicate key"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Unique(PhantomData))
}

pub(super) fn parse(text: &str) -> Result<Lock, Error> {
    if text.len() > 256 * 1024 {
        return Err(Error::Limit);
    }
    let Object(lock) =
        serde_json::from_str::<Object<Lock>>(text).map_err(|_| Error::InvalidLock)?;
    if lock.version != 7 {
        return Err(Error::UnsupportedVersion(lock.version));
    }
    if lock.nodes.len() > super::MAX_NODES {
        return Err(Error::Limit);
    }
    check_name(&lock.root)?;
    if !lock.nodes.contains_key(&lock.root) {
        return Err(Error::MissingNode(lock.root));
    }
    let mut remaining: usize = 4096;
    let mut has_ancestor = false;
    for (id, node) in &lock.nodes {
        check_name(id)?;
        if node.parent.is_some() {
            if has_ancestor
                || node.ancestor().is_none()
                || id == &lock.root
                || !lock.nodes[&lock.root]
                    .inputs
                    .values()
                    .any(|edge| matches!(edge,Input::Direct(target) if target==id))
            {
                return Err(Error::UnsupportedSource(id.clone()));
            }
            has_ancestor = true;
        }
        remaining = remaining
            .checked_sub(node.inputs.len())
            .ok_or(Error::Limit)?;
        if !node.flake && !node.inputs.is_empty() {
            return Err(Error::InvalidLock);
        }
        for (name, edge) in &node.inputs {
            check_input(name)?;
            match edge {
                Input::Direct(id) => check_name(id)?,
                Input::Follows(path) => {
                    if path.len() > 64 {
                        return Err(Error::Limit);
                    }
                    for part in path {
                        check_input(part)?;
                    }
                }
            }
        }
    }
    Ok(lock)
}

fn check_name(name: &str) -> Result<(), Error> {
    if name.len() > 256 {
        return Err(Error::Limit);
    }
    if name.is_empty() || name.contains(char::is_control) {
        return Err(Error::InvalidLock);
    }
    Ok(())
}

fn check_input(name: &str) -> Result<(), Error> {
    check_name(name)?;
    if name == "self" || name.contains('/') {
        return Err(Error::InvalidLock);
    }
    Ok(())
}
