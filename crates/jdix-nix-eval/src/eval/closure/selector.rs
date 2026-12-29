use super::{Error, Eval, Head, Installable, Result};

impl<'a> Eval<'a> {
    pub(super) fn installable(
        &mut self,
        flake: Head<'a>,
        system: &str,
        installable: Installable<'_>,
        suggestions: Option<&crate::Suggestions>,
    ) -> Result<(String, Head<'a>)> {
        // Search the actual outputs, excluding the call-flake metadata
        // overlay (including its synthetic `inputs` and `outputs`).
        let outputs = self.select(flake, "outputs", 0)?;
        let candidates = candidates(system, installable)?;
        if let Some(found) = self.search(outputs.clone(), &candidates)? {
            return Ok(found);
        }
        let error = Error::MissingAttribute(candidates);
        let typed = match installable {
            Installable::Package(name) => Some(name),
            Installable::DevShell(name) | Installable::App(name) => name,
        };
        self.suggest_attribute(&error, &outputs, (system, typed), suggestions);
        Err(error)
    }
}

impl<'a> Eval<'a> {
    /// The first candidate path the outputs contain, as its normalized
    /// attribute path and value.
    pub(super) fn search(
        &mut self,
        outputs: Head<'a>,
        candidates: &[String],
    ) -> Result<Option<(String, Head<'a>)>> {
        'candidate: for path in candidates {
            let mut value = outputs.clone();
            let fields = components(path)?;
            for &name in &fields {
                // A scalar intermediate cannot contain the requested
                // field. Errors forcing an existing field propagate.
                let Some(next) = self.try_select(&value, name, 0)? else {
                    continue 'candidate;
                };
                value = next;
            }
            // The first component also determines whether nix run
            // expects an app. Normalize redundant quotes on simple names.
            let attribute = fields
                .iter()
                .map(|name| {
                    if name.contains('.') {
                        format!("\"{name}\"")
                    } else {
                        (*name).to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(".");
            return Ok(Some((attribute, value)));
        }
        Ok(None)
    }
}

pub(super) fn candidates(system: &str, installable: Installable<'_>) -> Result<Vec<String>> {
    if system.is_empty() || system.len() > 4096 || system.contains(['.', '"', '^', '\0']) {
        return Err(Error::Unsupported("flake system name"));
    }
    let (name, extra) = match installable {
        Installable::Package(name) => (Some(name), None),
        Installable::DevShell(name) => (name, Some(("devShells", "devShell"))),
        Installable::App(name) => (name, Some(("apps", "defaultApp"))),
    };
    let mut paths = Vec::with_capacity(4);
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        if name.len() > 4096 || name.contains(['^', '\0']) {
            return Err(Error::Unsupported("flake attribute path"));
        }
        if let Some(raw) = name.strip_prefix('.') {
            return Ok(vec![raw.to_owned()]);
        }
        if let Some((group, _)) = extra {
            paths.push(format!("{group}.{system}.{name}"));
        }
        paths.push(format!("packages.{system}.{name}"));
        paths.push(format!("legacyPackages.{system}.{name}"));
        paths.push(name.to_owned());
    } else {
        if let Some((group, legacy)) = extra {
            paths.push(format!("{group}.{system}.default"));
            paths.push(format!("{legacy}.{system}"));
        }
        paths.push(format!("packages.{system}.default"));
        paths.push(format!("defaultPackage.{system}"));
    }
    Ok(paths)
}

// Fragments are data, never Nix expressions. Allow a quoted component
// to include dots without changing the meaning of an unquoted path.
pub(crate) fn components(mut path: &str) -> Result<Vec<&str>> {
    let invalid = || Error::Unsupported("flake attribute path");
    let mut fields = Vec::new();
    loop {
        let (field, rest) = if let Some(quoted) = path.strip_prefix('"') {
            quoted.split_once('"').ok_or_else(invalid)?
        } else {
            path.split_at(path.find('.').unwrap_or(path.len()))
        };
        if field.is_empty() || field.contains('"') {
            return Err(invalid());
        }
        fields.push(field);
        if rest.is_empty() {
            return Ok(fields);
        }
        path = rest.strip_prefix('.').ok_or_else(invalid)?;
    }
}
