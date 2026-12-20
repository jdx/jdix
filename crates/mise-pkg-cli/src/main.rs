mod catalog;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod store;

use mise_pkg_index::{
    SHARD_LIMIT,
    feed::Snapshot,
    tree::{BUCKET_LIMIT, ROOT_LIMIT},
};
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
    /// Print the Nix store path for an exact output after verifying the signed snapshot and every digest down to its shard
    #[usage(effect = "read")]
    Lookup {
        /// Staged catalog with snapshot.json, snapshot.sig, root.json, buckets/<sha256> and shards/<sha256>
        #[usage(long)]
        index: PathBuf,
        /// Unix seconds to check the snapshot's validity window against (defaults to now)
        #[usage(long)]
        now: Option<u64>,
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
    Store(store::Store),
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
    jdix_ui::progress::init();
    let result = run();
    jdix_ui::progress::stop();
    match result {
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
            now,
            key,
            system,
            attr,
            output,
            tool,
            release,
        } => {
            let key = read(&key, 32)?;
            let signature = read(&index.join("snapshot.sig"), 64)?;
            let now = match now {
                Some(now) => now,
                None => std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs(),
            };
            let snapshot = Snapshot::verify(
                &read(&index.join("snapshot.json"), 4096)?,
                signature
                    .as_slice()
                    .try_into()
                    .map_err(|_| "expected a 64-byte signature")?,
                key.as_slice()
                    .try_into()
                    .map_err(|_| "expected a 32-byte public key")?,
                now,
                None,
            )?;
            let root = snapshot.open_root(&read(&index.join("root.json"), ROOT_LIMIT as u64)?)?;
            let bucket = root.bucket_sha256(&tool);
            let bucket = root.open_bucket(
                &tool,
                &read(&index.join("buckets").join(bucket), BUCKET_LIMIT as u64)?,
            )?;
            let digest = bucket
                .digest(&tool, &system)?
                .ok_or("tool or system absent from index")?;
            let bytes = read(&index.join("shards").join(digest), SHARD_LIMIT as u64)?;
            let shard = bucket.open(&tool, &system, &bytes)?;
            let row = shard
                .lookup(attr.as_deref().unwrap_or(&tool), &release, &output)
                .ok_or("no matching attribute, version and output")?;
            println!("{}", row.store_path);
        }
        Command::Catalog(catalog) => catalog.run()?,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::Store(command) => command.run()?,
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
