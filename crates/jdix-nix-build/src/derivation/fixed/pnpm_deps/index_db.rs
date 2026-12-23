//! The package indexes of a pnpm 11 or 12 store as nixpkgs keeps them: the SQL text
//! that recreates `index.db`, whose binary format has bytes that depend on how
//! it was written.
//!
//! The table has one row for each package, with the `MessagePack` that msgpackr
//! writes for JavaScript objects: each distinct list of keys is a record, which
//! is defined where it is first used and has a one-byte name after that.

use super::super::{set_mode, tar::invalid};
use super::{Pnpm, TarEntry};
use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const HEAD: &str = "PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
";
/// The schema, as pnpm 11 spells it.
const TABLE_11: &str = "CREATE TABLE package_index (
          key TEXT PRIMARY KEY,
          data BLOB NOT NULL
        ) WITHOUT ROWID
      ;
";
/// The same for pnpm 12.
const TABLE_12: &str = "CREATE TABLE package_index (
              key TEXT PRIMARY KEY,
              data BLOB NOT NULL
            ) WITHOUT ROWID;
";

/// What is kept of a `package.json`, in this order after the version. Only pnpm
/// 12 keeps `gypfile`.
const FIELDS: [&str; 15] = [
    "bin",
    "bundledDependencies",
    "bundleDependencies",
    "cpu",
    "dependencies",
    "devDependencies",
    "directories",
    "engines",
    "gypfile",
    "libc",
    "name",
    "optionalDependencies",
    "os",
    "peerDependencies",
    "peerDependenciesMeta",
];
const SCRIPTS: [&str; 3] = ["preinstall", "install", "postinstall"];

/// Keys that JavaScript or msgpackr give a meaning of their own.
const REFUSED_KEYS: [&str; 3] = ["__proto__", "__keys__", "constructor"];

/// Most commas in a `package.json`, and most opening brackets and braces. Each
/// value follows one of them, so together they bound its memory.
const MAX_VALUES: usize = 1 << 20;
const MAX_COLLECTIONS: usize = 1 << 18;

/// JavaScript's `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A JSON value as JavaScript has it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Js {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Js>),
    /// The keys are distinct and in the order of `Object.keys`.
    Object(Vec<(String, Js)>),
}

impl Js {
    /// `JSON.parse`, except that it refuses what serde refuses and documents
    /// with too many values.
    pub(super) fn parse(text: &str) -> serde_json::Result<Self> {
        let count = |bytes: &[u8]| text.bytes().filter(|byte| bytes.contains(byte)).count();
        if count(b",") > MAX_VALUES || count(b"[{") > MAX_COLLECTIONS {
            return Err(Error::custom("too many values"));
        }
        serde_json::from_str(text)
    }

    fn object(fields: Vec<(String, Js)>) -> Self {
        // A repeated key keeps its first place and its last value.
        let mut places = BTreeMap::new();
        let mut distinct: Vec<(String, Js)> = Vec::with_capacity(fields.len());
        for (key, value) in fields {
            if let Some(&place) = places.get(&key) {
                let (_, old): &mut (String, Js) = &mut distinct[place];
                *old = value;
            } else {
                places.insert(key.clone(), distinct.len());
                distinct.push((key, value));
            }
        }
        // Array indexes come first, in their own order.
        distinct.sort_by_key(|(key, _)| array_index(key).map_or(u64::MAX, u64::from));
        Self::Object(distinct)
    }

    pub(super) fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(fields) => fields
                .iter()
                .find_map(|(name, value)| (name == key).then_some(value)),
            _ => None,
        }
    }

    pub(super) fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(value) => *value,
            Self::Number(value) => *value != 0.0,
            Self::Text(text) => !text.is_empty(),
            Self::List(_) | Self::Object(_) => true,
        }
    }
}

/// The number of a key that JavaScript takes for the index of an array.
fn array_index(key: &str) -> Option<u32> {
    let number = key
        .parse::<u32>()
        .ok()
        .filter(|&number| number < u32::MAX)?;
    (number.to_string() == key).then_some(number)
}

impl<'de> Deserialize<'de> for Js {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Values;

        impl<'de> Visitor<'de> for Values {
            type Value = Js;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_unit<E: Error>(self) -> Result<Js, E> {
                Ok(Js::Null)
            }

            fn visit_bool<E: Error>(self, value: bool) -> Result<Js, E> {
                Ok(Js::Bool(value))
            }

            fn visit_u64<E: Error>(self, value: u64) -> Result<Js, E> {
                Ok(Js::Number(value as f64))
            }

            fn visit_i64<E: Error>(self, value: i64) -> Result<Js, E> {
                Ok(Js::Number(value as f64))
            }

            fn visit_f64<E: Error>(self, value: f64) -> Result<Js, E> {
                Ok(Js::Number(value))
            }

            fn visit_str<E: Error>(self, value: &str) -> Result<Js, E> {
                Ok(Js::Text(value.to_owned()))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Js, A::Error> {
                let mut list = Vec::new();
                while let Some(item) = items.next_element()? {
                    list.push(item);
                }
                Ok(Js::List(list))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Js, A::Error> {
                let mut object = Vec::new();
                while let Some(field) = fields.next_entry()? {
                    object.push(field);
                }
                Ok(Js::object(object))
            }
        }

        deserializer.deserialize_any(Values)
    }
}

/// Whether a package's manifest has a script that runs when it is installed.
pub(super) fn has_install_script(manifest: &Js) -> bool {
    manifest.get("scripts").is_some_and(|scripts| {
        SCRIPTS
            .iter()
            .any(|name| scripts.get(name).is_some_and(Js::truthy))
    })
}

/// What pnpm keeps of a package's manifest. pnpm 12 keeps the version as it is,
/// and empty scripts.
pub(super) fn bundled_manifest(manifest: &Js, pnpm: Pnpm) -> io::Result<Js> {
    if !matches!(manifest, Js::Object(_)) {
        return Err(invalid("package.json is not an object"));
    }
    let kept = |object: &Js, keys: &[&str], keep: fn(&Js) -> bool| -> Vec<(String, Js)> {
        keys.iter()
            .filter_map(|&key| {
                let value = object.get(key).filter(|value| keep(value))?;
                Some((key.to_owned(), value.clone()))
            })
            .collect()
    };
    let present = |value: &Js| *value != Js::Null;
    let mut fields = kept(manifest, &FIELDS, present);
    if pnpm != Pnpm::V12 {
        fields.retain(|(name, _)| name != "gypfile");
    }
    let script = match pnpm {
        Pnpm::V12 => present,
        _ => Js::truthy,
    };
    let scripts = manifest
        .get("scripts")
        .map(|scripts| kept(scripts, &SCRIPTS, script))
        .unwrap_or_default();
    let mut bundled = kept(manifest, &["version"], present);
    if pnpm != Pnpm::V12 {
        if fields.is_empty() && scripts.is_empty() {
            return Ok(Js::Undefined);
        }
        let version = match bundled.pop() {
            None => "0.0.0".to_owned(),
            Some((_, Js::Text(version))) => clean_version(&version).unwrap_or(version),
            Some(_) => return Err(invalid("package.json: version is not a string")),
        };
        bundled.push(("version".to_owned(), Js::Text(version)));
    }
    bundled.extend(fields);
    if !scripts.is_empty() {
        bundled.push(("scripts".to_owned(), Js::Object(scripts)));
    }
    if bundled.is_empty() {
        return Ok(Js::Undefined);
    }
    Ok(Js::Object(bundled))
}

/// `clean` of the npm package semver with its loose rules, which gives a version
/// without its build, or nothing if the text is none.
fn clean_version(text: &str) -> Option<String> {
    let space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let text = text
        .trim_matches(space)
        .trim_start_matches(|c| c == '=' || c == 'v' || space(c));
    if text.len() > 256 {
        return None;
    }
    let identifiers = |text: &str| {
        text.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    let text = match text.split_once('+') {
        Some((_, build)) if !identifiers(build) => return None,
        Some((text, _)) => text,
        None => text,
    };
    let number = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse::<u64>().ok())
            .flatten()
            .filter(|&number| number <= MAX_SAFE_INTEGER)
    };
    let mut parts = text.splitn(3, '.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let rest = parts.next()?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    // The hyphen before a prerelease is optional, so it can start with digits
    // that would otherwise belong to the patch.
    let (patch, pre) = (1..=digits).rev().find_map(|end| {
        let (patch, pre) = rest.split_at(end);
        [pre.strip_prefix('-'), Some(pre)]
            .into_iter()
            .flatten()
            .find(|text| identifiers(text))
            .or(pre.is_empty().then_some(pre))
            .map(|pre| (patch, pre))
    })?;
    let mut version = format!("{major}.{minor}.{}", number(patch)?);
    for (index, part) in pre.split('.').filter(|part| !part.is_empty()).enumerate() {
        version.push(if index == 0 { '-' } else { '.' });
        match number(part).filter(|&number| number < MAX_SAFE_INTEGER) {
            Some(number) => version.push_str(&number.to_string()),
            None => version.push_str(part),
        }
    }
    Some(version)
}

/// A file of a package.
#[derive(Clone)]
pub(super) struct IndexedFile {
    digest: [u8; 64],
    mode: u32,
    size: u64,
}

impl IndexedFile {
    pub(super) fn new(digest: [u8; 64], entry: &TarEntry) -> Self {
        Self {
            digest,
            mode: entry.mode,
            size: entry.size,
        }
    }

    /// The same file after pnpm wrote it to a directory.
    pub(super) fn unpacked(&self) -> Self {
        let mode = match self.mode & 0o111 {
            0 => 0o644,
            _ => 0o755,
        };
        Self {
            mode,
            ..self.clone()
        }
    }
}

/// What the index says about a package from a Git host.
#[derive(Clone, Copy)]
pub(super) struct Prepare {
    pub(super) required: bool,
    /// Whether pnpm 11 only adds that to the index of the tarball.
    pub(super) is_last: bool,
}

/// The index of a package, with its files in the order in which pnpm lists them.
/// One from a Git host also tells whether it `requires_prepare`.
pub(super) fn package_index(
    pnpm: Pnpm,
    requires_build: bool,
    requires_prepare: Option<Prepare>,
    manifest: &Js,
    files: &[(String, IndexedFile)],
) -> io::Result<Vec<u8>> {
    let mut encoder = Encoder::new();
    let requires_build = Js::Bool(requires_build);
    let algorithm = Js::Text("sha512".into());
    let prepare = Js::Bool(requires_prepare.is_some_and(|prepare| prepare.required));
    let is_last = requires_prepare.is_some_and(|prepare| prepare.is_last);
    let mut fields = match pnpm {
        Pnpm::V12 => vec![
            ("algo", &algorithm),
            ("requiresBuild", &requires_build),
            ("manifest", manifest),
        ],
        _ => vec![
            ("requiresBuild", &requires_build),
            ("manifest", manifest),
            ("algo", &algorithm),
        ],
    };
    if requires_prepare.is_some() && !is_last {
        let after = fields.iter().position(|(key, _)| *key == "requiresBuild");
        fields.insert(after.map_or(0, |at| at + 1), ("requiresPrepare", &prepare));
    }
    // pnpm 12 leaves out a manifest without fields.
    fields.retain(|(_, value)| pnpm != Pnpm::V12 || **value != Js::Undefined);
    let mut keys: Vec<_> = fields.iter().map(|&(key, _)| key).collect();
    keys.push("files");
    if is_last {
        keys.push("requiresPrepare");
    }
    encoder.record(&keys)?;
    for (_, value) in fields {
        encoder.value(value)?;
    }
    encoder.length(files.len(), 0x80, 0xde)?;
    let order = match pnpm {
        Pnpm::V12 => ["digest", "mode", "size", "checkedAt"],
        _ => ["checkedAt", "digest", "mode", "size"],
    };
    for (name, file) in files {
        encoder.text(name)?;
        encoder.record(&order)?;
        for field in order {
            match field {
                "digest" => encoder.text(&hex::encode(file.digest))?,
                "mode" => encoder.number(file.mode.into()),
                "size" => encoder.number(file.size as f64),
                // The time that `pnpm-fixup-state-db` gives every file.
                _ => encoder.number(0.0),
            }
        }
    }
    if is_last {
        encoder.value(&prepare)?;
    }
    Ok(encoder.bytes)
}

/// Writes `MessagePack` as msgpackr does with `useRecords` and `moreTypes`.
struct Encoder {
    bytes: Vec<u8>,
    /// The names of the records that can be used again, and those in the order
    /// they were defined in.
    names: BTreeMap<Vec<String>, u8>,
    defined: VecDeque<Vec<String>>,
    next: u8,
}

/// Names of records are from 0x40 on, and used again after this many.
const RECORDS: u8 = 0x40;

impl Encoder {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            names: BTreeMap::new(),
            defined: VecDeque::new(),
            next: 0,
        }
    }

    fn value(&mut self, value: &Js) -> io::Result<()> {
        match value {
            Js::Undefined => self.bytes.extend([0xd4, 0, 0]),
            Js::Null => self.bytes.push(0xc0),
            Js::Bool(value) => self.bytes.push(0xc2 | u8::from(*value)),
            Js::Number(value) => self.number(*value),
            Js::Text(text) => self.text(text)?,
            Js::List(items) => {
                self.length(items.len(), 0x90, 0xdc)?;
                for item in items {
                    self.value(item)?;
                }
            }
            Js::Object(fields) => {
                let keys: Vec<_> = fields.iter().map(|(key, _)| key.as_str()).collect();
                self.record(&keys)?;
                for (_, value) in fields {
                    self.value(value)?;
                }
            }
        }
        Ok(())
    }

    /// Start a record with these keys. Its values come next.
    fn record(&mut self, keys: &[&str]) -> io::Result<()> {
        if let Some(key) = keys.iter().find(|key| REFUSED_KEYS.contains(key)) {
            return Err(invalid(format!("package.json: unsupported key {key}")));
        }
        let keys: Vec<String> = keys.iter().map(|&key| key.to_owned()).collect();
        if let Some(&name) = self.names.get(&keys) {
            self.bytes.push(name);
            return Ok(());
        }
        let name = RECORDS + self.next;
        self.next = (self.next + 1) % RECORDS;
        self.bytes.extend([0xd4, 0x72, name]);
        self.length(keys.len(), 0x90, 0xdc)?;
        for key in &keys {
            self.text(key)?;
        }
        if self.defined.len() >= RECORDS.into()
            && let Some(oldest) = self.defined.pop_front()
        {
            self.names.remove(&oldest);
        }
        self.names.insert(keys.clone(), name);
        self.defined.push_back(keys);
        Ok(())
    }

    /// The length of a list or a map: in the byte `small` up to 15, and else
    /// after the byte `large` or the one that follows it.
    fn length(&mut self, len: usize, small: u8, large: u8) -> io::Result<()> {
        let len = u32::try_from(len).map_err(|_| invalid("too many values"))?;
        match len {
            0..0x10 => self.bytes.push(small | len as u8),
            0x10..0x1_0000 => {
                self.bytes.push(large);
                self.bytes.extend((len as u16).to_be_bytes());
            }
            _ => {
                self.bytes.push(large + 1);
                self.bytes.extend(len.to_be_bytes());
            }
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> io::Result<()> {
        let len = u32::try_from(text.len()).map_err(|_| invalid("text is too long"))?;
        match len {
            0..0x20 => self.bytes.push(0xa0 | len as u8),
            0x20..0x100 => self.bytes.extend([0xd9, len as u8]),
            0x100..0x1_0000 => {
                self.bytes.push(0xda);
                self.bytes.extend((len as u16).to_be_bytes());
            }
            _ => {
                self.bytes.push(0xdb);
                self.bytes.extend(len.to_be_bytes());
            }
        }
        self.bytes.extend(text.as_bytes());
        Ok(())
    }

    /// An integer in the smallest form that holds it, and anything else as a
    /// double.
    fn number(&mut self, value: f64) {
        let integer = value as i64;
        let exact = integer as f64 == value;
        // Bytes from 0x40 on are names of records.
        if exact && (-0x20..0x40).contains(&integer) {
            self.bytes.push(integer as u8);
        } else if exact && let Ok(integer) = u8::try_from(integer) {
            self.bytes.extend([0xcc, integer]);
        } else if exact && let Ok(integer) = u16::try_from(integer) {
            self.bytes.push(0xcd);
            self.bytes.extend(integer.to_be_bytes());
        } else if exact && let Ok(integer) = u32::try_from(integer) {
            self.bytes.push(0xce);
            self.bytes.extend(integer.to_be_bytes());
        } else if exact && let Ok(integer) = i8::try_from(integer) {
            self.bytes.push(0xd0);
            self.bytes.extend(integer.to_be_bytes());
        } else if exact && let Ok(integer) = i16::try_from(integer) {
            self.bytes.push(0xd1);
            self.bytes.extend(integer.to_be_bytes());
        } else if exact && let Ok(integer) = i32::try_from(integer) {
            self.bytes.push(0xd2);
            self.bytes.extend(integer.to_be_bytes());
        } else {
            self.bytes.push(0xcb);
            self.bytes.extend(value.to_be_bytes());
        }
    }
}

/// The rows of the table, kept on disk until all of them can be sorted.
pub(super) struct IndexDb {
    path: PathBuf,
    table: &'static str,
    spool: BufWriter<fs::File>,
    written: u64,
    /// Where each key's row is.
    rows: BTreeMap<String, (u64, u64)>,
}

impl IndexDb {
    pub(super) fn create(path: PathBuf, pnpm: Pnpm) -> io::Result<Self> {
        Ok(Self {
            table: match pnpm {
                Pnpm::V12 => TABLE_12,
                _ => TABLE_11,
            },
            spool: BufWriter::new(fs::File::create_new(&path)?),
            path,
            written: 0,
            rows: BTreeMap::new(),
        })
    }

    /// The row of a package, given the integrity of its tarball and its name.
    pub(super) fn row(integrity: &str, id: &str, index: &[u8]) -> String {
        // SQLite's shell writes the tab in the key as an escape. Neither part
        // has a character that needs another one.
        format!(
            "INSERT INTO package_index VALUES(unistr('{integrity}\\u0009{id}'),X'{}');\n",
            hex::encode(index)
        )
    }

    pub(super) fn add(&mut self, integrity: &str, id: &str, row: &str) -> io::Result<()> {
        let len = row.len() as u64;
        self.spool.write_all(row.as_bytes())?;
        let key = format!("{integrity}\t{id}");
        if self.rows.insert(key, (self.written, len)).is_some() {
            return Err(invalid(format!(
                "{} is in the lockfile twice",
                jdix_core::redact::named(id)
            )));
        }
        self.written += len;
        Ok(())
    }

    /// Write the dump to `out`, in the order of the keys.
    pub(super) fn finish(self, out: &Path) -> io::Result<()> {
        drop(
            self.spool
                .into_inner()
                .map_err(io::IntoInnerError::into_error)?,
        );
        let mut spool = fs::File::open(&self.path)?;
        let mut dump = BufWriter::new(fs::File::create_new(out)?);
        write!(dump, "{HEAD}{}", self.table)?;
        let count = self.rows.len();
        for (offset, len) in self.rows.into_values() {
            spool.seek(SeekFrom::Start(offset))?;
            io::copy(&mut (&mut spool).take(len), &mut dump)?;
        }
        // `pnpm-fixup-state-db` has SQLite count the rows, and each key is one.
        write!(
            dump,
            "ANALYZE sqlite_schema;\n\
             INSERT INTO sqlite_stat1 VALUES('package_index','package_index','{count} 1');\n\
             COMMIT;\n"
        )?;
        dump.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        fs::remove_file(&self.path)?;
        set_mode(out, 0o444)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Js {
        Js::Text(text.into())
    }

    fn object(fields: &[(&str, Js)]) -> Js {
        Js::Object(
            fields
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn bundled(text: &str) -> Js {
        bundled_manifest(&Js::parse(text).unwrap(), Pnpm::V11).unwrap()
    }

    fn encoded(value: &Js) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.value(value).unwrap();
        encoder.bytes
    }

    #[test]
    fn cleans_versions_as_semver_does() {
        for (text, clean) in [
            ("1.2.3", Some("1.2.3")),
            (" =v1.2.3\n", Some("1.2.3")),
            ("01.2.3-rc.01+build.5", Some("1.2.3-rc.1")),
            ("1.2.3beta", Some("1.2.3-beta")),
            ("1.2.3-", Some("1.2.3--")),
            ("1.2.34.5", Some("1.2.3-4.5")),
            ("9007199254740991.0.0", Some("9007199254740991.0.0")),
            ("9007199254740992.0.0", None),
            ("1.2", None),
            ("1.2.3-a..b", None),
            ("1.2.3+", None),
            ("latest", None),
        ] {
            assert_eq!(clean_version(text).as_deref(), clean, "{text:?}");
        }
        assert_eq!(clean_version(&format!("1.2.3-{}", "a".repeat(251))), None);
    }

    #[test]
    fn keeps_some_fields_of_a_manifest_in_their_order() {
        let manifest = bundled(
            r#"{"scripts":{"postinstall":"b","test":"t","install":"","preinstall":"a"},
                "os":null,"name":"x","description":"d","bin":{"b":"1","10":"2","9":"3","b":"4"},
                "version":"v1.0.0"}"#,
        );
        assert_eq!(
            manifest,
            object(&[
                ("version", text("1.0.0")),
                (
                    "bin",
                    object(&[("9", text("3")), ("10", text("2")), ("b", text("4"))])
                ),
                ("name", text("x")),
                (
                    "scripts",
                    object(&[("preinstall", text("a")), ("postinstall", text("b"))])
                ),
            ])
        );
        assert_eq!(bundled(r#"{"version":"1.0.0","main":"x"}"#), Js::Undefined);
        assert_eq!(
            bundled(r#"{"name":"x"}"#),
            object(&[("version", text("0.0.0")), ("name", text("x"))])
        );
        assert!(bundled_manifest(&Js::parse("[]").unwrap(), Pnpm::V11).is_err());
    }

    #[test]
    fn keeps_what_pnpm_12_does_of_a_manifest() {
        let bundled = |text: &str| bundled_manifest(&Js::parse(text).unwrap(), Pnpm::V12).unwrap();
        // It does not clean a version or add a missing one.
        let manifest =
            r#"{"scripts":{"install":"","test":"x"},"gypfile":false,"name":"x","version":"v1.0"}"#;
        assert_eq!(
            bundled(manifest),
            object(&[
                ("version", text("v1.0")),
                ("gypfile", Js::Bool(false)),
                ("name", text("x")),
                ("scripts", object(&[("install", text(""))])),
            ])
        );
        assert_eq!(bundled(r#"{"name":"x"}"#), object(&[("name", text("x"))]));
        assert_eq!(bundled(r#"{"license":"MIT"}"#), Js::Undefined);
        // An empty script is there, but does not run.
        let runs = |text: &str| has_install_script(&Js::parse(text).unwrap());
        assert!(!runs(manifest));
        assert!(runs(r#"{"scripts":{"postinstall":"x"}}"#));
    }

    #[test]
    fn bounds_the_values_of_a_manifest() {
        for (open, others, close, most) in [
            ("[0", ",0", "]", MAX_VALUES),
            ("[0", ",[]", "]", MAX_COLLECTIONS - 1),
        ] {
            let text = |count: usize| format!("{open}{}{close}", others.repeat(count));
            assert!(Js::parse(&text(most)).is_ok(), "{others}");
            let error = Js::parse(&text(most + 1)).unwrap_err().to_string();
            assert_eq!(error, "too many values");
        }
    }

    #[test]
    fn writes_values_in_their_smallest_form() {
        for (json, bytes) in [
            ("null", &[0xc0][..]),
            ("true", &[0xc3]),
            ("-0.0", &[0]),
            ("63", &[63]),
            // From here on a byte names a record.
            ("64", &[0xcc, 64]),
            ("256", &[0xcd, 1, 0]),
            ("65536", &[0xce, 0, 1, 0, 0]),
            ("-32", &[0xe0]),
            ("-33", &[0xd0, 0xdf]),
            ("-129", &[0xd1, 0xff, 0x7f]),
            ("-32769", &[0xd2, 0xff, 0xff, 0x7f, 0xff]),
            ("1.5", &[0xcb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0]),
            ("4294967296", &[0xcb, 0x41, 0xf0, 0, 0, 0, 0, 0, 0]),
            ("[1,\"a\"]", &[0x92, 1, 0xa1, b'a']),
            ("{}", &[0xd4, 0x72, 0x40, 0x90]),
        ] {
            assert_eq!(encoded(&Js::parse(json).unwrap()), bytes, "{json}");
        }
        for (len, start) in [
            (31, &[0xbf][..]),
            (32, &[0xd9, 32]),
            (256, &[0xda, 1, 0]),
            (65536, &[0xdb, 0, 1, 0, 0]),
        ] {
            let bytes = encoded(&Js::Text("a".repeat(len)));
            assert_eq!(bytes.len(), start.len() + len);
            assert!(bytes.starts_with(start), "{len}");
        }
        let list = encoded(&Js::List(vec![Js::Null; 16]));
        assert!(list.starts_with(&[0xdc, 0, 16, 0xc0]));
        for key in REFUSED_KEYS {
            let object = Js::parse(&format!("{{\"{key}\":1}}")).unwrap();
            assert!(Encoder::new().value(&object).is_err(), "{key}");
        }
    }

    #[test]
    fn forgets_the_oldest_of_more_records_than_have_names() {
        let mut encoder = Encoder::new();
        let mut add = |key: usize| {
            encoder.bytes.clear();
            encoder.record(&[&format!("k{key}")]).unwrap();
            encoder.bytes.clone()
        };
        for key in 0..64 {
            assert!(add(key).starts_with(&[0xd4, 0x72, 0x40 + key as u8, 0x91]));
        }
        assert_eq!(add(0), [0x40]);
        // The next one takes the first name, and the first list is new again.
        assert!(add(64).starts_with(&[0xd4, 0x72, 0x40]));
        assert_eq!(add(1), [0x41]);
        assert!(add(0).starts_with(&[0xd4, 0x72, 0x41]));
        assert_eq!(add(64), [0x40]);
        assert_eq!(add(2), [0x42]);
    }

    #[test]
    fn refuses_a_package_that_is_there_twice() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = IndexDb::create(dir.path().join("index"), Pnpm::V11).unwrap();
        let row = IndexDb::row("sha512-a", "a@1.0.0", &[0xab]);
        assert!(
            row.ends_with("(unistr('sha512-a\\u0009a@1.0.0'),X'ab');\n"),
            "{row}"
        );
        db.add("sha512-a", "a@1.0.0", &row).unwrap();
        assert!(db.add("sha512-a", "a@1.0.0", &row).is_err());
    }
}
