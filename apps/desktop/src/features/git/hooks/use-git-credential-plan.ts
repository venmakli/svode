import { useEffect, useLayoutEffect, useRef, useState } from "react";
import * as spaceFeature from "@/features/space";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import {
  checkGitCredentials,
  prepareGitCredentials,
  saveGitCredentials,
  type GitCredentialPlan,
  type GitCredentialTarget,
} from "../api/git-credential-actions";

/** One explicit dialog owns the non-secret ticket and its original route.
 * Passwords are never React state, persisted intent, or retry parameters. */
export function useGitCredentialPlan(
  open: boolean,
  target: GitCredentialTarget | null | undefined,
  onConfirmed: () => Promise<void>,
) {
  const scope = open && target ? JSON.stringify(target) : null;
  const generation = useRef({ scope, value: 0 });
  if (generation.current.scope !== scope)
    generation.current = { scope, value: generation.current.value + 1 };
  const owner = scope ? `${generation.current.value}:${scope}` : null;
  const latest = useRef(owner);
  // Work that crossed a layout-unmount or retarget must never invoke the
  // old callback on a replacement same-path opening.
  useLayoutEffect(() => {
    latest.current = owner;
    return () => {
      latest.current = null;
    };
  }, [owner]);
  const [revision, setRevision] = useState(0);
  const [result, setResult] = useState<{
    owner: string;
    plan: GitCredentialPlan | null;
    error: string | null;
    unknown: boolean;
    localOpening?: number;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<{
    owner: string;
    error: string;
  } | null>(null);
  const busyRef = useRef(false);

  useEffect(() => {
    if (!owner) return;
    let disposed = false;
    const snapshot = JSON.parse(scope!) as GitCredentialTarget;
    const localOpening = spaceFeature.getRootOpeningEpoch();
    if (snapshot.remoteUrl.toLowerCase().startsWith("http://")) {
      setResult({
        owner,
        plan: null,
        error: m.git_remote_auth_https_required(),
        unknown: false,
      });
      return;
    }
    void prepareGitCredentials(snapshot).then(
      (plan) => {
        if (!disposed && latest.current === owner) {
          const staleLocal =
            snapshot.kind !== "root_clone" &&
            plan.copySession === undefined &&
            spaceFeature.getRootOpeningEpoch() !== localOpening;
          setResult({
            owner,
            plan: staleLocal ? null : plan,
            error: staleLocal ? m.git_remote_auth_plan_failed() : null,
            unknown: false,
            localOpening,
          });
        }
      },
      () => {
        if (!disposed && latest.current === owner)
          setResult({
            owner,
            plan: null,
            error: m.git_remote_auth_plan_failed(),
            unknown: false,
          });
      },
    );
    return () => {
      disposed = true;
    };
  }, [owner, scope, revision]);

  const current = result?.owner === owner ? result : null;
  const plan = current?.plan ?? null;
  const inspectAgain = () => {
    setResult(null);
    setRevision((value) => value + 1);
  };
  async function submit(username: string, password: string) {
    if (!owner || !plan?.planId || current?.unknown || busyRef.current) return;
    const opening = getActiveCopySession();
    const localOpening = current?.localOpening;
    const staleLocal =
      plan.target.kind !== "root_clone" &&
      plan.copySession === undefined &&
      spaceFeature.getRootOpeningEpoch() !== localOpening;
    if (
      staleLocal ||
      (plan.copySession !== undefined && plan.copySession !== opening)
    ) {
      setFailure({ owner, error: m.git_remote_auth_plan_failed() });
      inspectAgain();
      return;
    }
    busyRef.current = true;
    setBusy(true);
    setFailure(null);
    try {
      await saveGitCredentials(plan, username, password);
      if (latest.current !== owner) return;
      if (
        getActiveCopySession() !== opening ||
        (plan.target.kind !== "root_clone" &&
          plan.copySession === undefined &&
          spaceFeature.getRootOpeningEpoch() !== localOpening)
      ) {
        setResult({ owner, plan, error: null, unknown: true, localOpening });
        return;
      }
      await onConfirmed().catch(() => {});
      if (latest.current === owner) inspectAgain();
    } catch (error) {
      if (latest.current !== owner) return;
      if (error instanceof RuntimeOutcomeUnknownError) {
        setResult({ owner, plan, error: null, unknown: true, localOpening });
      } else {
        setFailure({ owner, error: m.git_remote_auth_save_failed() });
        inspectAgain();
      }
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  }
  async function check() {
    if (!owner || !plan || !current?.unknown || busyRef.current) return;
    const opening = getActiveCopySession();
    const checkLocalOpening = spaceFeature.getRootOpeningEpoch();
    busyRef.current = true;
    setBusy(true);
    try {
      const outcome = await checkGitCredentials(plan);
      if (
        latest.current !== owner ||
        getActiveCopySession() !== opening ||
        (plan.target.kind !== "root_clone" &&
          plan.copySession === undefined &&
          spaceFeature.getRootOpeningEpoch() !== checkLocalOpening)
      )
        return;
      if (outcome === "saved") {
        await onConfirmed().catch(() => {});
        if (latest.current === owner) inspectAgain();
      } else if (outcome === "failed") {
        setFailure({ owner, error: m.git_remote_auth_save_failed() });
        inspectAgain();
      }
    } catch {
      // A disconnected or changed copy is not a receipt of either result.
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  }
  return {
    plan,
    busy,
    loading: !!owner && !current,
    unknown: current?.unknown === true,
    error: current?.error ?? (failure?.owner === owner ? failure.error : null),
    submit,
    check,
  };
}
