//! On-demand, bounded view of a local directory for `nix eval -f`.
//!
//! Files are read only as the evaluator demands them, without walking the
//! directory or building a NAR. Every resolved target is canonicalized and
//! checked to stay inside the root directory so neither `..` nor symlinks can
//! escape it.

use super::{MAX_PATH, Origin, store_name};
use crate::archive::Limits;
use crate::{Error, Result, parse};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

struct LocalFile {
    name: Box<str>,
    bytes: Box<[u8]>,
    expr: OnceCell<Result<parse::Expr>>,
}

pub(super) struct LocalDir {
    root: PathBuf,
    display_root: String,
    slots: Box<[OnceCell<LocalFile>]>,
    next_slot: Cell<usize>,
    paths: RefCell<BTreeMap<String, usize>>,
    remaining_bytes: Cell<usize>,
    module_bytes: usize,
}

impl LocalDir {
    pub(super) fn open(dir: &Path, limits: &Limits) -> Result<Self> {
        let root =
            fs::canonicalize(dir).map_err(|_| Error::MissingSource(dir.display().to_string()))?;
        if !root.is_dir() {
            return Err(Error::InvalidSourcePath);
        }
        let display_root = root
            .to_str()
            .ok_or(Error::Unsupported("non-UTF-8 source directory path"))?
            .to_owned();
        let slots = (0..limits.files).map(|_| OnceCell::new()).collect();
        Ok(Self {
            root,
            display_root,
            slots,
            next_slot: Cell::new(0),
            paths: RefCell::new(BTreeMap::new()),
            remaining_bytes: Cell::new(limits.bytes),
            module_bytes: limits.module_bytes,
        })
    }

    pub(super) fn display_root(&self) -> &str {
        &self.display_root
    }

    pub(super) fn charge_bytes(&self, len: usize) -> Result<()> {
        let remaining = self
            .remaining_bytes
            .get()
            .checked_sub(len)
            .ok_or(Error::Limit)?;
        self.remaining_bytes.set(remaining);
        Ok(())
    }

    /// Exact file read without directory-to-`default.nix` fallback.
    pub(super) fn read(&self, relative: &str) -> Result<&[u8]> {
        if relative.is_empty() || !store_name(relative) {
            return Err(Error::InvalidSourcePath);
        }
        let slot = self.resolve_slot(relative, false)?;
        let entry = self.slots[slot].get().ok_or(Error::InvalidSourcePath)?;
        Ok(&entry.bytes)
    }

    /// Load and parse a Nix module. An empty path or directory resolves to
    /// `default.nix` inside that directory.
    pub(super) fn load(
        &self,
        relative: &str,
        state: &parse::ParseState,
    ) -> Result<(&str, &parse::Expr, usize)> {
        if !relative.is_empty() && !store_name(relative) {
            return Err(Error::InvalidSourcePath);
        }
        let slot = self.resolve_slot(relative, true)?;
        let entry = self.slots[slot].get().ok_or(Error::InvalidSourcePath)?;
        let name: &str = &entry.name;
        let expr = entry
            .expr
            .get_or_init(|| {
                let text = std::str::from_utf8(&entry.bytes)
                    .map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
                let file = format!("{}/{name}", self.display_root);
                let origin = Origin::local_file(name);
                parse::parse_module(text, Some(origin), state, Some(&file))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        Ok((name, expr, entry.bytes.len()))
    }

    fn resolve_slot(&self, relative: &str, allow_dir: bool) -> Result<usize> {
        if allow_dir && relative.is_empty() {
            return self.resolve_file_slot("default.nix");
        }
        if let Some(&slot) = self.paths.borrow().get(relative) {
            return Ok(slot);
        }
        let candidate = self.root.join(relative);
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(Error::MissingSource(relative.to_owned()));
            }
            Err(_) => return Err(Error::InvalidSourcePath),
        };
        if !canonical.starts_with(&self.root) {
            return Err(Error::InvalidSourcePath);
        }
        let meta = fs::metadata(&canonical).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                Error::MissingSource(relative.to_owned())
            } else {
                Error::InvalidSourcePath
            }
        })?;
        if meta.is_dir() {
            if !allow_dir {
                return Err(Error::Unsupported("reading a directory as a file"));
            }
            let nested = format!("{relative}/default.nix");
            if nested.len() > MAX_PATH {
                return Err(Error::InvalidSourcePath);
            }
            return self.resolve_file_slot(&nested);
        }
        if !meta.is_file() {
            return Err(Error::InvalidSourcePath);
        }
        self.load_file_slot(relative, &canonical, meta.len())
    }

    fn resolve_file_slot(&self, relative: &str) -> Result<usize> {
        if let Some(&slot) = self.paths.borrow().get(relative) {
            return Ok(slot);
        }
        let candidate = self.root.join(relative);
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(Error::MissingSource(relative.to_owned()));
            }
            Err(_) => return Err(Error::InvalidSourcePath),
        };
        if !canonical.starts_with(&self.root) {
            return Err(Error::InvalidSourcePath);
        }
        let meta = fs::metadata(&canonical).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                Error::MissingSource(relative.to_owned())
            } else {
                Error::InvalidSourcePath
            }
        })?;
        if !meta.is_file() {
            return Err(Error::InvalidSourcePath);
        }
        self.load_file_slot(relative, &canonical, meta.len())
    }

    fn load_file_slot(&self, relative: &str, canonical: &Path, meta_len: u64) -> Result<usize> {
        let remaining = self.remaining_bytes.get();
        let file_limit = self.module_bytes.min(remaining);
        if meta_len > file_limit as u64 {
            return Err(Error::Limit);
        }
        let mut file = File::open(canonical).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                Error::MissingSource(relative.to_owned())
            } else {
                Error::InvalidSourcePath
            }
        })?;
        let mut bytes = Vec::with_capacity(meta_len as usize);
        file.by_ref()
            .take(file_limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::InvalidSourcePath)?;
        if bytes.len() > file_limit {
            return Err(Error::Limit);
        }
        let slot = self.next_slot.get();
        if slot >= self.slots.len() {
            return Err(Error::Limit);
        }
        let entry = LocalFile {
            name: relative.into(),
            bytes: bytes.into_boxed_slice(),
            expr: OnceCell::new(),
        };
        let len = entry.bytes.len();
        if self.slots[slot].set(entry).is_err() {
            return Err(Error::InvalidSourcePath);
        }
        self.next_slot.set(slot + 1);
        self.remaining_bytes.set(remaining - len);
        self.paths.borrow_mut().insert(relative.to_owned(), slot);
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use crate::bundle::{Bundle, ROOT_TREE};
    use crate::{ArchiveProfile, Error};
    use std::fs;

    #[test]
    fn parse_expression_shares_byte_budget_with_local_reads() {
        let dir = std::env::temp_dir().join(format!(
            "jdix-local-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.nix"), "123456").unwrap();
        let mut limits = ArchiveProfile::Standard.limits();
        limits.bytes = 10;
        let (bundle, _) = Bundle::from_local_dir(&dir, &limits).unwrap();
        bundle.parse_expression("12345", "main.nix").unwrap();
        // 5 bytes remain: another 6-byte expression or 6-byte file exceeds budget.
        assert!(matches!(
            bundle.parse_expression("123456", "apply.nix"),
            Err(Error::Limit)
        ));
        assert!(matches!(bundle.load(ROOT_TREE, "a.nix"), Err(Error::Limit)));
        let _ = fs::remove_dir_all(&dir);
    }
}
