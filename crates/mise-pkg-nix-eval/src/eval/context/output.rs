use super::{Context, Eval};
use crate::Result;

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
        let at_root = text == root;
        if !at_root
            && !text
                .strip_prefix(root)
                .and_then(|suffix| suffix.strip_prefix('/'))
                .is_some_and(|suffix| suffix.split('/').all(valid_segment))
        {
            return Ok(None);
        }
        Ok(Some(OutputRef {
            drv,
            output,
            at_root,
        }))
    }
}
