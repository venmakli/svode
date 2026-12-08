//! Read-only inventory of the existing exact verified historical cut.
//! No root lease upgrade, GC effect or ordinary owner activation here.

use super::*;

/// The two distinct eligible native observations. A reserved stage with a
/// complete record is not an incomplete stage, and neither this projection
/// nor a path alone grants removal authority.
#[allow(
    dead_code,
    reason = "prepared historical GC; removal follows separately"
)]
#[derive(Debug)]
pub(in crate::update) enum HistoricalGcCandidate {
    Complete {
        id: String,
        runtime: Runtime,
        physical_sha256: String,
    },
    IncompleteStage {
        leaf: String,
        physical_sha256: String,
    },
}

/// Borrow the same held parent transaction and root through the one
/// existing historical reader. Preserve the entire cut (including receipt,
/// retired evidence, selectors, Pending and every observed native tree)
/// for the later actual GC owner; the inventory is never a deletion grant.
#[allow(
    dead_code,
    reason = "prepared historical GC; removal follows separately"
)]
pub(in crate::update) struct PreparedHistoricalGcInventory<'a> {
    observation: PreparedHistoricalOrdinary<'a>,
    retained: BTreeSet<String>,
    candidates: Vec<HistoricalGcCandidate>,
}

#[allow(
    dead_code,
    reason = "prepared historical GC; removal follows separately"
)]
impl PreparedHistoricalGcInventory<'_> {
    pub(in crate::update) fn retained_runtime_ids(&self) -> &BTreeSet<String> {
        &self.retained
    }

    pub(in crate::update) fn candidates(&self) -> &[HistoricalGcCandidate] {
        &self.candidates
    }

    /// Exact readback under the original borrowed descriptors. A newly
    /// valid but different tree or selector is not this observation.
    pub(in crate::update) fn recheck(&self, layout: &Layout) -> Result<(), InstallError> {
        self.observation.reobserve(layout)?;
        Ok(())
    }
}

impl<'a> PreparedHistoricalOrdinary<'a> {
    /// Derive the eligible observations only from the exact native cut
    /// already verified by the ordinary historical reader. Do not scan
    /// caller-supplied paths or infer unreferenced from a missing selector.
    #[allow(
        dead_code,
        reason = "prepared historical GC; removal follows separately"
    )]
    pub(in crate::update) fn prepare_gc_inventory(
        &self,
        layout: &Layout,
    ) -> Result<PreparedHistoricalGcInventory<'a>, InstallError> {
        let observation = self.reobserve(layout)?;
        if observation
            .failed_standby_cut()
            .is_some_and(|cut| cut != FailedStandbyCut::Stable)
        {
            // The existing retained-ref helper also knows the exact from/to
            // references in a recoverable adjustment. Do not issue any GC
            // inventory while that adjustment has not become Stable.
            return Err(update_in_progress());
        }
        let verified = &observation.verified;
        let mut retained = observation
            .retained_pending_runtime_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        retained.insert(verified.current.clone());
        retained.extend(verified.standalone.clone());
        let entries = &verified.cut.entries;
        // A complete staging tree has a valid record but is not a final
        // runtime and not positively observed missing-record staging. An
        // incomplete or unclassified referenced state is equally unsafe.
        if entries.len() != verified.runtimes.len() + verified.incomplete.len()
            || retained
                .iter()
                .any(|id| !verified.runtimes.contains_key(id) || !entries.contains_key(id))
        {
            return Err(unverified());
        }
        let mut candidates = Vec::new();
        for (leaf, physical_sha256) in entries {
            match (
                observation.runtime(leaf),
                observation.incomplete_stages().contains(leaf),
            ) {
                (Some(runtime), false) => {
                    if !retained.contains(leaf) {
                        candidates.push(HistoricalGcCandidate::Complete {
                            id: leaf.clone(),
                            runtime: runtime.clone(),
                            physical_sha256: physical_sha256.clone(),
                        });
                    }
                }
                (None, true) if !retained.contains(leaf) => {
                    candidates.push(HistoricalGcCandidate::IncompleteStage {
                        leaf: leaf.clone(),
                        physical_sha256: physical_sha256.clone(),
                    });
                }
                _ => return Err(unverified()),
            }
        }
        Ok(PreparedHistoricalGcInventory {
            observation,
            retained,
            candidates,
        })
    }
}
