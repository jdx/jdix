use mise_pkg_catalog::{
    BundleRows, PromoteInstall, Stage, StageInstall, Verify, VerifyInstall, VerifyRows,
};
use std::error::Error;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use usage_rs::{Args, Run, Subcommands};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Stage, verify and publish signed package catalogs
#[derive(Args)]
#[usage(run)]
pub(super) struct Catalog {
    #[usage(subcommand)]
    command: CatalogCommand,
}

#[derive(Subcommands)]
#[usage(run)]
pub(super) enum CatalogCommand {
    BundleRows(BundleRows),
    VerifyRows(VerifyRows),
    Stage(Stage),
    StageInstall(StageInstall),
    Verify(Verify),
    VerifyInstall(VerifyInstall),
    PromoteInstall(PromoteInstall),
    Discover(Discover),
    Rehearse(Rehearse),
    Publish(Publish),
}

/// Propose candidate releases for the approved Nix outputs
#[derive(Args)]
#[usage(effect = "write")]
pub(super) struct Discover {
    /// Approved catalog inventory
    #[usage(long)]
    approved: PathBuf,
    /// Where to write the proposed inventory
    #[usage(long)]
    output: PathBuf,
}

impl Run for Discover {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        run_python(
            "from catalog.discovery.discover import propose\npropose(Path(sys.argv[2]), Path(sys.argv[3]))",
            [self.approved.as_os_str(), self.output.as_os_str()],
        )
    }
}

/// Rehearse a catalog refresh with a disposable signing key
#[derive(Args)]
#[usage(effect = "write")]
pub(super) struct Rehearse;

impl Run for Rehearse {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        refresh(false)
    }
}

/// Publish a verified catalog refresh to the live channel
#[derive(Args)]
#[usage(effect = "write")]
pub(super) struct Publish;

impl Run for Publish {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        refresh(true)
    }
}

fn refresh(live: bool) -> Result<()> {
    let executable = std::env::current_exe()?;
    run_python(
        "from catalog.refresh import run\nrun(sys.argv[2] == 'true', Path(sys.argv[3]))",
        [
            OsStr::new(if live { "true" } else { "false" }),
            executable.as_os_str(),
        ],
    )
}

fn run_python(script: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<()> {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).canonicalize()?;
    let status = Command::new("/usr/bin/python3")
        .args(["-I", "-B", "-c"])
        .arg(format!(
            "import sys\nfrom pathlib import Path\nsys.path.insert(0, sys.argv[1])\n{script}"
        ))
        .arg(root)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("catalog automation exited with {status}").into());
    }
    Ok(())
}
