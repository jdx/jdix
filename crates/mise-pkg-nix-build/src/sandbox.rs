use crate::{BuildError, BuildPlan};
use std::process::Command;

impl BuildPlan {
    pub(super) fn isolate(&self, builder: &Command) -> Result<Command, BuildError> {
        let mut sandbox = Command::new("/usr/bin/bwrap");
        sandbox.env_clear().args([
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--cap-drop",
            "ALL",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ]);
        for path in &self.inputs {
            if path.is_symlink() {
                sandbox.arg("--symlink").arg(path.read_link()?).arg(path);
            } else {
                sandbox.arg("--ro-bind").arg(path).arg(path);
            }
        }
        sandbox
            .arg("--bind")
            .arg(&self.directory)
            .arg(&self.directory)
            .args(["--remount-ro", "/", "--chdir"])
            .arg(self.directory.join("work"));
        // Apply derivation variables only inside the sandbox. In particular,
        // loader settings must never reach the host's Bubblewrap executable.
        for (key, value) in builder.get_envs() {
            if let Some(value) = value {
                sandbox.arg("--setenv").arg(key).arg(value);
            }
        }
        sandbox
            .arg("--")
            .arg(builder.get_program())
            .args(builder.get_args());
        Ok(sandbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_is_forwarded_only_to_the_inner_process() {
        let plan = BuildPlan {
            id: "fixture".into(),
            isolated: true,
            directory: "/private/build".into(),
            builder: "/private/tool/bin/build".into(),
            builder_sha256: None,
            args: vec!["--bind".into(), "two words".into()],
            env: Default::default(),
            inputs: vec!["/private/tool".into()],
        };
        let mut builder = Command::new(&plan.builder);
        builder
            .env_clear()
            .env("LD_PRELOAD", "inside")
            .args(&plan.args);
        let sandbox = plan.isolate(&builder).unwrap();
        assert_eq!(sandbox.get_program(), "/usr/bin/bwrap");
        assert_eq!(sandbox.get_envs().count(), 0);
        let args: Vec<_> = sandbox.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.contains(&"--unshare-all"));
        assert!(
            args.windows(3)
                .any(|a| a == ["--ro-bind", "/private/tool", "/private/tool"])
        );
        assert!(args.ends_with(&[
            "--setenv",
            "LD_PRELOAD",
            "inside",
            "--",
            "/private/tool/bin/build",
            "--bind",
            "two words"
        ]));
    }
}
