mod catalog;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod system_store;

use mise_pkg_index::Manifest;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use usage_rs::{Cli, Run, Subcommands, complete::Shell};

/// Inspect and manage signed mise package catalogs
#[derive(Cli)]
#[usage(
    name = "mise-pkg",
    bin = "mise-pkg",
    version,
    completion = true,
    unknown_flags = "error"
)]
struct Cli {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Subcommands)]
enum Command {
    /// Print the Nix store path for an exact output after verifying its index signature and shard digest
    #[usage(effect = "read")]
    Lookup {
        /// Directory with manifest.json, manifest.sig and shards/<sha256>
        #[usage(long)]
        index: PathBuf,
        /// Independently trusted file containing a raw 32-byte Ed25519 public key
        #[usage(long)]
        key: PathBuf,
        /// Nix system, e.g. x86_64-linux
        #[usage(long)]
        system: String,
        /// Flake attribute (defaults to the tool name)
        #[usage(long)]
        attr: Option<String>,
        /// Output name, e.g. bin or out
        #[usage(long)]
        output: String,
        #[usage(arg)]
        tool: String,
        /// Exact provider version
        #[usage(arg)]
        release: String,
    },
    Catalog(catalog::Catalog),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    SystemStore(system_store::SystemStoreCommand),
    /// Generate a shell completion script
    #[usage(effect = "read")]
    Completion {
        #[usage(arg)]
        shell: String,
    },
    /// Print the CLI specification
    #[usage(hide, effect = "read")]
    Usage,
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut data))
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
    if data.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds {limit} bytes", path.display()),
        ));
    }
    Ok(data)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mise-pkg: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Lookup {
            index,
            key,
            system,
            attr,
            output,
            tool,
            release,
        } => {
            let key = read(&key, 32)?;
            let signature = read(&index.join("manifest.sig"), 64)?;
            let manifest = Manifest::verify(
                &read(&index.join("manifest.json"), 16 << 20)?,
                signature
                    .as_slice()
                    .try_into()
                    .map_err(|_| "expected a 64-byte signature")?,
                key.as_slice()
                    .try_into()
                    .map_err(|_| "expected a 32-byte public key")?,
            )?;
            let digest = manifest
                .digest(&tool, &system)
                .ok_or("tool or system absent from index")?;
            let bytes = read(&index.join("shards").join(digest), 16 << 20)?;
            let shard = manifest.open(&tool, &system, &bytes)?;
            let row = shard
                .lookup(attr.as_deref().unwrap_or(&tool), &release, &output)
                .ok_or("no matching attribute, version and output")?;
            println!("{}", row.store_path);
        }
        Command::Catalog(catalog) => catalog.run()?,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::SystemStore(command) => command.run()?,
        Command::Completion { shell } => {
            let shell = Shell::from_name(&shell).ok_or("unsupported shell")?;
            print!("{}", Cli::completion_script(shell));
        }
        Command::Usage => {
            // Version bumps leave the checked-in command grammar unchanged.
            for line in Cli::to_kdl().lines().filter(|s| !s.starts_with("version ")) {
                println!("{line}");
            }
        }
    }
    Ok(())
}
