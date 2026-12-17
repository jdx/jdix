use std::{borrow::Borrow, cmp::Ordering, ops::Deref, rc::Rc};

// A parsed name borrows the existing String in the syntax tree, so one
// pointer suffices. Generated names share an allocation across set updates
// and suspended mapAttrs calls. Ordering and equality always use the text.
#[derive(Clone)]
pub(super) enum FieldName<'a> {
    Parsed(&'a String),
    Shared(Rc<String>),
}

impl Deref for FieldName<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Parsed(s) => s,
            Self::Shared(s) => s,
        }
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

impl Eq for FieldName<'_> {}

impl PartialEq for FieldName<'_> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl PartialEq<str> for FieldName<'_> {
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}

impl Ord for FieldName<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(other)
    }
}

impl PartialOrd for FieldName<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<String> for FieldName<'_> {
    fn from(s: String) -> Self {
        Self::Shared(Rc::new(s))
    }
}

impl From<&str> for FieldName<'_> {
    fn from(s: &str) -> Self {
        s.to_string().into()
    }
}

#[cfg(test)]
mod tests {
    use super::FieldName;

    #[test]
    fn clones_share_text_and_order_by_name_regardless_of_storage() {
        let source = "same".to_owned();
        let parsed = FieldName::Parsed(&source);
        let generated = FieldName::from(source.clone());
        assert_eq!(parsed.clone().as_ptr(), source.as_ptr());
        assert_eq!(generated.clone().as_ptr(), generated.as_ptr());
        assert!(parsed == generated);
        assert!(parsed.cmp(&generated).is_eq());
    }
}
