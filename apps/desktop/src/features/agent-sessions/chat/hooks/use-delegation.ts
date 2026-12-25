import { createContext, useContext, useEffect, useRef, useState } from "react";
import {
  cancelAgentChild,
  type AgentAssignmentDto as Assignment,
  type AgentSessionKeyDto,
} from "../api/chat";
import { active, outcome, waiting } from "../model/delegation";
import { formatDuration } from "../model/format";

interface Layer {
  id: string;
  opener: HTMLElement | null;
}

export function useDelegation(rows: Assignment[], available: boolean) {
  const [stack, setStack] = useState<Layer[]>([]);
  const [seen, setSeen] = useState<Set<string>>(() => new Set());
  const pendingRef = useRef<HTMLElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  const answering = useRef(false);
  const selected = rows.find((row) => row.id === stack.at(-1)?.id);
  if (selected && outcome(selected) === "error" && !seen.has(selected.id)) {
    setSeen(new Set([...seen, selected.id]));
  }
  return {
    stack,
    rows,
    available,
    seen,
    setPending(node: HTMLElement | null) {
      pendingRef.current = node;
    },
    setBottom(node: HTMLDivElement | null) {
      bottomRef.current = node;
    },
    open(row: Assignment, opener: HTMLElement | null) {
      answering.current = false;
      setStack((current) => [...current, { id: row.id, opener }]);
    },
    switchTo(row: Assignment) {
      setStack((current) =>
        current.map((layer, i) =>
          i === current.length - 1 ? { ...layer, id: row.id } : layer,
        ),
      );
    },
    close(index: number) {
      setStack((current) => current.slice(0, index));
    },
    answer() {
      answering.current = true;
      setStack([]);
    },
    restore(layer?: Layer) {
      const target = answering.current ? pendingRef.current : layer?.opener;
      const fallback =
        pendingRef.current ??
        bottomRef.current?.querySelector<HTMLElement>(
          '[contenteditable="true"],textarea',
        ) ??
        bottomRef.current;
      (target?.isConnected ? target : fallback)?.focus({ preventScroll: true });
    },
  };
}

export const DelegationContext = createContext<ReturnType<
  typeof useDelegation
> | null>(null);
export function useChildNavigation() {
  return useContext(DelegationContext);
}

/** Only live work advances. A replay or a disconnected session cannot start a clock. */
export function useDuration(rows: Assignment[]) {
  const [now, setNow] = useState(Date.now);
  const ticking = rows.some(active);
  useEffect(() => {
    if (!ticking) return;
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [ticking]);
  const starts = rows.flatMap((row) =>
    row.startedMs === null ? [] : [row.startedMs],
  );
  const ends = rows.flatMap((row) =>
    row.endedMs === null ? [] : [row.endedMs],
  );
  if (!starts.length || (!ticking && !ends.length)) return null;
  return formatDuration(
    (ticking ? now : Math.max(...ends)) - Math.min(...starts),
  );
}

export function useChildBadges(rows: Assignment[], seen: Set<string>) {
  const [now, setNow] = useState(Date.now);
  const badges = rows
    .filter((row) => {
      if (row.waiting) return true;
      if (!row.current) return false;
      if (active(row)) return true;
      const reason = outcome(row);
      if (reason === "error") return !seen.has(row.id);
      return (
        (reason === "end_turn" || reason === "cancelled") &&
        row.endedMs !== null &&
        row.endedMs + 5000 > now
      );
    })
    .sort((a, b) => Number(waiting(b)) - Number(waiting(a)));
  const next = Math.min(
    ...badges.flatMap((row) =>
      !active(row) && outcome(row) !== "error" && row.endedMs !== null
        ? [row.endedMs + 5000]
        : [],
    ),
  );
  useEffect(() => {
    if (!Number.isFinite(next)) return;
    const timer = window.setTimeout(
      () => setNow(Date.now()),
      Math.max(0, next - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [next, now]);
  return badges;
}

export function useChildStop(
  session: AgentSessionKeyDto,
  row: Assignment,
  enabled: boolean,
) {
  const [request, setRequest] = useState<"requested" | "unconfirmed" | null>(
    null,
  );
  const sent = useRef(false);
  const stop = () => {
    if (!enabled || !row.canCancel || sent.current) return;
    sent.current = true;
    setRequest("requested");
    void cancelAgentChild(session, row).then(
      (accepted) => {
        if (!accepted) setRequest("unconfirmed");
      },
      () => setRequest("unconfirmed"),
    );
  };
  return {
    stop,
    cancellation: row.cancellation ?? (active(row) ? request : null),
  };
}
