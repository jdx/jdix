use super::{Error, Eval, Head, Result};
use crate::eval::versions::split_drv_name;
use std::rc::Rc;

impl<'a> Eval<'a> {
    /// The derivation, the program path and the output that holds it.
    pub(super) fn app(
        &mut self,
        attribute: &str,
        value: Head<'a>,
    ) -> Result<(String, String, String)> {
        // The selected attribute determines the required type, even when
        // the caller explicitly bypassed the system prefixes.
        if matches!(attribute.split('.').next(), Some("apps" | "defaultApp")) {
            if !matches!(self.select(value.clone(), "type", 0)?.without_context(),
                Head::String(kind) if kind.as_ref() == "app")
            {
                return Err(Error::Type("flake app"));
            }
            let program = self.select(value, "program", 0)?;
            return self.program_output(program, None);
        }

        let drv = self.package_drv(&value)?;
        let out = self.select(value.clone(), "outPath", 0)?;
        let Head::String(output_name) = self.select(value.clone(), "outputName", 0)? else {
            return Err(Error::Type("derivation output name string"));
        };
        let (path, output, _) = self.program_output(out, Some((&drv, &output_name)))?;
        let name = self.program_name(&value)?;
        self.charge(name.len() + output.len() + 5)?;
        if !valid_segment(&name) {
            return Err(Error::Unsupported("package program name"));
        }
        Ok((
            path,
            format!("{output}/bin/{name}"),
            output_name.to_string(),
        ))
    }

    fn program_name(&mut self, value: &Head<'a>) -> Result<Rc<str>> {
        // Nix 2.36 requires name before checking overrides. A scalar
        // meta has no mainProgram and permits the pname fallback.
        let name = program_string(self.select(value.clone(), "name", 0)?)?;
        if let Some(meta) = self.try_select(value, "meta", 0)?
            && let Some(main) = self.try_select(&meta, "mainProgram", 0)?
        {
            return program_string(main);
        }
        if let Some(pname) = self.try_select(value, "pname", 0)? {
            return program_string(pname);
        }
        self.charge(2 * name.len())?;
        Ok(split_drv_name(&name).0.into())
    }

    // A FlakeClosure has one root. Never infer it by scraping a string for
    // store paths, or silently drop additional string dependencies.
    fn program_output(
        &mut self,
        value: Head<'a>,
        expected: Option<(&str, &str)>,
    ) -> Result<(String, String, String)> {
        let Head::ContextString(text, context) = value else {
            return Err(Error::Unsupported(
                "app program requires a derivation output",
            ));
        };
        const INVALID: Error =
            Error::Unsupported("app program must belong to one known derivation output");
        let Some((drv, deps)) = context.first_key_value() else {
            return Err(INVALID);
        };
        if context.len() != 1 || deps.path || deps.all_outputs || deps.outputs.len() != 1 {
            return Err(INVALID);
        }
        self.charge(text.len() * 2 + drv.len())?;
        let output = deps.outputs.first().ok_or(INVALID)?;
        if expected.is_some_and(|pair| pair != (drv.as_ref(), output.as_ref())) {
            return Err(INVALID);
        }
        let root = self
            .identities
            .records
            .as_ref()
            .and_then(|records| records.get(drv.as_ref()))
            .and_then(|record| record.outputs.get(output.as_ref()))
            .ok_or(INVALID)?;
        if text.as_ref() != root
            && (expected.is_some()
                || !text
                    .strip_prefix(root)
                    .and_then(|suffix| suffix.strip_prefix('/'))
                    .is_some_and(|suffix| suffix.split('/').all(valid_segment)))
        {
            return Err(INVALID);
        }
        Ok((drv.to_string(), text.to_string(), output.to_string()))
    }
}

fn program_string(value: Head<'_>) -> Result<Rc<str>> {
    // Only this single filename component uses the text alone. The
    // program root must still match the recorded output and its context.
    match value.without_context() {
        Head::String(name) => Ok(name.text),
        _ => Err(Error::Type("program name string")),
    }
}

fn valid_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}
