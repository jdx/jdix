use super::{Error, Eval, Head, Installable, Result};

impl<'a> Eval<'a> {
    pub(super) fn installable(
        &mut self,
        flake: Head<'a>,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<(String, Head<'a>)> {
        let (name, group, legacy) = match installable {
            Installable::Package(package) => return self.package(flake, system, package),
            Installable::DevShell(name) => (name, "devShells", "devShell"),
            Installable::App(name) => (name, "apps", "defaultApp"),
        };
        // Search the actual outputs, excluding the call-flake metadata
        // overlay (including its synthetic `inputs` and `outputs`).
        let outputs = self.select(flake, "outputs", 0)?;
        let candidates = candidates(system, name, group, legacy)?;
        'candidate: for path in &candidates {
            let mut value = outputs.clone();
            for component in path.split('.') {
                // A scalar intermediate cannot contain the requested
                // field. Errors forcing an existing field propagate.
                let Some(next) = self.try_select(&value, component, 0)? else {
                    continue 'candidate;
                };
                value = next;
            }
            return Ok((path.clone(), value));
        }
        Err(Error::Missing(candidates.join(" or ")))
    }

    // `nix build .#NAME` tries packages, then legacyPackages, for the
    // current system. Only a missing attribute moves on to the next one.
    fn package(
        &mut self,
        flake: Head<'a>,
        system: &str,
        package: &str,
    ) -> Result<(String, Head<'a>)> {
        for prefix in ["packages", "legacyPackages"] {
            let mut value = flake.clone();
            let mut found = true;
            for name in [prefix, system, package] {
                match self.try_select(&value, name, 0)? {
                    Some(next) => value = next,
                    None if matches!(value, Head::Set(_)) => {
                        found = false;
                        break;
                    }
                    None => return Err(Error::Type("attribute set")),
                }
            }
            if found {
                return Ok((format!("{prefix}.{system}.{package}"), value));
            }
        }
        Err(Error::Missing(format!(
            "packages.{system}.{package} or legacyPackages.{system}.{package}"
        )))
    }
}

fn candidates(system: &str, name: Option<&str>, group: &str, legacy: &str) -> Result<Vec<String>> {
    if system.is_empty() || system.len() > 4096 || system.contains(['.', '"', '^', '\0']) {
        return Err(Error::Unsupported("flake system name"));
    }
    let Some(name) = name.filter(|s| !s.is_empty()) else {
        return Ok(vec![
            format!("{group}.{system}.default"),
            format!("{legacy}.{system}"),
            format!("packages.{system}.default"),
            format!("defaultPackage.{system}"),
        ]);
    };
    if name.len() > 4096
        || name.contains(['"', '^', '\0'])
        || name
            .strip_prefix('.')
            .unwrap_or(name)
            .split('.')
            .any(str::is_empty)
    {
        return Err(Error::Unsupported("flake attribute path"));
    }
    if let Some(raw) = name.strip_prefix('.') {
        return Ok(vec![raw.to_owned()]);
    }
    Ok(vec![
        format!("{group}.{system}.{name}"),
        format!("packages.{system}.{name}"),
        format!("legacyPackages.{system}.{name}"),
        name.to_owned(),
    ])
}
