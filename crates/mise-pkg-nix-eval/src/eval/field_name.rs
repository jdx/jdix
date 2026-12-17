use std::{
    borrow::{Borrow, Cow},
    collections::HashMap,
    ops::Deref,
    rc::Rc,
};

// Keep each field to two words (a name and a thunk index). Large nixpkgs
// sets copy millions of entries, but only use tens of thousands of names.
// The shared payload borrows parsed text and owns computed text.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FieldName<'a>(Rc<Cow<'a, str>>);

// Only intern syntax names, whose bytes already live for the whole evaluation.
// Computed strings can be dropped with their last field.
#[derive(Default)]
pub(super) struct Names<'a>(HashMap<&'a str, FieldName<'a>>);

impl<'a> Names<'a> {
    pub(super) fn parsed(&mut self, name: &'a str) -> FieldName<'a> {
        self.0
            .entry(name)
            .or_insert_with(|| FieldName(Rc::new(Cow::Borrowed(name))))
            .clone()
    }
}

impl Deref for FieldName<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for FieldName<'_> {
    fn as_ref(&self) -> &str {
        self
    }
}

impl Borrow<str> for FieldName<'_> {
    fn borrow(&self) -> &str {
        self
    }
}

impl PartialEq<str> for FieldName<'_> {
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}

impl From<String> for FieldName<'_> {
    fn from(s: String) -> Self {
        Self(Rc::new(Cow::Owned(s)))
    }
}

impl From<&str> for FieldName<'_> {
    fn from(s: &str) -> Self {
        s.to_string().into()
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
        assert_eq!(set.first().unwrap().as_ref(), "café");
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
