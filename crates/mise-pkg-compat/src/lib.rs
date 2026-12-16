//! Local compatibility probes for staged package trees. See README.md for limits.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::run;

/// All paths refer to the sandbox. Use only public test arguments and data.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub program: String,
    pub args: Vec<String>,
    /// Public bytes piped to the program (at most 4096). Empty uses /dev/null.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stdin: Vec<u8>,
    pub stdout: Vec<u8>,
    /// Exact set of executable file mappings, including libc.
    pub libraries: BTreeSet<String>,
    /// Expected successful descendant execs, including duplicates, in any order.
    pub children: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    #[serde(with = "schema")]
    pub schema: u32,
    pub artifact_sha256: String,
    pub tree_sha256: String,
    pub host: String,
    pub relocation_version: String,
    pub case: Case,
}

// Legacy readers accept any u32 and ignore new case fields. Use a named
// tag for piped input so they reject the report before dropping its stdin.
mod schema {
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Tag {
        Number(u32),
        Name(String),
    }

    pub fn serialize<S: Serializer>(version: &u32, serializer: S) -> Result<S::Ok, S::Error> {
        match version {
            1 => serializer.serialize_u32(1),
            2 => serializer.serialize_str("stdin-v2"),
            _ => Err(serde::ser::Error::custom("unsupported probe schema")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        match Tag::deserialize(deserializer)? {
            Tag::Number(1) => Ok(1),
            Tag::Name(name) if name == "stdin-v2" => Ok(2),
            _ => Err(serde::de::Error::custom("unsupported probe schema")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Exit,
    Stdout,
    Libraries,
    Children,
    ChildExit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub key: Key,
    pub artifact_bytes: u64,
    pub tree_bytes: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// Wall time including tracing and sandbox startup, excluding hashing.
    pub elapsed_us: u64,
    pub exit_code: Option<i32>,
    pub libraries: BTreeSet<String>,
    pub children: Vec<String>,
    /// Empty only when all expectations matched.
    pub failures: Vec<Failure>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_keys_distinguish_input_bytes() {
        let mut json = serde_json::json!({
            "schema": "stdin-v2", "artifact_sha256": "artifact", "tree_sha256": "tree",
            "host": "host", "relocation_version": "test",
            "case": {
                "program": "/filter", "args": [], "stdin": [0], "stdout": [],
                "libraries": [], "children": []
            }
        });
        let first: Key = serde_json::from_value(json.clone()).unwrap();
        let encoded = serde_json::to_value(&first).unwrap();
        assert_eq!(encoded, json);
        assert!(serde_json::from_value::<u32>(encoded["schema"].clone()).is_err());
        json["case"]["stdin"] = serde_json::json!([1]);
        let second: Key = serde_json::from_value(json.clone()).unwrap();
        assert_ne!(first, second);
        let mut unknown = json.clone();
        unknown["schema"] = serde_json::json!(3);
        assert!(serde_json::from_value::<Key>(unknown).is_err());
        json["unknown_dimension"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Key>(json).is_err());
    }

    #[test]
    fn legacy_case_round_trips_and_misspelled_input_is_rejected() {
        let mut json = serde_json::json!({
            "program": "/filter", "args": [], "stdout": [], "libraries": [], "children": []
        });
        let case: Case = serde_json::from_value(json.clone()).unwrap();
        assert!(case.stdin.is_empty());
        assert_eq!(serde_json::to_value(case).unwrap(), json);
        json["stdinn"] = serde_json::json!([42]);
        assert!(serde_json::from_value::<Case>(json).is_err());
    }
}
