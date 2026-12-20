use std::{
    borrow::{Borrow, Cow},
    collections::HashMap,
    ops::Deref,
    rc::Rc,
};

// Keep each field to two words (a name and a thunk index). Large nixpkgs
// sets copy millions of entries, but only use tens of thousands of names.
// The shared payload borrows parsed text and owns computed bytes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FieldName<'a>(Rc<Cow<'a, [u8]>>);

// Only intern syntax names, whose bytes already live for the whole evaluation.
// Computed strings can be dropped with their last field.
#[derive(Default)]
pub(super) struct Names<'a> {
    interned: HashMap<&'a str, FieldName<'a>>,
    // Repeated calls usually bind the exact same parsed keys. A small
    // direct-mapped cache avoids hashing them on every call. Both string
    // slices live for the whole evaluation. Even a collision can only
    // cause another interned lookup.
    recent: Vec<Option<(&'a str, FieldName<'a>)>>,
}

impl<'a> Names<'a> {
    pub(super) fn parsed(&mut self, name: &'a str) -> FieldName<'a> {
        // Limit the cache to 96 KiB on 64-bit targets. Small expressions
        // keep only the intern table. Ignore low allocator alignment bits.
        const SIZE: usize = 4096;
        if self.recent.is_empty() && self.interned.len() >= 128 {
            self.recent.resize(SIZE, None);
        }
        let index = name.as_ptr().addr() / 16 % SIZE;
        if let Some(Some((cached, value))) = self.recent.get(index)
            && std::ptr::eq(*cached, name)
        {
            return value.clone();
        }
        let value = self
            .interned
            .entry(name)
            .or_insert_with(|| FieldName(Rc::new(Cow::Borrowed(name.as_bytes()))));
        if let Some(slot) = self.recent.get_mut(index) {
            *slot = Some((name, value.clone()));
        }
        value.clone()
    }
}

impl<'a> FieldName<'a> {
    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub(super) fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    pub(super) fn try_str(&self) -> crate::Result<&str> {
        self.as_str()
            .ok_or(crate::Error::Unsupported("non-UTF-8 string"))
    }

    pub(super) fn to_head(&self) -> super::Head<'a> {
        match self.as_str() {
            Some(text) => super::Head::String(text.into()),
            None => super::Head::ByteString(Rc::from(self.as_bytes()), None),
        }
    }
}

impl Deref for FieldName<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for FieldName<'_> {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Borrow<[u8]> for FieldName<'_> {
    fn borrow(&self) -> &[u8] {
        self
    }
}

impl PartialEq<str> for FieldName<'_> {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for FieldName<'_> {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<[u8]> for FieldName<'_> {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl std::fmt::Display for FieldName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

impl From<String> for FieldName<'_> {
    fn from(s: String) -> Self {
        Self(Rc::new(Cow::Owned(s.into_bytes())))
    }
}

impl From<&str> for FieldName<'_> {
    fn from(s: &str) -> Self {
        Self(Rc::new(Cow::Owned(s.as_bytes().to_vec())))
    }
}

impl From<Vec<u8>> for FieldName<'_> {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Rc::new(Cow::Owned(bytes)))
    }
}

impl From<&[u8]> for FieldName<'_> {
    fn from(bytes: &[u8]) -> Self {
        Self(Rc::new(Cow::Owned(bytes.to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use super::{FieldName, Names, Rc};

    #[test]
    fn distinct_bindings_reuse_one_parsed_name() {
        let left = "café".to_string();
        let right = left.clone();
        let mut names = Names::default();
        let a = names.parsed(&left);
        let b = names.parsed(&right);
        assert!(Rc::ptr_eq(&a.0, &b.0));
        assert_eq!(size_of::<FieldName>(), size_of::<usize>());
        let mut set = std::collections::BTreeSet::from([FieldName::from("z"), a]);
        assert!(!set.insert(FieldName::from(right.clone())));
        assert_eq!(set.first().unwrap().as_str(), Some("café"));
    }

    #[test]
    fn cached_names_check_the_length_even_at_the_same_address() {
        let keys: Vec<_> = (0..128).map(|i| format!("key{i}")).collect();
        let mut names = Names::default();
        for key in &keys {
            names.parsed(key);
        }
        let name = "prefix-longer";
        let full = names.parsed(name);
        assert!(!names.recent.is_empty());
        assert_eq!(names.parsed(&name[..6]).as_str(), Some("prefix"));
        let restored = names.parsed(name);
        assert!(Rc::ptr_eq(&restored.0, &full.0));
        assert_eq!(names.parsed(name).as_str(), Some(name));
    }

    #[test]
    fn clones_share_text_and_order_by_name_regardless_of_storage() {
        let source = "same".to_owned();
        let parsed = Names::default().parsed(&source);
        let generated = FieldName::from(source.clone());
        assert_eq!(parsed.clone().as_ptr(), source.as_ptr());
        assert_eq!(generated.clone().as_ptr(), generated.as_ptr());
        assert!(parsed == generated);
        assert!(parsed.cmp(&generated).is_eq());
    }
}
