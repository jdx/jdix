//! Large catalogs consist of tables of small records. Validate every
//! record, but retain only its borrowed source until a field is forced.
use super::{Eval, Head, Thunk};
use crate::{Error, Result};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, fmt, rc::Rc};

// A pinned nixpkgs R catalog and its three companions contain 33,938
// entries totaling 7,722,126 bytes. Count overwritten entries too.
const MAX_DOCUMENTS: usize = 4;
const MIN_COMPANION: usize = 64 << 10;
const MAX_TABLES: usize = 32;
const MAX_RECORDS: usize = 40_960;
const MAX_RECORD_BYTES: usize = 8192;
const MAX_KEY: usize = 512;
const MAX_FORCED_BYTES: usize = 1 << 20;

#[derive(Default)]
pub(in crate::eval) struct Manifest<'a> {
    documents: Vec<(&'a str, Head<'a>)>,
    records: usize,
    forced: usize,
}

impl<'a> Manifest<'a> {
    pub(super) fn lookup(&self, text: &str) -> Option<Head<'a>> {
        self.documents
            .iter()
            .find(|(source, _)| *source == text)
            .map(|(_, value)| value.clone())
    }
}

impl<'a> Eval<'a> {
    // Only archive reads in verified closures may supply borrowed records.
    // Require a large catalog first, then allow up to three companion
    // tables, all sharing the same source, record and forcing budgets.
    pub(in crate::eval) fn index_manifest(&mut self, source: &'a str) -> bool {
        let size = source.len();
        if size < MIN_COMPANION
            || (self.manifest.documents.is_empty() && size <= crate::archive::STANDARD_JSON_BYTES)
        {
            return false;
        }
        // Distinct paths and trees can contain identical data. Charge the
        // comparison, but spend catalog bytes and record slots only once.
        if self.charge(size).is_err() {
            return false;
        }
        if self.manifest.lookup(source).is_some() {
            return true;
        }
        let docs = &self.manifest.documents;
        if (!docs.is_empty() && size > crate::archive::STANDARD_JSON_BYTES)
            || docs.len() >= MAX_DOCUMENTS
            || docs.iter().map(|(s, _)| s.len()).sum::<usize>() + size
                > crate::archive::MAX_MANIFEST
        {
            return false;
        }
        let before = self.heap.len();
        let Ok(value) = self.parse_manifest(source) else {
            // Invalid candidates remain ordinary text. Drop any partial
            // table, without refunding the work spent validating it.
            self.heap.truncate(before);
            return false;
        };
        self.manifest.documents.push((source, value));
        true
    }

    fn parse_manifest(&mut self, source: &'a str) -> Result<Head<'a>> {
        let document = source.strip_prefix('\u{feff}').unwrap_or(source);
        let mut parser = serde_json::Deserializer::from_str(document);
        let available = MAX_RECORDS - self.manifest.records;
        let mut remaining = available;
        let root = Index {
            eval: self,
            remaining: &mut remaining,
            root: true,
        };
        let value = root
            .deserialize(&mut parser)
            .and_then(|value| parser.end().map(|()| value));
        if remaining == available {
            return Err(Error::Limit);
        }
        let value = value.map_err(|_| Error::Limit)?;
        self.manifest.records += available - remaining;
        Ok(value)
    }

    pub(in crate::eval) fn json_record(&mut self, record: &str) -> Result<Head<'a>> {
        if self.manifest.forced + record.len() > MAX_FORCED_BYTES {
            return Err(Error::Limit);
        }
        self.manifest.forced += record.len();
        self.charge(record.len())?;
        self.json_value(record, 2)
    }
}

struct Index<'e, 'a> {
    eval: &'e mut Eval<'a>,
    remaining: &'e mut usize,
    root: bool,
}

impl<'a> DeserializeSeed<'a> for Index<'_, 'a> {
    type Value = Head<'a>;
    fn deserialize<D: Deserializer<'a>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'a> Visitor<'a> for Index<'_, 'a> {
    type Value = Head<'a>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("record table")
    }
    fn visit_map<M: MapAccess<'a>>(self, mut map: M) -> std::result::Result<Self::Value, M::Error> {
        let mut fields = BTreeMap::new();
        let mut tables = MAX_TABLES;
        while let Some(key) = map.next_key::<String>()? {
            let count = if self.root {
                &mut tables
            } else {
                &mut *self.remaining
            };
            if *count == 0
                || key.len() > MAX_KEY
                || key.contains('\0')
                || key == "$serde_json::private::Number"
            {
                return Err(de::Error::custom("invalid manifest key"));
            }
            *count -= 1;
            self.eval
                .charge_insert(&key, fields.len())
                .map_err(|_| de::Error::custom("manifest limit"))?;
            let thunk = if self.root {
                let value = map.next_value_seed(Index {
                    eval: self.eval,
                    remaining: self.remaining,
                    root: false,
                })?;
                Thunk::Done(value)
            } else {
                let record = map.next_value::<&RawValue>()?.get();
                if record.len() > MAX_RECORD_BYTES || !record.starts_with(['{', '"']) {
                    return Err(de::Error::custom("invalid manifest record"));
                }
                // The ordinary decoder checks every value, even overwritten
                // duplicates. Its temporary arena entries never escape.
                let start = self.eval.heap.len();
                let checked = self.eval.json_value(record, 2);
                self.eval.heap.truncate(start);
                if checked.is_err() {
                    return Err(de::Error::custom("invalid manifest record"));
                }
                Thunk::JsonRecord(record)
            };
            fields.insert(key.into(), self.eval.push(thunk));
        }
        Ok(Head::Set(Rc::new(fields.into_iter().collect())))
    }
}
