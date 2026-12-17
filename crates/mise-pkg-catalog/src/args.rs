use crate::{Result, Verified, promote, raw, rows, stage, verify, verify_install};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use usage_rs::{Args, Run};

/// Prepare a content-addressed object and review descriptor from approved resolutions
#[derive(Args)]
#[usage(effect = "write")]
pub struct BundleRows {
    /// New bundle directory
    dest: PathBuf,
    /// JSON array of approved resolutions
    approved: PathBuf,
}

impl Run for BundleRows {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        rows::bundle(&self.dest, &self.approved)
    }
}

/// Verify an approved row object against a review descriptor and print the canonical JSON array
#[derive(Args)]
#[usage(effect = "read")]
pub struct VerifyRows {
    /// Trusted review descriptor
    review: PathBuf,
    /// Local file containing the immutable row object
    object: PathBuf,
}

impl Run for VerifyRows {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let bytes = rows::verify(&self.review, &self.object)?;
        let mut output = io::stdout().lock();
        output.write_all(&bytes)?;
        output.flush()?;
        Ok(())
    }
}

#[derive(Args)]
struct SnapshotArgs {
    /// New staging directory
    dest: PathBuf,
    /// Nonzero snapshot sequence number
    sequence: u64,
    /// Start of the snapshot validity window, in Unix seconds
    issued: u64,
    /// End of the snapshot validity window, in Unix seconds
    expires: u64,
}

/// Stage and sign a catalog from resolution rows, with a raw 32-byte seed on stdin
#[derive(Args)]
#[usage(effect = "write")]
pub struct Stage {
    #[usage(flatten)]
    snapshot: SnapshotArgs,
    /// JSON resolution files
    #[usage(required)]
    rows: Vec<PathBuf>,
}

impl Run for Stage {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let SnapshotArgs {
            dest,
            sequence,
            issued,
            expires,
        } = self.snapshot;
        let checkpoint = stage(&dest, sequence, issued, expires, None, &self.rows)?;
        println!("{checkpoint}");
        Ok(())
    }
}

/// Stage and sign an install catalog from a cache capture, with a raw 32-byte seed on stdin
#[derive(Args)]
#[usage(effect = "write")]
pub struct StageInstall {
    #[usage(flatten)]
    snapshot: SnapshotArgs,
    /// Directory containing the captured cache metadata
    cache: PathBuf,
    /// JSON resolution files
    #[usage(required)]
    rows: Vec<PathBuf>,
}

impl Run for StageInstall {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let SnapshotArgs {
            dest,
            sequence,
            issued,
            expires,
        } = self.snapshot;
        let checkpoint = stage(
            &dest,
            sequence,
            issued,
            expires,
            Some(&self.cache),
            &self.rows,
        )?;
        println!("{checkpoint}");
        Ok(())
    }
}

#[derive(Args)]
struct VerificationArgs {
    /// Directory containing the signed catalog
    catalog: PathBuf,
    /// Trusted raw 32-byte Ed25519 public key file
    key: PathBuf,
    /// Time to verify against, in Unix seconds
    now: u64,
    /// Previous checkpoint as SEQUENCE:SNAPSHOT_SHA256, or new
    checkpoint: String,
}

impl VerificationArgs {
    fn verify(&self, key: &[u8; 32]) -> Result<Verified> {
        verify(&self.catalog, key, self.now, &self.checkpoint)
    }
}

/// Verify a signed catalog and print its checkpoint
#[derive(Args)]
#[usage(effect = "read")]
pub struct Verify {
    #[usage(flatten)]
    verification: VerificationArgs,
}

impl Run for Verify {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let verified = self.verification.verify(&raw(&self.verification.key)?)?;
        println!("{}", verified.snapshot.checkpoint());
        Ok(())
    }
}

/// Verify an install catalog against resolution rows and a cache capture
#[derive(Args)]
#[usage(effect = "read")]
pub struct VerifyInstall {
    #[usage(flatten)]
    verification: VerificationArgs,
    /// Directory containing the captured cache metadata
    cache: PathBuf,
    /// JSON resolution files
    #[usage(required)]
    rows: Vec<PathBuf>,
}

impl Run for VerifyInstall {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let verified = self.verification.verify(&raw(&self.verification.key)?)?;
        verify_install(&verified, &self.cache, None, &self.rows)?;
        println!("{}", verified.snapshot.checkpoint());
        Ok(())
    }
}

/// Promote a staged install catalog after verifying it against an independent cache capture
#[derive(Args)]
#[usage(effect = "write")]
pub struct PromoteInstall {
    /// Directory containing the local catalog mirror
    dest: PathBuf,
    #[usage(flatten)]
    verification: VerificationArgs,
    /// Directory containing the staging cache capture
    staging_cache: PathBuf,
    /// Directory containing the independent serving cache capture
    serving_cache: PathBuf,
    /// JSON resolution files
    #[usage(required)]
    rows: Vec<PathBuf>,
}

impl Run for PromoteInstall {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        if fs::canonicalize(&self.staging_cache)? == fs::canonicalize(&self.serving_cache)? {
            return Err("expected an independent serving cache capture".into());
        }
        let key = raw(&self.verification.key)?;
        let verified = self.verification.verify(&key)?;
        let bundle = verify_install(
            &verified,
            &self.serving_cache,
            Some(&self.staging_cache),
            &self.rows,
        )?;
        promote::publish(
            &self.dest,
            &key,
            &self.verification.checkpoint,
            &verified,
            bundle,
        )?;
        println!("{}", verified.snapshot.checkpoint());
        Ok(())
    }
}
