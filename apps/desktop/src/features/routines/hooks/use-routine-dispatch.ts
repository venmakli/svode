import { useCallback, useEffect, useRef, useState } from "react";

import { useAgentAdapterDictionary } from "@/features/agent-adapters";
import type { CollectionActionState } from "@/features/collection";
import * as m from "@/paraglide/messages.js";

import {
  dispatchManualRoutine,
  type RoutineOwnerInput,
} from "../api/routines-api";
import { routineLaunchRefusalText } from "../lib/routine-launch-refusal";
import { RoutineLaunchRefusedError } from "../model/launch-refusal";
import { routineSessionRun } from "../model/routine-values";
import type {
  RoutineCatalogSnapshot,
  RoutineLaunchRefusal,
  RoutineItem,
  RoutineSessionTarget,
} from "../model/types";

export function useRoutineDispatch({
  items,
  onOpenSession,
  owner,
  executionAvailable = true,
  readOnly = false,
  refresh,
}: {
  items?: readonly RoutineItem[] | null;
  onOpenSession(target: RoutineSessionTarget): void;
  owner: RoutineOwnerInput;
  executionAvailable?: boolean;
  readOnly?: boolean;
  refresh?(): Promise<RoutineCatalogSnapshot | null>;
}) {
  const ownerKey = JSON.stringify(owner);
  const currentOwner = useRef<string | null>(ownerKey);
  useEffect(() => {
    currentOwner.current = ownerKey;
    return () => {
      currentOwner.current = null;
    };
  }, [ownerKey]);
  const inFlight = useRef(new Set<string>());
  const [pending, setPending] = useState<ReadonlySet<string>>(new Set());
  const [restart, setRestart] = useState<{
    ownerKey: string;
    item: RoutineItem;
    previousRunId: string;
    initiator: HTMLElement | null;
  } | null>(null);
  const latest = restart && items?.find((item) => item.id === restart.item.id);
  // Never revive an old warning when navigating back to a previous owner.
  if (
    restart &&
    (restart.ownerKey !== ownerKey ||
      readOnly ||
      !executionAvailable ||
      !latest ||
      latest.fingerprint !== restart.item.fingerprint ||
      latest.routineId !== restart.item.routineId ||
      latest.lastRun?.routineRunId !== restart.previousRunId ||
      latest.lastRun.active ||
      routineRunDisabledReason(latest))
  )
    setRestart(null);
  const agents = useAgentAdapterDictionary();
  const [lastError, setLastError] = useState<{
    key: string;
    previousRunId: string | undefined;
    message: string;
    refusal: RoutineLaunchRefusal | null;
  } | null>(null);

  const currentError = useCallback(
    (item: RoutineItem) =>
      lastError?.key === ownerKey + item.id &&
      lastError.previousRunId === item.lastRun?.routineRunId
        ? lastError
        : null,
    [lastError, ownerKey],
  );

  const getRunState = useCallback(
    (item: RoutineItem): CollectionActionState => {
      if (item.lastRun?.active) {
        return { status: routineSessionRun(item) ? "idle" : "pending" };
      }
      if (pending.has(ownerKey + item.id)) return { status: "pending" };
      const reason = readOnly
        ? m.repository_work_status_read_only()
        : executionAvailable
          ? routineRunDisabledReason(item)
          : m.routines_remote_definitions_only();
      if (reason) return { reason, status: "disabled" };
      const error = currentError(item);
      if (error) return { message: error.message, status: "error" };
      return { status: "idle" };
    },
    [currentError, executionAvailable, ownerKey, pending, readOnly],
  );

  const getRunRefusal = useCallback(
    (item: RoutineItem) => currentError(item)?.refusal ?? null,
    [currentError],
  );

  const openRunSession = useCallback(
    ({
      launchId,
      agentSessionId,
      routineRunId,
    }: {
      launchId: string;
      agentSessionId: string;
      routineRunId: string;
    }) =>
      onOpenSession({
        launchId,
        sessionId: agentSessionId,
        ...(executionAvailable && {
          routine: {
            projectPath: owner.projectPath,
            routineRunId,
            ownerKind: owner.ownerKind,
            ownerPath: owner.ownerPath,
            spaceId: owner.spaceId,
          },
        }),
      }),
    [executionAvailable, onOpenSession, owner],
  );

  const submit = useCallback(
    async (item: RoutineItem, confirmedPreviousRunId?: string) => {
      const key = ownerKey + item.id;
      const state = getRunState(item);
      if (state.status === "disabled") throw new Error(state.reason);
      if (
        item.lastRun?.active ||
        state.status === "pending" ||
        inFlight.current.has(key)
      )
        return;
      inFlight.current.add(key);
      setPending(new Set(inFlight.current));
      setLastError((current) => (current?.key === key ? null : current));
      const previousRunId = item.lastRun?.routineRunId;
      const initiator = document.activeElement;
      try {
        let result: Awaited<ReturnType<typeof dispatchManualRoutine>>;
        try {
          result = await dispatchManualRoutine(
            owner,
            item,
            confirmedPreviousRunId,
          );
        } catch (cause) {
          if (currentOwner.current !== ownerKey) return;
          await refresh?.();
          if (currentOwner.current !== ownerKey) return;
          setLastError({
            message:
              cause instanceof Error && cause.message
                ? cause.message
                : m.runtime_error_outcome_unknown(),
            refusal: null,
            key,
            previousRunId,
          });
          throw cause;
        }
        if (currentOwner.current !== ownerKey) return;
        const snapshot = await refresh?.();
        if (currentOwner.current !== ownerKey) return;
        const current = snapshot?.items.find((entry) => entry.id === item.id);
        if (
          result.status === "blocked" &&
          result.code === "confirmation_required" &&
          !confirmedPreviousRunId &&
          result.previousRunId &&
          result.previousRunId === previousRunId &&
          result.routineId === item.routineId &&
          current?.fingerprint === item.fingerprint &&
          current.routineId === item.routineId &&
          current.lastRun?.routineRunId === result.previousRunId
        ) {
          setRestart({
            ownerKey,
            item: current,
            previousRunId: result.previousRunId,
            initiator: initiator instanceof HTMLElement ? initiator : null,
          });
          return;
        }
        if (result.status === "blocked" || result.status === "failed") {
          const refusal = result.refusal;
          const message = refusal
            ? routineLaunchRefusalText(refusal, agents.label)
            : result.status === "failed"
              ? m.routines_launch_failed()
              : result.code === "confirmation_required" ||
                  (confirmedPreviousRunId &&
                    result.code === "fingerprint_conflict")
                ? m.routines_restart_changed()
                : result.message;
          setLastError({ message, refusal, key, previousRunId });
          throw refusal
            ? new RoutineLaunchRefusedError(message, refusal)
            : new Error(message);
        }
        if (snapshot && current?.lastRun?.routineRunId !== result.routineRunId)
          return;
        if (result.sourceSessionId && result.agentSessionId)
          openRunSession(result);
      } finally {
        inFlight.current.delete(key);
        setPending(new Set(inFlight.current));
      }
    },
    [agents, getRunState, openRunSession, owner, ownerKey, refresh],
  );

  const openLastSession = useCallback(
    (item: RoutineItem) => {
      const session = routineSessionRun(item);
      if (session) openRunSession(session);
    },
    [openRunSession],
  );

  const run = useCallback((item: RoutineItem) => submit(item), [submit]);
  const confirmation = restart && {
    itemId: restart.item.id,
    name: restart.item.name,
    initiator: restart.initiator,
    pending: pending.has(ownerKey + restart.item.id),
    cancel: () => setRestart(null),
    confirm: async () => {
      if (inFlight.current.has(ownerKey + restart.item.id)) return;
      try {
        await submit(restart.item, restart.previousRunId);
      } finally {
        setRestart((current) => (current === restart ? null : current));
      }
    },
  };
  return { confirmation, getRunRefusal, getRunState, openLastSession, run };
}

function routineRunDisabledReason(item: RoutineItem) {
  if (item.lastRun?.awaitingOutcome) return m.routines_awaiting_outcome();
  if (!item.valid || !item.definition) return m.routines_invalid_run_disabled();
  if (item.definition.trigger.type === "event") {
    return m.routines_manual_run_only();
  }
  if (item.definition.action.type !== "run_agent") {
    return m.routines_run_agent_only();
  }
  if (!item.definition.action.executor.trim()) {
    return m.routines_executor_required();
  }
  return null;
}
