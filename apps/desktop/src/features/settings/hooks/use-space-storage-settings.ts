import { useCallback, useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { applyAssetsStrategy, countLocalFiles, getAssetsConfig } from "../api";
import type { LfsPolicyDiagnostic, LfsRemoteDiagnostic } from "../api";
import type { GitAuthChallenge } from "@/features/git";
import type {
  AssetsS3Config,
  AssetsStrategy,
  LfsMissing,
  LfsState,
  LfsUnsent,
} from "@/features/space";
import { useSpaceStorageConfig } from "./use-space-storage-config";
import type { useStorageS3 } from "./use-storage-s3";
import { useSpaceStorageLfs } from "./use-space-storage-lfs";
import { useSpaceStoragePolicyDiagnostics } from "./use-space-storage-policy-diagnostics";
import {
  canApplyStorageStrategyDraft,
  canReapplyLfsPolicy,
  canRunLfsPolicyDiagnostic,
  canRunLfsRemoteDiagnostic,
  storageStrategyWarningText,
  storageTargetKey,
  type BinaryRoutingDraftIssue,
} from "../model/storage-strategy";

interface UseSpaceStorageSettingsOptions {
  // The owner's strategy and the project setting: what a collapsed owner
  // block summarizes.
  open: boolean;
  // Its S3 pair, LFS state and diagnostics; defaults to `open`.
  detailsActive?: boolean;
  diagnosticsActive: boolean;
  spacePath: string;
  projectPath: string;
  currentSpaceId: string | null;
  isRoot: boolean;
  // Changes when the project's saved storage setting changes on the same
  // page, so a space block compares itself with the current one.
  projectSettingKey?: string | null;
}

export type StorageProjectConfigStatus = "loading" | "loaded" | "failed";

export interface UseSpaceStorageSettingsResult {
  assetsStrategy: AssetsStrategy;
  savedAssetsStrategy: AssetsStrategy;
  storageConfigLoaded: boolean;
  storageConfigError: boolean;
  retryStorageConfig: () => void;
  s3: ReturnType<typeof useStorageS3>;
  canSaveS3: boolean;
  canTestS3: boolean;
  testS3: () => Promise<void>;
  savedS3Config: AssetsS3Config | null;
  projectAssetsStrategy: AssetsStrategy;
  projectUnknownStrategy: boolean;
  projectS3Config: AssetsS3Config | null;
  projectConfigStatus: StorageProjectConfigStatus;
  projectDefaultApplied: boolean;
  inheritedFromProject: boolean;
  unknownStrategy: boolean;
  ownerSpaceId: string | null;
  binaryRoutingStatus: "legacy-preset" | "v1" | "unsupported";
  binaryRoutingVersion: number | null;
  binaryRoutingIssue: BinaryRoutingDraftIssue | null;
  binaryRoutingChanged: boolean;
  lfsExtensions: string;
  localExtensions: string;
  lfsThresholdEnabled: boolean;
  lfsThresholdMegabytes: string;
  currentSpacePath: string;
  currentSpaceId: string | null;
  isRoot: boolean;
  pendingStrategy: AssetsStrategy | null;
  // Untracked files the `local` rules keep out of Git that leaving `local`
  // releases; `null` when they could not be counted.
  pendingLocalFileCount: number | null;
  external: boolean;
  lfsAvailable: boolean;
  lfsAvailabilityLoaded: boolean;
  lfsVersion: string | null;
  applyingStrategy: boolean;
  strategyInFlight: AssetsStrategy | null;
  canApplyStrategy: boolean;
  s3Endpoint: string;
  s3Bucket: string;
  s3Region: string;
  s3Prefix: string;
  lfsState: LfsState;
  // With `lfsState` `ready`: the files the last download left and why.
  lfsMissing: LfsMissing | null;
  // The files whose content the next sync sends, and why it was not sent.
  lfsUnsent: LfsUnsent | null;
  lfsRepairInFlight: boolean;
  lfsRemoteDiagnostic: LfsRemoteDiagnostic | null;
  lfsRemoteDiagnosticInFlight: boolean;
  lfsRemoteAuthOpen: boolean;
  lfsRemoteAuthChallenge: GitAuthChallenge | null;
  lfsRemoteAuthSaving: boolean;
  lfsRemoteAuthError: string | null;
  lfsPolicyDiagnostic: LfsPolicyDiagnostic | null;
  lfsPolicyDiagnosticLoading: boolean;
  lfsPolicyDiagnosticError: boolean;
  canUpdateLfsPolicy: boolean;
  canUpdateLocalRules: boolean;
  setS3Endpoint: (value: string) => void;
  setS3Bucket: (value: string) => void;
  setS3Region: (value: string) => void;
  setS3Prefix: (value: string) => void;
  setLfsExtensions: (value: string) => void;
  setLocalExtensions: (value: string) => void;
  setLfsThresholdEnabled: (value: boolean) => void;
  setLfsThresholdMegabytes: (value: string) => void;
  selectStrategy: (next: AssetsStrategy) => Promise<void>;
  applySelectedStrategy: () => Promise<void>;
  useProjectStorageSetting: () => Promise<void>;
  saveS3: () => Promise<void>;
  diagnoseLfsRemote: () => Promise<void>;
  repairLfs: () => Promise<void>;
  setLfsRemoteAuthDialogOpen: (open: boolean) => void;
  saveLfsRemoteAuthAndRetry: (credentials: {
    username: string;
    password: string;
  }) => Promise<void>;
  updateLfsPolicy: () => Promise<void>;
  updateLocalRules: () => Promise<void>;
  refreshLfsPolicyDiagnostic: () => Promise<void>;
  cancelPendingStrategy: () => void;
  confirmPendingStrategy: () => Promise<void>;
}

export function useSpaceStorageSettings({
  open,
  detailsActive = open,
  diagnosticsActive,
  spacePath,
  projectPath,
  currentSpaceId,
  isRoot,
  projectSettingKey,
}: UseSpaceStorageSettingsOptions): UseSpaceStorageSettingsResult {
  const details = open && detailsActive;
  const currentTargetKey = storageTargetKey(projectPath, currentSpaceId);
  const currentTargetKeyRef = useRef(currentTargetKey);
  currentTargetKeyRef.current = currentTargetKey;
  const storageConfig = useSpaceStorageConfig({
    open,
    detailsOpen: details,
    spacePath,
    projectPath,
    currentSpaceId,
  });
  const lfsRemoteEnabled = canRunLfsRemoteDiagnostic({
    configLoaded: storageConfig.loadedForCurrentTarget,
    strategy: storageConfig.savedAssetsStrategy,
  });
  const lfsPolicyEnabled = canRunLfsPolicyDiagnostic({
    active: diagnosticsActive,
    configLoaded: storageConfig.loadedForCurrentTarget,
    inheritedFromProject: storageConfig.inheritedFromProject,
    strategy: storageConfig.savedAssetsStrategy,
  });
  const lfs = useSpaceStorageLfs({
    open: details,
    projectPath,
    currentSpaceId,
    lfsRemoteEnabled,
  });
  const lfsPolicy = useSpaceStoragePolicyDiagnostics({
    open: details,
    projectPath,
    currentSpaceId,
    enabled: lfsPolicyEnabled,
  });
  const {
    assetsStrategy,
    savedAssetsStrategy,
    loadedForCurrentTarget,
    savedS3Config,
    defaultS3Prefix,
    inheritedFromProject,
    unknownStrategy,
    ownerSpaceId,
    binaryRoutingStatus,
    binaryRoutingVersion,
    binaryRoutingConfig,
    binaryRoutingIssue,
    binaryRoutingChanged,
    lfsExtensions,
    localExtensions,
    lfsThresholdEnabled,
    lfsThresholdMegabytes,
    s3Endpoint,
    s3Bucket,
    s3Region,
    s3Prefix,
    setAssetsStrategy,
    setS3Endpoint,
    setS3Bucket,
    setS3Region,
    setS3Prefix,
    setLfsExtensions,
    setLocalExtensions,
    setLfsThresholdEnabled,
    setLfsThresholdMegabytes,
    markStrategyApplied,
  } = storageConfig;
  const { s3 } = storageConfig;
  const canSaveS3 = s3.canSave;
  const [projectAssetsStrategy, setProjectAssetsStrategy] =
    useState<AssetsStrategy>("local");
  const [projectUnknownStrategy, setProjectUnknownStrategy] = useState(false);
  const [projectS3Config, setProjectS3Config] = useState<AssetsS3Config | null>(
    null,
  );
  const [projectConfigStatus, setProjectConfigStatus] =
    useState<StorageProjectConfigStatus>("loading");
  const {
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
  } = lfs;
  useEffect(() => {
    if (details && s3.variables.catalog) void loadLfsState();
  }, [details, s3.variables.catalog, loadLfsState]);
  const {
    lfsPolicyDiagnostic,
    lfsPolicyDiagnosticLoading,
    lfsPolicyDiagnosticError,
    reloadLfsPolicyDiagnostic,
  } = lfsPolicy;
  const [pendingStrategy, setPendingStrategy] = useState<AssetsStrategy | null>(
    null,
  );
  const [pendingTargetKey, setPendingTargetKey] = useState<string | null>(null);
  const [pendingLocalFileCount, setPendingLocalFileCount] = useState<
    number | null
  >(0);
  const [applyingStrategy, setApplyingStrategy] = useState(false);
  const [strategyInFlight, setStrategyInFlight] =
    useState<AssetsStrategy | null>(null);
  const confirmingPendingStrategyRef = useRef(false);
  const applyingRef = useRef(false);

  const projectConfigLoadedForRef = useRef<string | null>(null);
  useEffect(() => {
    if (!open || !projectPath) return;
    let cancelled = false;
    // A reload after the project setting changed keeps the current comparison
    // until the new one arrives.
    if (projectConfigLoadedForRef.current !== projectPath)
      setProjectConfigStatus("loading");

    void getAssetsConfig({ projectPath, spaceId: null })
      .then((config) => {
        if (!cancelled) {
          setProjectUnknownStrategy(config.unknownStrategy);
          setProjectAssetsStrategy(
            config.unknownStrategy ? "local" : config.strategy,
          );
          setProjectS3Config(config.s3 ?? null);
          setProjectConfigStatus("loaded");
          projectConfigLoadedForRef.current = projectPath;
        }
      })
      .catch((err) => {
        console.error("Failed to load project storage settings:", err);
        if (!cancelled) setProjectConfigStatus("failed");
      });

    return () => {
      cancelled = true;
    };
  }, [open, projectPath, projectSettingKey]);

  const countCurrentLocalFiles = useCallback(async (): Promise<
    number | null
  > => {
    if (!spacePath) return 0;
    try {
      return await countLocalFiles({
        projectPath,
        spaceId: currentSpaceId,
      });
    } catch (err) {
      // The confirmation says that the number is unknown.
      console.warn("count_local_files failed:", err);
      return null;
    }
  }, [spacePath, projectPath, currentSpaceId]);

  const applyStrategy = useCallback(
    async (next: AssetsStrategy, useSavedConfig = false) => {
      if (!spacePath || applyingRef.current) return;
      applyingRef.current = true;
      const operationTargetKey = currentTargetKey;
      setApplyingStrategy(true);
      setStrategyInFlight(next);
      try {
        if (!binaryRoutingConfig || binaryRoutingStatus === "unsupported") {
          throw new Error(m.storage_lfs_rules_unsupported());
        }
        let s3Config: AssetsS3Config | null = null;
        if (next === "lfs-s3") {
          s3Config = useSavedConfig
            ? savedS3Config
            : {
                endpoint: s3Endpoint.trim(),
                bucket: s3Bucket.trim(),
                region: s3Region.trim(),
                prefix: s3Prefix.trim(),
              };
          if (!s3Config) {
            throw new Error(m.storage_project_setting_missing_s3());
          }
        }
        const result = await applyAssetsStrategy({
          projectPath,
          spaceId: currentSpaceId,
          strategy: next,
          binaryRouting: binaryRoutingConfig,
          s3Config,
          s3Bindings: next === "lfs-s3" && !useSavedConfig ? s3.bindings : null,
        });
        if (currentTargetKeyRef.current !== operationTargetKey) return;
        markStrategyApplied(next, s3Config, binaryRoutingConfig);
        void reloadLfsPolicyDiagnostic();
        if (result.warnings && result.warnings.length > 0) {
          toast.warning(
            m.storage_apply_warnings({
              count: String(result.warnings.length),
            }),
            {
              description: result.warnings
                .map(storageStrategyWarningText)
                .join("\n"),
            },
          );
        } else {
          toast.success(
            useSavedConfig && next !== "local"
              ? m.storage_lfs_policy_updated()
              : m.toast_settings_saved(),
          );
        }
      } catch (err) {
        console.error("Failed to apply assets strategy:", err);
        if (currentTargetKeyRef.current !== operationTargetKey) return;
        const detail =
          typeof err === "string"
            ? err
            : ((err as { message?: string })?.message ?? "");
        toast.error(detail || m.storage_apply_failed());
        setAssetsStrategy(next === "lfs-s3" ? "lfs-s3" : savedAssetsStrategy);
      } finally {
        applyingRef.current = false;
        if (currentTargetKeyRef.current === operationTargetKey) {
          setApplyingStrategy(false);
          setStrategyInFlight(null);
          void loadLfsState();
        }
      }
    },
    [
      s3.bindings,
      currentSpaceId,
      currentTargetKey,
      binaryRoutingConfig,
      binaryRoutingStatus,
      loadLfsState,
      markStrategyApplied,
      projectPath,
      reloadLfsPolicyDiagnostic,
      s3Bucket,
      s3Endpoint,
      s3Prefix,
      s3Region,
      savedS3Config,
      savedAssetsStrategy,
      setAssetsStrategy,
      spacePath,
    ],
  );

  useEffect(() => {
    if (open || applyingStrategy) return;
    setAssetsStrategy(savedAssetsStrategy);
    setPendingLocalFileCount(0);
    setPendingStrategy(null);
    setPendingTargetKey(null);
  }, [applyingStrategy, open, savedAssetsStrategy, setAssetsStrategy]);

  useEffect(() => {
    setPendingLocalFileCount(0);
    setPendingStrategy(null);
    setPendingTargetKey(null);
    setApplyingStrategy(false);
    setStrategyInFlight(null);
  }, [currentTargetKey]);

  const requestStrategyConfirmation = useCallback(
    async (next: AssetsStrategy) => {
      const requestTargetKey = currentTargetKey;
      const localFileCount = await countCurrentLocalFiles();
      if (currentTargetKeyRef.current !== requestTargetKey) return;
      setPendingLocalFileCount(localFileCount);
      setPendingStrategy(next);
      setPendingTargetKey(requestTargetKey);
    },
    [countCurrentLocalFiles, currentTargetKey],
  );

  const rejectUnsupportedMigration = useCallback(() => {
    toast.error(m.storage_migration_unsupported());
    setAssetsStrategy(savedAssetsStrategy);
    setPendingLocalFileCount(0);
    setPendingStrategy(null);
    setPendingTargetKey(null);
  }, [savedAssetsStrategy, setAssetsStrategy]);

  const selectStrategy = useCallback(
    async (next: AssetsStrategy) => {
      if (next === savedAssetsStrategy) {
        setAssetsStrategy(savedAssetsStrategy);
        setPendingLocalFileCount(0);
        setPendingStrategy(null);
        setPendingTargetKey(null);
        return;
      }
      if (savedAssetsStrategy !== "local") {
        rejectUnsupportedMigration();
        return;
      }
      if ((next === "lfs-remote" || next === "lfs-s3") && !lfsAvailable) {
        return;
      }
      setAssetsStrategy(next);
      setPendingLocalFileCount(0);
      setPendingStrategy(null);
      setPendingTargetKey(null);
    },
    [
      lfsAvailable,
      rejectUnsupportedMigration,
      savedAssetsStrategy,
      setAssetsStrategy,
    ],
  );

  const canApplyStrategy =
    loadedForCurrentTarget &&
    !s3.pending &&
    !s3.editor &&
    binaryRoutingStatus !== "unsupported" &&
    binaryRoutingConfig !== null &&
    canApplyStorageStrategyDraft({
      draft: assetsStrategy,
      saved: savedAssetsStrategy,
      lfsAvailable,
      canSaveS3,
      applying: applyingStrategy,
    });
  const canUpdateLfsPolicy =
    loadedForCurrentTarget &&
    !s3.pending &&
    !s3.editor &&
    binaryRoutingStatus !== "unsupported" &&
    binaryRoutingConfig !== null &&
    (binaryRoutingChanged ||
      lfsPolicyDiagnostic?.managedPolicyCurrent === false ||
      lfsPolicyDiagnostic?.lfsDeclaration === "missing") &&
    canReapplyLfsPolicy({
      strategy: savedAssetsStrategy,
      lfsAvailable,
      s3ConfigReady: Boolean(
        savedS3Config?.endpoint &&
        savedS3Config.bucket &&
        savedS3Config.region &&
        savedS3Config.prefix,
      ),
      applying: applyingStrategy,
    });

  // The local rules are saved by applying `local` again with them.
  const canUpdateLocalRules =
    loadedForCurrentTarget &&
    binaryRoutingStatus !== "unsupported" &&
    binaryRoutingConfig !== null &&
    binaryRoutingChanged &&
    savedAssetsStrategy === "local" &&
    assetsStrategy === "local" &&
    !applyingStrategy;

  const applySelectedStrategy = useCallback(async () => {
    if (!canApplyStrategy) return;
    await requestStrategyConfirmation(assetsStrategy);
  }, [assetsStrategy, canApplyStrategy, requestStrategyConfirmation]);

  const saveS3 = useCallback(async () => {
    if (applyingStrategy || !canSaveS3) return;
    if (savedAssetsStrategy !== "local" && savedAssetsStrategy !== "lfs-s3") {
      rejectUnsupportedMigration();
      return;
    }
    if (savedAssetsStrategy === "local" && !canApplyStrategy) {
      return;
    }
    if (savedAssetsStrategy === "lfs-s3") {
      await applyStrategy("lfs-s3");
      return;
    }
    await requestStrategyConfirmation("lfs-s3");
  }, [
    applyStrategy,
    applyingStrategy,
    canApplyStrategy,
    canSaveS3,
    rejectUnsupportedMigration,
    requestStrategyConfirmation,
    savedAssetsStrategy,
  ]);

  const updateLfsPolicy = useCallback(async () => {
    if (!canUpdateLfsPolicy) return;
    await applyStrategy(savedAssetsStrategy, true);
  }, [applyStrategy, canUpdateLfsPolicy, savedAssetsStrategy]);

  const updateLocalRules = useCallback(async () => {
    if (!canUpdateLocalRules) return;
    await applyStrategy("local", true);
  }, [applyStrategy, canUpdateLocalRules]);

  const cancelPendingStrategy = useCallback(() => {
    if (confirmingPendingStrategyRef.current) return;
    setAssetsStrategy(savedAssetsStrategy);
    setPendingStrategy(null);
    setPendingLocalFileCount(0);
    setPendingTargetKey(null);
  }, [savedAssetsStrategy, setAssetsStrategy]);

  const confirmPendingStrategy = useCallback(async () => {
    const target = pendingStrategy;
    const targetKey = pendingTargetKey;
    confirmingPendingStrategyRef.current = true;
    setPendingStrategy(null);
    setPendingLocalFileCount(0);
    setPendingTargetKey(null);
    try {
      if (target && targetKey === currentTargetKeyRef.current) {
        await applyStrategy(target);
      }
    } finally {
      confirmingPendingStrategyRef.current = false;
    }
  }, [applyStrategy, pendingStrategy, pendingTargetKey]);

  const projectDefaultApplied =
    !projectUnknownStrategy &&
    savedAssetsStrategy === projectAssetsStrategy &&
    (projectAssetsStrategy !== "lfs-s3" ||
      (sameS3Connection(savedS3Config, projectS3Config) &&
        savedS3Config?.prefix === defaultS3Prefix));

  const useProjectStorageSetting = useCallback(async () => {
    if (projectUnknownStrategy) return;
    if (projectAssetsStrategy === "lfs-s3") {
      if (savedAssetsStrategy !== "local" && savedAssetsStrategy !== "lfs-s3") {
        rejectUnsupportedMigration();
        return;
      }
      if (!lfsAvailable) return;
      if (!projectS3Config) {
        toast.error(m.storage_project_setting_missing_s3());
        return;
      }
      setAssetsStrategy("lfs-s3");
      setS3Endpoint(projectS3Config.endpoint);
      setS3Bucket(projectS3Config.bucket);
      setS3Region(projectS3Config.region);
      setS3Prefix(defaultS3Prefix);
      toast(m.storage_project_setting_loaded());
      return;
    }
    await selectStrategy(projectAssetsStrategy);
  }, [
    projectUnknownStrategy,
    projectAssetsStrategy,
    projectS3Config,
    defaultS3Prefix,
    lfsAvailable,
    rejectUnsupportedMigration,
    savedAssetsStrategy,
    selectStrategy,
    setAssetsStrategy,
    setS3Bucket,
    setS3Endpoint,
    setS3Prefix,
    setS3Region,
  ]);

  return {
    assetsStrategy,
    savedAssetsStrategy,
    storageConfigLoaded: loadedForCurrentTarget,
    storageConfigError: storageConfig.loadError,
    retryStorageConfig: storageConfig.retryLoad,
    s3,
    canSaveS3,
    canTestS3: s3.canTest && !applyingStrategy,
    testS3: s3.test,
    savedS3Config,
    projectAssetsStrategy,
    projectUnknownStrategy,
    projectS3Config,
    projectConfigStatus,
    projectDefaultApplied,
    inheritedFromProject,
    unknownStrategy,
    ownerSpaceId,
    binaryRoutingStatus,
    binaryRoutingVersion,
    binaryRoutingIssue,
    binaryRoutingChanged,
    lfsExtensions,
    localExtensions,
    lfsThresholdEnabled,
    lfsThresholdMegabytes,
    currentSpacePath: spacePath,
    currentSpaceId,
    isRoot,
    pendingStrategy,
    pendingLocalFileCount,
    external,
    lfsAvailable,
    lfsAvailabilityLoaded,
    lfsVersion,
    applyingStrategy,
    strategyInFlight,
    canApplyStrategy,
    s3Endpoint,
    s3Bucket,
    s3Region,
    s3Prefix,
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
    lfsPolicyDiagnostic,
    lfsPolicyDiagnosticLoading,
    lfsPolicyDiagnosticError,
    canUpdateLfsPolicy,
    canUpdateLocalRules,
    setS3Endpoint,
    setS3Bucket,
    setS3Region,
    setS3Prefix,
    setLfsExtensions,
    setLocalExtensions,
    setLfsThresholdEnabled,
    setLfsThresholdMegabytes,
    selectStrategy,
    applySelectedStrategy,
    useProjectStorageSetting,
    saveS3,
    diagnoseLfsRemote,
    repairLfs,
    setLfsRemoteAuthDialogOpen,
    saveLfsRemoteAuthAndRetry,
    updateLfsPolicy,
    updateLocalRules,
    refreshLfsPolicyDiagnostic: reloadLfsPolicyDiagnostic,
    cancelPendingStrategy,
    confirmPendingStrategy,
  };
}

function sameS3Connection(
  left: AssetsS3Config | null,
  right: AssetsS3Config | null,
) {
  return (
    left !== null &&
    right !== null &&
    left?.endpoint === right?.endpoint &&
    left?.bucket === right?.bucket &&
    left?.region === right?.region
  );
}
