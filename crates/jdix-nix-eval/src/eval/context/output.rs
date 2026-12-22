use super::{Context, Eval};
use crate::Result;
use crate::bundle::{lexical_join, needs_lexical_join};
use std::borrow::Cow;

pub(in crate::eval) struct OutputRef<'a> {
    pub drv: &'a str,
    pub output: &'a str,
    pub at_root: bool,
}

pub(in crate::eval) fn valid_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

impl Eval<'_> {
    // A string must point into the exact recorded output named by its
    // context. This identifies a dependency without authorizing a read.
    pub(in crate::eval) fn known_output<'c>(
        &mut self,
        text: &str,
        context: &'c Context,
    ) -> Result<Option<OutputRef<'c>>> {
        Ok(self
            .output_path(text, context)?
            // Only a read resolves `.`, `..` and empty components.
            .and_then(|(reference, path)| matches!(path, Cow::Borrowed(_)).then_some(reference)))
    }

    /// The output `text` points into, and `text` with the components after
    /// the output resolved as Nix 2.36 resolves them for a read: lexically,
    /// before any symlink. A `..` that leaves the output names no output.
    pub(in crate::eval) fn output_path<'c, 't>(
        &mut self,
        text: &'t str,
        context: &'c Context,
    ) -> Result<Option<(OutputRef<'c>, Cow<'t, str>)>> {
        let Some((drv, deps)) = context.first_key_value() else {
            return Ok(None);
        };
        if context.len() != 1 || deps.path || deps.all_outputs || deps.outputs.len() != 1 {
            return Ok(None);
        }
        self.charge(text.len() * 2 + drv.len())?;
        let Some(output) = deps.outputs.first() else {
            return Ok(None);
        };
        let Some(root) = self
            .identities
            .records
            .as_ref()
            .and_then(|records| records.get(drv.as_ref()))
            .and_then(|record| record.outputs.get(output.as_ref()))
        else {
            return Ok(None);
        };
        let path = match text.strip_prefix(root.as_str()) {
            Some("") => Cow::Borrowed(text),
            Some(suffix) => {
                let Some(rest) = suffix.strip_prefix('/').filter(|rest| !rest.contains('\0'))
                else {
                    return Ok(None);
                };
                if rest.is_empty() || needs_lexical_join(rest) {
                    let Some(kept) = lexical_join(String::new(), rest) else {
                        return Ok(None);
                    };
                    let slash = if kept.is_empty() { "" } else { "/" };
                    Cow::Owned(format!("{root}{slash}{kept}"))
                } else {
                    Cow::Borrowed(text)
                }
            }
            None => return Ok(None),
        };
        let at_root = path == *root;
        let reference = OutputRef {
            drv,
            output,
            at_root,
        };
        Ok(Some((reference, path)))
    }
}
