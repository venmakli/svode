//! Exact metadata-only product config binding, held across the current
//! receipt transaction. No path from the saved B0 can select an operation.

use super::*;
use crate::legacy_permissions::{
    LegacyAppConfigTarget, LegacyAppConfigTargetObservation, close_verified_app_config,
    config_changed,
};
use crate::legacy_transition::LegacyConfigTargetBinding;

pub(super) struct BoundConfigTarget {
    target: LegacyAppConfigTarget,
    binding: LegacyConfigTargetBinding,
}

impl BoundConfigTarget {
    pub(super) fn open(
        locked: &LockedReceipt,
        transition: &LegacyTransition,
        provider: &mut impl LegacyConfigTargetProvider,
    ) -> Result<Self, InstallError> {
        if transition.boot_baseline.is_some() && transition.config_target.is_none() {
            // No retrofit of a prior unbound B0, even with a valid seal.
            return Err(config_changed());
        }
        let path = provider.resolve_config_target()?;
        if transition
            .config_target
            .as_ref()
            .is_some_and(|bound| bound.path.as_os_str() != path.as_os_str())
            || path.starts_with(&locked.identity.path)
            || locked.identity.path.starts_with(&path)
        {
            return Err(config_changed());
        }
        let target = LegacyAppConfigTarget::open(&path)?;
        let observed = target.observe()?;
        let binding = transition
            .config_target
            .clone()
            .unwrap_or_else(|| observed.binding());
        binding.validate()?;
        let result = Self { target, binding };
        if result.observe(provider, transition.boot_baseline.is_some())? != observed {
            return Err(config_changed());
        }
        Ok(result)
    }

    pub(super) fn binding(&self) -> &LegacyConfigTargetBinding {
        &self.binding
    }

    pub(super) fn observe(
        &self,
        provider: &mut impl LegacyConfigTargetProvider,
        allow_tightened: bool,
    ) -> Result<LegacyAppConfigTargetObservation, InstallError> {
        if provider.resolve_config_target()?.as_os_str() != self.binding.path.as_os_str() {
            return Err(config_changed());
        }
        let observed = self.target.observe()?;
        observed.require_binding(&self.binding, allow_tightened)?;
        if provider.resolve_config_target()?.as_os_str() != self.binding.path.as_os_str()
            || self.target.observe()? != observed
        {
            return Err(config_changed());
        }
        Ok(observed)
    }
}

impl Layout {
    pub(super) fn close_bound_config(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        transition: &LegacyTransition,
        config: &BoundConfigTarget,
        provider: &mut impl LegacyConfigTargetProvider,
        observe_boot: &mut impl FnMut() -> Result<crate::LegacyBootGeneration, InstallError>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        // No saved B1 result and no repeated seal write; the changed boot
        // must freshly match a trustworthy prior sealed B0 on every check.
        if transition.config_target.as_ref() != Some(config.binding())
            || transition
                .continuity_seal
                .as_deref()
                .is_none_or(|value| value == UNSEALED_CONTINUITY)
        {
            return Err(continuity_seal_changed());
        }
        let mut verify = |expected: &LegacyAppConfigTargetObservation| {
            if config.observe(provider, true)? != *expected {
                return Err(config_changed());
            }
            let (boundary, generation) = self.complete_or_verify_continuity(
                locked,
                desktop,
                transition,
                LegacyBootBoundary::ChangedGeneration,
                config,
                provider,
                observe_boot,
                verify_pins,
            )?;
            if boundary != LegacyBootBoundary::ChangedGeneration
                || config.observe(provider, true)? != *expected
            {
                return Err(config_changed());
            }
            Ok(generation)
        };
        match &config.target {
            LegacyAppConfigTarget::Present(directory) => {
                // Reuse the one exact descriptor mode closure; the verifier
                // repeats full seal/source/boot and exact target readback.
                close_verified_app_config(directory, |observed| {
                    verify(&LegacyAppConfigTargetObservation::Present(observed.clone()))
                })
            }
            LegacyAppConfigTarget::Absent(_) => {
                let before = config.target.observe()?;
                verify(&before)?;
                // An absent target/parent is never created by this owner.
                Ok(())
            }
        }
    }
}
