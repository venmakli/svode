import { useCallback, useEffect, useRef, useState } from "react";
import { getNativeErrorMessage } from "@/platform/native/errors";
import {
  readOwnerProfile,
  updateOwnerProfile,
  type SshParticipantProfile,
  type ProfileSnapshot,
} from "../api/machine-api";

type ProfileState = {
  canonical: ProfileSnapshot | null;
  baseline: ProfileSnapshot | null;
  draft: SshParticipantProfile | null;
  pending: boolean;
  saving: boolean;
  error: string | null;
};

const empty: ProfileState = {
  canonical: null,
  baseline: null,
  draft: null,
  pending: false,
  saving: false,
  error: null,
};

function sameProfile(
  a: SshParticipantProfile | null,
  b: SshParticipantProfile | null,
) {
  return (
    a?.name.trim() === b?.name.trim() && a?.email.trim() === b?.email.trim()
  );
}

function sameRevision(a: ProfileSnapshot | null, b: ProfileSnapshot | null) {
  return a?.participantId === b?.participantId && a?.revision === b?.revision;
}

function fresh(
  current: ProfileState,
  canonical: ProfileSnapshot,
): ProfileState {
  const dirty = !sameProfile(current.draft, current.baseline?.profile ?? null);
  // Reconcile a lost acknowledgement by authoritative readback. Never replay.
  const matchesDraft = sameProfile(current.draft, canonical.profile);
  const preserve = dirty && !matchesDraft;
  return {
    canonical,
    baseline: preserve ? current.baseline : canonical,
    draft: preserve ? current.draft : canonical.profile,
    pending: false,
    saving: false,
    error: null,
  };
}

/** One host profile, with an optimistic baseline for drafts. Reads on opening,
 * focus/recovery and explicit check never discard an unsaved edit. */
export function useMachineProfile(
  machineId: string,
  open: boolean,
  revision: string | number = 0,
) {
  const [state, setState] = useState<ProfileState>(empty);
  const generation = useRef(0);
  const advanceGeneration = useCallback(() => ++generation.current, []);
  const inFlightSave = useRef(false);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const refresh = useCallback(async () => {
    if (!open || inFlightSave.current) return;
    const request = advanceGeneration();
    setState((current) => ({ ...current, pending: true }));
    try {
      const canonical = await readOwnerProfile(machineId);
      if (request === generation.current)
        setState((current) => fresh(current, canonical));
    } catch (error) {
      if (request === generation.current)
        setState((current) => ({
          ...current,
          pending: false,
          error: getNativeErrorMessage(error),
        }));
    }
  }, [advanceGeneration, machineId, open]);

  useEffect(() => {
    if (!open) return;
    void refresh();
    const onFocus = () => void refresh();
    window.addEventListener("focus", onFocus);
    return () => {
      advanceGeneration();
      window.removeEventListener("focus", onFocus);
    };
  }, [open, advanceGeneration, refresh, revision]);

  const dirty = !sameProfile(state.draft, state.baseline?.profile ?? null);
  const stale = dirty && !sameRevision(state.baseline, state.canonical);
  const nameValid = Boolean(state.draft?.name.trim());
  const emailValid = /^[^@\s<>]+@[^@\s<>]+$/.test(
    state.draft?.email.trim() ?? "",
  );
  const canSave =
    open &&
    state.draft !== null &&
    Boolean(state.baseline?.profile) &&
    dirty &&
    !stale &&
    !state.error &&
    !state.pending &&
    !state.saving &&
    nameValid &&
    emailValid;

  function edit(field: keyof SshParticipantProfile, value: string) {
    setState((current) => ({
      ...current,
      draft: current.draft ? { ...current.draft, [field]: value } : null,
    }));
  }

  function useLatest() {
    setState((current) => ({
      ...current,
      baseline: current.canonical,
      draft: current.canonical?.profile ?? null,
    }));
  }

  function keepDraft() {
    setState((current) => ({ ...current, baseline: current.canonical }));
  }

  async function save() {
    if (!canSave || !state.baseline || !state.draft || inFlightSave.current)
      return;
    advanceGeneration();
    inFlightSave.current = true;
    const draft = {
      name: state.draft.name.trim(),
      email: state.draft.email.trim(),
    };
    setState((current) => ({ ...current, saving: true }));
    try {
      const result = await updateOwnerProfile(machineId, state.baseline, draft);
      if (mounted.current)
        setState((current) => fresh(current, result.canonical));
    } catch (error) {
      if (mounted.current)
        setState((current) => ({
          ...current,
          saving: false,
          error: getNativeErrorMessage(error),
        }));
    } finally {
      inFlightSave.current = false;
    }
  }

  return {
    ...state,
    pending: state.pending || (open && !state.canonical && !state.error),
    dirty,
    stale,
    canSave,
    nameValid,
    emailValid,
    refresh,
    edit,
    useLatest,
    keepDraft,
    save,
  };
}

export type MachineProfile = ReturnType<typeof useMachineProfile>;
