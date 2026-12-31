//! Cache-only declaration check. This never constructs an evaluable source.
use super::{MAX_ENTRIES, MAX_FILE_NAR_BYTES, SourceCache, inputs_text};
use crate::{BuildError, FetchedSources};
use jdix_nix_eval::locked_inputs::{self, FlakeInput};
use jdix_store::source::TarballLimits;
use std::collections::BTreeMap;

const MANIFEST: &str = "flake.nix";

fn invalid(err: impl std::fmt::Display) -> BuildError {
    BuildError::Invalid(format!("flake declarations: {err}"))
}

impl FetchedSources {
    pub(crate) fn inspect_declarations(
        lock: &str,
        root: &[u8],
        cache: &dyn SourceCache,
        overridden_inputs: &[String],
        accept_replaced: bool,
    ) -> Result<(), BuildError> {
        let graph = locked_inputs::resolve(lock).map_err(invalid)?;
        // Match the file-map parser's total text budget before retaining each file.
        let mut left = (1usize << 20)
            .checked_sub(root.len())
            .ok_or_else(|| invalid("root manifest exceeds 1 MiB"))?;
        let root = BTreeMap::from([(
            MANIFEST.to_owned(),
            std::str::from_utf8(root).map_err(invalid)?.to_owned(),
        )]);
        // Equal projections share one read. Each original label still has
        // its own descriptor, declaration edges and full resource charge.
        let mut groups = BTreeMap::new();
        for (id, node) in &graph.nodes {
            if id == &graph.root {
                continue;
            }
            // File maps cannot bind a second label to the root snapshot.
            let pin = node
                .source
                .as_ref()
                .ok_or_else(|| invalid(format!("node {id:?} lacks an independent pin")))?;
            let key = (
                &pin.nar_hash,
                pin.directory(),
                node.flake,
                pin.forge.is_file(),
            );
            groups.entry(key).or_insert_with(Vec::new).push((id, pin));
        }
        let mut remaining = TarballLimits {
            // At most one entry is in memory at a time. A fetch may have allowed less.
            nar_bytes: MAX_FILE_NAR_BYTES,
            entries: MAX_ENTRIES,
        };
        let mut inputs = BTreeMap::new();
        for ((hash, dir, flake, raw), labels) in groups {
            let copies = labels.len();
            let id = labels[0].0;
            let limits = TarballLimits {
                nar_bytes: remaining.nar_bytes / copies,
                entries: remaining.entries / copies,
            };
            // This check fetches nothing, so it can only name the entry.
            let damaged = |err: super::Failure| match err.is_damaged() {
                true => {
                    let place = super::cache::place(cache, hash);
                    err.with_note(&format!("{place} is damaged. {}", super::REPAIR))
                }
                false => err,
            };
            let reader = cache
                .open(hash)
                .map_err(|err| match super::cache::is_damage(&err) {
                    true => damaged(super::cache::damage(id, &err)),
                    false => err.into(),
                })?
                .ok_or_else(|| invalid(format!("missing cached node {id:?}")))?;
            let mut files = BTreeMap::new();
            if raw {
                // Keep the existing non-executable regular-root check and 64 MiB cap.
                let (archive, count) = super::cache::verify(
                    super::cache::Cached::Reader(reader),
                    hash,
                    limits,
                    id,
                    true,
                )
                .map_err(damaged)?;
                remaining.nar_bytes -= archive.nar_size() * copies;
                remaining.entries -= count * copies;
            } else {
                let name = if dir.is_empty() {
                    MANIFEST.to_owned()
                } else {
                    format!("{dir}/{MANIFEST}")
                };
                let index = limits
                    .inspect_nar(
                        reader,
                        hash,
                        flake.then_some((name.as_str(), left / copies)),
                    )
                    .map_err(|e| damaged(super::cache::source_error(id, e)))?;
                remaining.nar_bytes -= index.nar_size() * copies;
                remaining.entries -= index.entries() * copies;
                if !dir.is_empty() && !index.is_directory(&dir) {
                    return Err(invalid(format!("node {id:?}: missing source directory")));
                }
                if flake {
                    let bytes = index
                        .into_file()
                        .ok_or_else(|| invalid(format!("node {id:?}: missing flake.nix")))?;
                    left -= bytes.len() * copies;
                    files.insert(
                        MANIFEST.to_owned(),
                        String::from_utf8(bytes).map_err(invalid)?,
                    );
                }
            }
            for (label, source) in labels {
                inputs.insert(
                    label.clone(),
                    FlakeInput {
                        source,
                        files: files.clone(),
                    },
                );
            }
        }
        locked_inputs::reconcile_all_with(&root, lock, &inputs, overridden_inputs, accept_replaced)
            .map_err(|err| invalid(inputs_text(&err)))?;
        Ok(())
    }
}
