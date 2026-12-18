use super::{BTreeSet, Context, Error, Identities, Rc, Result};

impl Identities {
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) fn add_output_dependencies(&self, context: &mut Context) -> Result<()> {
        let invalid = Error::Type("single derivation reference");
        let Some((path, deps)) = context.first_key_value() else {
            return Err(invalid);
        };
        if context.len() != 1
            || !deps.outputs.is_empty()
            || deps.path == deps.all_outputs
            || !self.hashes.contains_key(path)
        {
            return Err(invalid);
        }
        let deps = context.dependencies(path.clone());
        deps.path = false;
        deps.all_outputs = true;
        Ok(())
    }

    // Nix includes every referenced store object as a source and every
    // output of every reachable recipe, even for single-output selections.
    // Only closure evaluation has the records needed to walk this graph.
    pub(super) fn expand_deep(&self, context: &mut Context, budget: &mut usize) -> Result<()> {
        let records = self
            .records
            .as_ref()
            .ok_or(Error::Unsupported("deep derivation dependency"))?;
        // Charge before copying each edge, including repeated references.
        let mut charge = |key: &str| -> Result<()> {
            *budget = budget
                .checked_sub(512 + key.len() * 32)
                .ok_or(Error::Limit)?;
            Ok(())
        };
        let mut pending = Vec::new();
        for (path, deps) in context.iter() {
            if deps.all_outputs {
                charge(path)?;
                pending.push(path.clone());
            }
        }
        let mut visited = BTreeSet::new();
        while let Some(path) = pending.pop() {
            if !visited.insert(path.clone()) {
                continue;
            }
            let deps = context.dependencies(path.clone());
            deps.path = true;
            deps.all_outputs = false;
            if let Some(record) = records.get(path.as_ref()) {
                for name in record.outputs.keys() {
                    charge(name)?;
                    deps.outputs.insert(Rc::from(name.as_str()));
                }
                for dep in record
                    .inputs
                    .iter()
                    .map(|(path, _)| path)
                    .chain(&record.sources)
                {
                    charge(dep)?;
                    pending.push(Rc::from(dep.as_str()));
                }
            } else if path.ends_with(".drv") {
                // Nix parses every `.drv`-named object here as a recipe, so a
                // text object with that name fails there too.
                return Err(Error::Unsupported("unknown input derivation"));
            } else if let Some(references) = self.text_references.get(&path) {
                for dep in references {
                    charge(dep)?;
                    pending.push(dep.clone());
                }
            }
        }
        Ok(())
    }
}
