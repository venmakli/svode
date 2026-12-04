import { useMemo, useState } from "react";
import * as m from "@/paraglide/messages.js";

import { gitAuthChallengeFromRemoteUrl } from "../model";
import type {
  RepositoryAccessPrimaryAction,
  RepositoryAccessSnapshot,
} from "../model/repository-access";

interface UseRepositoryAccessRecoveryOptions {
  remoteUrl: string;
  verify(): Promise<RepositoryAccessSnapshot | null>;
  onEditRemote(): void;
}

export function useRepositoryAccessRecovery({
  remoteUrl,
  verify,
  onEditRemote,
}: UseRepositoryAccessRecoveryOptions) {
  const [authOpen, setAuthOpen] = useState(false);
  const [authSaving, setAuthSaving] = useState(false);
  const [authError, setAuthError] = useState<string | null>(null);
  const [recommendationsOpen, setRecommendationsOpen] = useState(false);
  const challenge = useMemo(
    () =>
      remoteUrl.trim()
        ? gitAuthChallengeFromRemoteUrl({
            remoteUrl,
            operation: "unknown",
            detail: null,
          })
        : null,
    [remoteUrl],
  );

  function runPrimaryAction(action: RepositoryAccessPrimaryAction) {
    switch (action) {
      case "verify":
        void verify();
        break;
      case "authenticate":
        if (!challenge) {
          onEditRemote();
          return;
        }
        setAuthError(null);
        setAuthOpen(true);
        break;
      case "edit_remote":
        onEditRemote();
        break;
      case "recommendations":
        setRecommendationsOpen(true);
        break;
      case "none":
        break;
    }
  }

  async function saveAuthAndVerify() {
    if (!challenge?.remoteUrl || authSaving) return;
    setAuthSaving(true);
    setAuthError(null);
    try {
      const snapshot = await verify();
      if (snapshot?.status === "local" || snapshot?.status === "writable") {
        setAuthOpen(false);
        return;
      }
      setAuthError(m.git_access_auth_still_blocked());
    } catch {
      setAuthError(m.git_remote_auth_save_failed());
    } finally {
      setAuthSaving(false);
    }
  }

  function handleAuthOpenChange(open: boolean) {
    setAuthOpen(open);
    if (!open) setAuthError(null);
  }

  return {
    authError,
    authOpen,
    authSaving,
    challenge,
    recommendationsOpen,
    handleAuthOpenChange,
    runPrimaryAction,
    saveAuthAndVerify,
  };
}
