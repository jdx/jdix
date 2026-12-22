use std::rc::Rc;

/// Publicly context-free. Only a lexical path or a position's file name from
/// the verified closure evaluator can carry a private origin, never Nix
/// string dependencies.
#[derive(Clone)]
pub(super) struct Plain {
    pub(super) text: Rc<str>,
    #[cfg(feature = "verified-sources")]
    pub(super) origin: Option<Rc<crate::bundle::SourcePath>>,
}

impl<T: Into<Rc<str>>> From<T> for Plain {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            #[cfg(feature = "verified-sources")]
            origin: None,
        }
    }
}

impl std::ops::Deref for Plain {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for Plain {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

// Provenance never affects Nix string equality or ordering.
impl PartialEq for Plain {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl PartialOrd for Plain {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.text.partial_cmp(&other.text)
    }
}

#[cfg(feature = "verified-sources")]
impl super::Eval<'_> {
    // Recover only the issued prefix and a validated descendant. Never
    // re-select an archive by text, even if two roots share a store path.
    // Use this provenance only for supported operations on verified paths.
    pub(super) fn lexical_source_path(
        &mut self,
        text: &Plain,
    ) -> crate::Result<Rc<crate::bundle::SourcePath>> {
        use crate::Error;
        let origin = text.origin.as_ref().ok_or(Error::InvalidSourcePath)?;
        self.charge(256 + origin.target_len() + text.len())?;
        let (tree, path) = origin.target();
        let root = self.source_root(tree)?;
        let mut suffix = text.strip_prefix(root).ok_or(Error::InvalidSourcePath)?;
        if !path.is_empty() {
            suffix = suffix
                .strip_prefix('/')
                .and_then(|s| s.strip_prefix(&path))
                .ok_or(Error::InvalidSourcePath)?;
        }
        if suffix.is_empty() {
            return Ok(origin.clone());
        }
        if !suffix.starts_with('/') {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Rc::new(origin.join_lexical(suffix)?))
    }
}
