import { useCallback, useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  gitAuthChallengeFromRemoteUrl,
  type GitAuthChallenge,
} from "@/features/git";
import type { LfsMissing, LfsState, LfsUnsent } from "@/features/space";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  diagnoseLfsRemote as diagnoseLfsRemoteApi,
  getLfsStatus,
  getSettingsGitAvailability,
  listenLfsStateChanged,
  repairLfs as repairLfsApi,
  type LfsRemoteDiagnostic,
} from "../api";

interface UseSpaceStorageLfsOptions {
  open: boolean;
  projectPath: string;
  currentSpaceId: string | null;
  lfsRemoteEnabled: boolean;
}

export function useSpaceStorageLfs({
  open,
  projectPath,
  currentSpaceId,
  lfsRemoteEnabled,
}: UseSpaceStorageLfsOptions) {
  const [lfsAvailable, setLfsAvailable] = useState<boolean>(false);
  const [lfsAvailabilityLoaded, setLfsAvailabilityLoaded] = useState(false);
  const [lfsVersion, setLfsVersion] = useState<string | null>(null);
  const [lfsState, setLfsState] = useState<LfsState>("n/a");
  const [lfsMissing, setLfsMissing] = useState<LfsMissing | null>(null);
  const [lfsUnsent, setLfsUnsent] = useState<LfsUnsent | null>(null);
  const [lfsRepairInFlight, setLfsRepairInFlight] = useState(false);
  const [lfsRemoteDiagnostic, setLfsRemoteDiagnostic] =
    useState<LfsRemoteDiagnostic | null>(null);
  const [lfsRemoteDiagnosticInFlight, setLfsRemoteDiagnosticInFlight] =
    useState(false);
  const [lfsRemoteAuthOpen, setLfsRemoteAuthOpen] = useState(false);
  const [lfsRemoteAuthChallenge, setLfsRemoteAuthChallenge] =
    useState<GitAuthChallenge | null>(null);
  const [lfsRemoteAuthSaving, setLfsRemoteAuthSaving] = useState(false);
  const authIntentRef = useRef<"diagnostic" | "repair">("diagnostic");
  const [lfsRemoteAuthError, setLfsRemoteAuthError] = useState<string | null>(
    null,
  );
  const lfsRemoteDiagnosticInFlightRef = useRef(false);
  const external = isRemoteCopyKey(projectPath);
  const ownerKey = JSON.stringify([open, projectPath, currentSpaceId]);
  const ownerKeyRef = useRef(ownerKey);
  const stateInterestRef = useRef<Promise<void> | undefined>(undefined);
  const stateReadRef = useRef(0);
  ownerKeyRef.current = ownerKey;

  const loadLfsState = useCallback(async () => {
    const interest = stateInterestRef.current;
    if (!projectPath || !interest) return;
    await interest;
    if (
      stateInterestRef.current !== interest ||
      ownerKeyRef.current !== ownerKey
    )
      return;
    const request = ++stateReadRef.current;
    try {
      const status = await getLfsStatus({
        projectPath,
        spaceId: currentSpaceId,
      });
      if (external && ownerKeyRef.current === ownerKey) {
        setLfsAvailable(status.gitLfsAvailable === true);
        setLfsVersion(status.gitLfsVersion ?? null);
        setLfsAvailabilityLoaded(true);
      }
      if (
        ownerKeyRef.current === ownerKey &&
        stateReadRef.current === request
      ) {
        setLfsState(status.state);
        setLfsMissing(status.missing);
        setLfsUnsent(status.unsent ?? null);
      }
    } catch (err) {
      console.warn("get_lfs_status failed:", err);
      if (external && ownerKeyRef.current === ownerKey) {
        setLfsAvailable(false);
        setLfsVersion(null);
        setLfsAvailabilityLoaded(false);
      }
      if (
        ownerKeyRef.current === ownerKey &&
        stateReadRef.current === request
      ) {
        setLfsState("n/a");
        setLfsMissing(null);
        setLfsUnsent(null);
      }
    }
  }, [projectPath, currentSpaceId, ownerKey, external]);

  const loadLfsAvailability = useCallback(async () => {
    const owner = ownerKeyRef.current;
    try {
      const avail = await getSettingsGitAvailability();
      if (owner !== ownerKeyRef.current) return;
      setLfsAvailable(avail.gitLfs);
      setLfsVersion(avail.gitLfsVersion);
    } catch {
      if (owner !== ownerKeyRef.current) return;
      setLfsAvailable(false);
      setLfsVersion(null);
    } finally {
      if (owner === ownerKeyRef.current) setLfsAvailabilityLoaded(true);
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    setLfsAvailabilityLoaded(false);
    setLfsAvailable(false);
    setLfsRemoteAuthOpen(false);
    setLfsRemoteAuthChallenge(null);
    if (!external) void loadLfsAvailability();
  }, [open, projectPath, external, loadLfsAvailability]);

  const runLfsRemoteDiagnostic = useCallback(
    async (
      promptForAuth: boolean,
      intent: "diagnostic" | "repair" = "diagnostic",
    ) => {
      if (!projectPath || lfsRemoteDiagnosticInFlightRef.current) return null;
      lfsRemoteDiagnosticInFlightRef.current = true;
      setLfsRemoteDiagnosticInFlight(true);
      setLfsRemoteDiagnostic(null);
      try {
        const diagnostic = await diagnoseLfsRemoteApi({
          projectPath,
          spaceId: currentSpaceId,
        });
        if (ownerKeyRef.current !== ownerKey) return null;
        setLfsRemoteDiagnostic(diagnostic);
        setLfsState(diagnostic.state);
        const authChallenge = authChallengeFromLfsDiagnostic(diagnostic);
        setLfsRemoteAuthChallenge(authChallenge);
        if (promptForAuth && authChallenge) {
          authIntentRef.current = intent;
          setLfsRemoteAuthError(null);
          setLfsRemoteAuthOpen(true);
        }
        return diagnostic;
      } catch (err) {
        console.error("diagnose_lfs_remote failed:", err);
        toast.error(m.toast_error());
        return null;
      } finally {
        lfsRemoteDiagnosticInFlightRef.current = false;
        setLfsRemoteDiagnosticInFlight(false);
      }
    },
    [projectPath, currentSpaceId, ownerKey],
  );

  const diagnoseLfsRemote = useCallback(async () => {
    await runLfsRemoteDiagnostic(true);
  }, [runLfsRemoteDiagnostic]);

  useEffect(() => {
    if (!open || !lfsRemoteEnabled) {
      setLfsRemoteDiagnostic(null);
      setLfsRemoteAuthChallenge(null);
      return;
    }
    void runLfsRemoteDiagnostic(false);
  }, [open, lfsRemoteEnabled, runLfsRemoteDiagnostic]);

  useEffect(() => {
    if (!open || !projectPath) return;
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    stateInterestRef.current = listenLfsStateChanged(
      projectPath,
      (event) => {
        if (cancelled || (event.spaceId ?? null) !== currentSpaceId) return;
        stateReadRef.current += 1;
        const nextState = event.state;
        setLfsState(nextState);
        setLfsMissing(event.missing);
        setLfsUnsent(event.unsent ?? null);
        setLfsRemoteDiagnostic((current) =>
          current && current.state !== nextState ? null : current,
        );
      },
      () => {
        if (!cancelled) void loadLfsState();
      },
    )
      .then((nextUnlisten) => {
        if (cancelled) nextUnlisten();
        else unlisten = nextUnlisten;
      })
      .catch((error) => {
        if (!cancelled)
          console.warn("Failed to subscribe to LFS state:", error);
      });
    void loadLfsState();
    return () => {
      cancelled = true;
      stateInterestRef.current = undefined;
      stateReadRef.current += 1;
      if (unlisten) unlisten();
    };
  }, [open, projectPath, currentSpaceId, loadLfsState]);

  const repairLfs = useCallback(async () => {
    if (!projectPath || lfsRepairInFlight) return;
    setLfsRepairInFlight(true);
    setLfsRemoteDiagnostic(null);
    try {
      const next = await repairLfsApi({
        projectPath,
        spaceId: currentSpaceId,
      });
      if (ownerKeyRef.current !== ownerKey) return;
      setLfsState(next);
      if (next === "missing-creds" && lfsRemoteEnabled) {
        await runLfsRemoteDiagnostic(true, "repair");
      }
    } catch (err) {
      console.error("repair_lfs failed:", err);
      toast.error(m.toast_error());
    } finally {
      setLfsRepairInFlight(false);
    }
  }, [
    projectPath,
    currentSpaceId,
    lfsRepairInFlight,
    lfsRemoteEnabled,
    runLfsRemoteDiagnostic,
    ownerKey,
  ]);

  const setLfsRemoteAuthDialogOpen = useCallback((nextOpen: boolean) => {
    setLfsRemoteAuthOpen(nextOpen);
    if (!nextOpen) {
      setLfsRemoteAuthError(null);
    }
  }, []);

  const saveLfsRemoteAuthAndRetry = useCallback(async () => {
    if (!lfsRemoteAuthChallenge?.remoteUrl || lfsRemoteAuthSaving) return;
    setLfsRemoteAuthSaving(true);
    setLfsRemoteAuthError(null);
    try {
      const diagnostic = await runLfsRemoteDiagnostic(false);
      if (ownerKeyRef.current !== ownerKey) return;
      if (!diagnostic) {
        setLfsRemoteAuthError(m.git_remote_auth_save_failed());
        return;
      }
      if (diagnostic?.reason === "auth-required") {
        setLfsRemoteAuthChallenge(
          authChallengeFromLfsDiagnostic(diagnostic) ?? lfsRemoteAuthChallenge,
        );
        setLfsRemoteAuthError(m.git_remote_auth_invalid_error());
        return;
      }
      if (authIntentRef.current === "repair") {
        const next = await repairLfsApi({
          projectPath,
          spaceId: currentSpaceId,
        });
        if (ownerKeyRef.current !== ownerKey) return;
        setLfsState(next);
        if (next === "missing-creds") {
          setLfsRemoteAuthError(m.git_remote_auth_invalid_error());
          return;
        }
      }
      setLfsRemoteAuthOpen(false);
      setLfsRemoteAuthChallenge(null);
    } catch {
      setLfsRemoteAuthError(m.git_remote_auth_save_failed());
    } finally {
      setLfsRemoteAuthSaving(false);
    }
  }, [
    lfsRemoteAuthChallenge,
    lfsRemoteAuthSaving,
    runLfsRemoteDiagnostic,
    ownerKey,
    projectPath,
    currentSpaceId,
  ]);

  return {
    external,
    lfsAvailable,
    lfsAvailabilityLoaded,
    lfsVersion,
    lfsState,
    lfsMissing,
    lfsUnsent,
    lfsRepairInFlight,
    lfsRemoteDiagnostic,
    lfsRemoteDiagnosticInFlight,
    lfsRemoteAuthOpen,
    lfsRemoteAuthChallenge,
    lfsRemoteAuthSaving,
    lfsRemoteAuthError,
    loadLfsState,
    diagnoseLfsRemote,
    repairLfs,
    setLfsRemoteAuthDialogOpen,
    saveLfsRemoteAuthAndRetry,
  };
}

function authChallengeFromLfsDiagnostic(
  diagnostic: LfsRemoteDiagnostic,
): GitAuthChallenge | null {
  if (diagnostic.reason !== "auth-required") return null;
  if (!diagnostic.remoteUrl) return null;
  return gitAuthChallengeFromRemoteUrl({
    remoteUrl: diagnostic.remoteUrl,
    operation: "lfs-diagnostics",
    detail: diagnostic.detail,
  });
}
