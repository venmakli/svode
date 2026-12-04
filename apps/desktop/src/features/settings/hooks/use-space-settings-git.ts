import { useCallback, useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { coalesceByKey } from "@/shared/lib/coalesce-by-key";
import type { GitUserPolicy } from "@/features/git";
import type { SpaceGitType, SpaceInfo } from "@/features/space";
import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  getGitSubmoduleUrl,
  getSettingsGitUserPolicy,
  getSettingsGitRemote,
  getSettingsGitStatus,
  getSpaceGitType,
  listenGitCommitted,
  setSettingsGitUserPolicy,
  setGitRemote,
  type GitSetRemoteResult,
} from "../api";
import {
  effectiveGitPolicy,
  gitAutomationPolicy,
  gitAutomationPreset,
  type GitAutomationPreset,
} from "../model/git-automation";

interface UseSpaceSettingsGitOptions {
  open: boolean;
  spacePath: string;
  activeRootPath: string | null;
  isRoot: boolean;
  spaces: Pick<SpaceInfo, "id" | "path" | "relativePath">[];
}

export type GitPolicyField = keyof GitUserPolicy;

export function useSpaceSettingsGit({
  open,
  spacePath,
  activeRootPath,
  isRoot,
  spaces,
}: UseSpaceSettingsGitOptions) {
  const [loaded, setLoaded] = useState(false);
  const [gitType, setGitType] = useState<SpaceGitType | null>(null);
  const [submoduleUrl, setSubmoduleUrl] = useState<string | null>(null);
  const [remoteUrl, setRemoteUrl] = useState("");
  const [savedRemoteUrl, setSavedRemoteUrl] = useState("");
  const [branch, setBranch] = useState<string | null>(null);
  const [autoSync, setAutoSync] = useState(false);
  const [autoCommitStructural, setAutoCommitStructural] = useState(false);
  const [autoCommitSystem, setAutoCommitSystem] = useState(false);
  const [autoCommitContent, setAutoCommitContent] = useState(false);
  // "Custom" chosen in the preset select keeps the switches shown even
  // while they match a preset.
  const [customChosen, setCustomChosen] = useState(false);
  const [presetPending, setPresetPending] = useState(false);
  const [policyPending, setPolicyPending] = useState<
    ReadonlySet<GitPolicyField>
  >(() => new Set());
  const [pendingRemote, setPendingRemote] = useState<string | null>(null);
  const [applyingRemote, setApplyingRemote] = useState(false);
  const [remoteUpdateResult, setRemoteUpdateResult] =
    useState<GitSetRemoteResult | null>(null);
  const gitPolicyRef = useRef<GitUserPolicy>({
    autoSync: false,
    autoCommitStructural: false,
    autoCommitSystem: false,
    autoCommitContent: false,
  });
  const gitInfoGenerationRef = useRef(0);
  const remoteNeedsReadback = useRef(false);
  const policyNeedsReadback = useRef(false);
  const registeredFolder = spaces.find(
    (space) => space.path === spacePath,
  )?.relativePath;
  const spaceFolder =
    registeredFolder ??
    (isRemoteCopyKey(spacePath) ? undefined : spacePath.split("/").pop());

  const applyGitPolicyState = useCallback((policy: GitUserPolicy) => {
    gitPolicyRef.current = policy;
    setAutoSync(policy.autoSync);
    setAutoCommitStructural(policy.autoCommitStructural);
    setAutoCommitSystem(policy.autoCommitSystem);
    setAutoCommitContent(policy.autoCommitContent);
  }, []);

  const loadGitConfig = useCallback(async () => {
    if (!spacePath) return;
    try {
      const policy = await getSettingsGitUserPolicy({
        spacePath,
        projectPath: activeRootPath,
      });
      // A stored combination of content commits without structural or
      // system commits shows as on and is written normalized on next save.
      applyGitPolicyState(effectiveGitPolicy(policy));
    } catch (err) {
      console.error("Failed to load git config:", err);
    }
  }, [activeRootPath, applyGitPolicyState, spacePath]);

  // A reload after a commit keeps the shown values until the new ones arrive,
  // so the owner's summary and fields do not flash empty.
  const loadGitInfo = useCallback(async () => {
    if (!spacePath) return;
    const generation = ++gitInfoGenerationRef.current;
    setRemoteUpdateResult(null);

    const remotePromise = getSettingsGitRemote(spacePath).catch(() => null);
    const statusPromise = getSettingsGitStatus(spacePath).catch(() => null);
    let nextGitType: SpaceGitType | null = null;
    let nextSubmoduleUrl: string | null = null;

    if (!isRoot && activeRootPath) {
      try {
        nextGitType = await getSpaceGitType({
          projectPath: activeRootPath,
          spacePath,
        });
        if (nextGitType === "submodule" && spaceFolder) {
          nextSubmoduleUrl = await getGitSubmoduleUrl({
            projectPath: activeRootPath,
            spaceFolder,
          });
        }
      } catch {
        nextGitType = null;
      }
    }

    const [remote, status] = await Promise.all([remotePromise, statusPromise]);
    if (gitInfoGenerationRef.current !== generation) return;

    setGitType(nextGitType);
    setSubmoduleUrl(nextSubmoduleUrl);
    setRemoteUrl(remote ?? "");
    setSavedRemoteUrl(remote ?? "");
    setBranch(
      status?.branch && status.branch !== "HEAD" ? status.branch : null,
    );
  }, [spacePath, isRoot, activeRootPath, spaceFolder]);

  useEffect(() => {
    if (!open || !spacePath) return;
    setCustomChosen(false);
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    // Commits during a reload share one reload after it.
    const reload = coalesceByKey(loadGitInfo);
    const ready = listenGitCommitted(spacePath, () => {
      if (!cancelled) void reload(spacePath);
    })
      .then((nextUnlisten) => {
        if (cancelled) nextUnlisten();
        else unlisten = nextUnlisten;
      })
      .catch((error: unknown) => {
        console.warn("Failed to subscribe to Git settings changes:", error);
      });
    const preload = window.setTimeout(() => {
      void ready.then(async () => {
        if (cancelled) return;
        await Promise.all([loadGitConfig(), reload(spacePath)]);
        if (!cancelled) setLoaded(true);
      });
    }, 0);
    return () => {
      cancelled = true;
      window.clearTimeout(preload);
      if (unlisten) unlisten();
      gitInfoGenerationRef.current += 1;
    };
  }, [open, spacePath, loadGitConfig, loadGitInfo]);

  // A missing reply is not proof of a failed write. Read the exact host
  // configuration first, keeping a differing draft for explicit review.
  async function readRemoteBack(draft: string) {
    try {
      const actual = (await getSettingsGitRemote(spacePath)) ?? "";
      setSavedRemoteUrl(actual);
      setRemoteUrl(draft === actual ? actual : draft);
      setRemoteUpdateResult(null);
      remoteNeedsReadback.current = false;
    } catch {
      remoteNeedsReadback.current = true;
    }
  }

  async function applyRemote(newUrl: string) {
    setApplyingRemote(true);
    try {
      if (remoteNeedsReadback.current) {
        await readRemoteBack(newUrl);
        return;
      }
      const space = spaces.find((candidate) => candidate.path === spacePath);
      const result = await setGitRemote({
        spacePath,
        url: newUrl,
        projectPath: activeRootPath ?? null,
        spaceId: space?.id ?? null,
      });
      setSavedRemoteUrl(newUrl);
      setRemoteUrl(newUrl);
      setRemoteUpdateResult(result);
      toast.success(m.toast_settings_saved());
    } catch (err) {
      console.error("Failed to set remote:", err);
      if (err instanceof RuntimeOutcomeUnknownError) {
        remoteNeedsReadback.current = true;
        await readRemoteBack(newUrl);
        toast.error(m.runtime_error_outcome_unknown());
      } else {
        toast.error(m.toast_error());
        setRemoteUrl(savedRemoteUrl);
      }
    } finally {
      setApplyingRemote(false);
    }
  }

  function handleRemoteBlur() {
    if (applyingRemote) return;
    const next = remoteUrl.trim();
    if (next === savedRemoteUrl) return;
    if (next === "") {
      setRemoteUrl(savedRemoteUrl);
      return;
    }
    setPendingRemote(next);
  }

  function handleRemoteChange(value: string) {
    setRemoteUpdateResult(null);
    setRemoteUrl(value);
  }

  async function readPolicyBack(expected: GitUserPolicy) {
    try {
      const actual = effectiveGitPolicy(
        await getSettingsGitUserPolicy({
          spacePath,
          projectPath: activeRootPath,
        }),
      );
      if (gitPolicyRef.current === expected) applyGitPolicyState(actual);
      policyNeedsReadback.current = false;
    } catch {
      policyNeedsReadback.current = true;
    }
  }

  // Every write stores the effective policy: turning content commits on
  // turns structural and system commits on with them.
  async function writePolicy(requested: GitUserPolicy, label: string) {
    const previous = gitPolicyRef.current;
    if (policyNeedsReadback.current) {
      await readPolicyBack(previous);
      return;
    }
    const next = effectiveGitPolicy(requested);
    applyGitPolicyState(next);
    try {
      await setSettingsGitUserPolicy({
        spacePath,
        projectPath: activeRootPath,
        policy: next,
      });
    } catch (err) {
      console.error(`Failed to save git ${label} policy:`, err);
      if (err instanceof RuntimeOutcomeUnknownError) {
        policyNeedsReadback.current = true;
        await readPolicyBack(next);
        toast.error(m.runtime_error_outcome_unknown());
      } else {
        if (gitPolicyRef.current === next) applyGitPolicyState(previous);
        toast.error(m.toast_error());
      }
    }
  }

  // Each switch applies at once; the field stays pending until its write ends.
  // A changed switch shows the custom combination from then on.
  async function handlePolicyChange(field: GitPolicyField, value: boolean) {
    setCustomChosen(true);
    setPolicyPending((current) => new Set(current).add(field));
    try {
      await writePolicy({ ...gitPolicyRef.current, [field]: value }, field);
    } finally {
      setPolicyPending((current) => {
        const rest = new Set(current);
        rest.delete(field);
        return rest;
      });
    }
  }

  // "Manual" and "Automatic" set all four switches in one write; "Custom"
  // only shows them.
  async function handlePresetChange(next: GitAutomationPreset) {
    setCustomChosen(next === "custom");
    if (next === "custom") return;
    setPresetPending(true);
    try {
      await writePolicy(
        gitAutomationPolicy(next, gitPolicyRef.current),
        "preset",
      );
    } finally {
      setPresetPending(false);
    }
  }

  const preset: GitAutomationPreset = customChosen
    ? "custom"
    : gitAutomationPreset({
        autoSync,
        autoCommitStructural,
        autoCommitSystem,
        autoCommitContent,
      });

  function cancelPendingRemote() {
    setPendingRemote(null);
    setRemoteUrl(savedRemoteUrl);
  }

  async function confirmPendingRemote() {
    const target = pendingRemote;
    setPendingRemote(null);
    if (target) await applyRemote(target);
  }

  return {
    loaded,
    gitType,
    submoduleUrl,
    remoteUrl,
    savedRemoteUrl,
    branch,
    autoSync,
    autoCommitStructural,
    autoCommitSystem,
    autoCommitContent,
    preset,
    presetPending,
    policyPending,
    pendingRemote,
    applyingRemote,
    remoteUpdateResult,
    setRemoteUrl: handleRemoteChange,
    handleRemoteBlur,
    handlePolicyChange,
    handlePresetChange,
    cancelPendingRemote,
    confirmPendingRemote,
  };
}

export type SpaceSettingsGit = ReturnType<typeof useSpaceSettingsGit>;
