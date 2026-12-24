import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useAgentSessionCatalog } from "../../hooks/use-agent-session-catalog";
import {
  agentRuntimeErrorCode,
  forkAgentSession,
  openSessionInChat,
  type AgentForkOutcomeDto,
  type AgentSessionKeyDto,
  type AgentSessionSnapshotDto,
} from "../api/chat";
import { forkAttachment } from "../api/attachments";
import {
  readComposerDraft,
  sessionDraftKey,
  writeComposerDraft,
} from "../model/composer";
import { forkReady, prepareFork, type ForkMessage } from "../model/fork";
import { useSessionFileOrigin } from "./use-session-file";

export const ForkNavigationContext = createContext<
  ((id: string) => void) | undefined
>(undefined);

type ForkState = { itemId: string } & (
  | { outcome: "pending" }
  | Exclude<AgentForkOutcomeDto, { outcome: "opened" }>
);

async function retryLoad(
  project: string,
  sessionId: string,
  lease?: string,
): Promise<AgentForkOutcomeDto> {
  try {
    const result = await openSessionInChat(
      project,
      sessionId,
      "send",
      [],
      lease,
    );
    if (result.outcome === "opened")
      return { outcome: "opened", sessionId, session: result.session };
  } catch (error) {
    if (agentRuntimeErrorCode(error) === "fork_history_mismatch")
      return { outcome: "history_mismatch", sessionId };
  }
  return { outcome: "load_failed", sessionId };
}

export function useSessionFork(
  session: AgentSessionKeyDto,
  snapshot: AgentSessionSnapshotDto | null,
  idle: boolean,
  epoch = 0,
) {
  const navigate = useContext(ForkNavigationContext);
  const load = useAgentSessionCatalog((state) => state.load);
  const origin = useSessionFileOrigin(session);
  const project = origin?.intent.projectPath;
  const localProject = project && !origin.remote ? project : null;
  const [state, setState] = useState<ForkState | null>(null);
  const identity = JSON.stringify([
    project,
    session.agent,
    session.namespace,
    session.sessionId,
    session.lease,
    origin?.openingEpoch,
    epoch,
  ]);
  const [shown, setShown] = useState(identity);
  if (shown !== identity) {
    setShown(identity);
    setState(null);
  }
  const opening = useRef<{ busy: boolean } | null>(null);
  useLayoutEffect(() => {
    opening.current = { busy: false };
    return () => {
      opening.current = null;
    };
  }, [identity]);

  if (!project || !navigate) return null;
  const enabled = idle && forkReady(snapshot);
  async function run(item: ForkMessage, text: string, retryId?: string) {
    const owner = opening.current;
    if (
      !owner ||
      owner.busy ||
      !project ||
      !navigate ||
      (!retryId && (!enabled || !item.forkAvailable))
    )
      return;
    const opener = document.activeElement;
    owner.busy = true;
    setState({ itemId: item.id, outcome: "pending" });
    try {
      let result: AgentForkOutcomeDto;
      if (retryId) {
        result = await retryLoad(project, retryId, session.lease);
      } else {
        const parts = await prepareFork(
          item,
          text,
          localProject,
          forkAttachment,
        );
        if (owner !== opening.current) return;
        if (!parts || !snapshot?.forkEpoch) {
          setState(null);
          return;
        }
        result = await forkAgentSession(
          project,
          session,
          item.id,
          snapshot.seq,
          snapshot.forkEpoch,
        );
        // A known id owns the ordinary window draft, even if opening it needs
        // a retry or the source surface is gone. Opening never seeds it again.
        if (
          parts.length &&
          (result.outcome === "opened" || result.outcome === "load_failed")
        ) {
          const key = sessionDraftKey(result.sessionId);
          if (!readComposerDraft(key)) writeComposerDraft(key, { parts });
        }
      }
      if (owner !== opening.current) return;
      if (result.outcome === "opened") {
        setState(null);
        if (
          document.activeElement === opener ||
          document.activeElement === document.body
        )
          navigate(result.sessionId);
      } else setState({ itemId: item.id, ...result });
    } catch {
      if (owner === opening.current)
        setState({ itemId: item.id, outcome: "refused" });
    } finally {
      owner.busy = false;
    }
  }
  return {
    enabled,
    localProject,
    state,
    run,
    refresh: () => load({ force: true }),
  };
}

export const SessionForkContext =
  createContext<ReturnType<typeof useSessionFork>>(null);

export function useMessageFork(
  item: ForkMessage,
  text: string,
  complete: boolean,
) {
  const fork = useContext(SessionForkContext);
  const selected = fork?.state?.itemId === item.id ? fork.state : null;
  const eligible = Boolean(fork?.enabled && complete && item.forkAvailable);
  const project = fork?.localProject ?? null;
  const check =
    eligible &&
    selected?.outcome !== "pending" &&
    item.kind === "user_message" &&
    (item.segments.length > 0 || text.includes("[@"));
  const [checked, setChecked] = useState<{
    item: ForkMessage;
    text: string;
    project: string | null;
    usable: boolean;
  } | null>(null);
  useEffect(() => {
    if (!check) return;
    let active = true;
    void prepareFork(item, text, project, forkAttachment).then((parts) => {
      if (active) setChecked({ item, text, project, usable: parts !== null });
    });
    return () => {
      active = false;
    };
  }, [item, text, project, check]);

  const usable = check
    ? checked?.item === item &&
      checked.text === text &&
      checked.project === project &&
      checked.usable
    : item.kind === "agent_message" || Boolean(text.trim());
  if (!fork || (!selected && !(eligible && usable))) return null;
  return {
    selected,
    show: eligible && usable,
    busy: fork.state?.outcome === "pending",
    run: () =>
      fork.run(
        item,
        text,
        selected?.outcome === "load_failed" ? selected.sessionId : undefined,
      ),
    refresh: fork.refresh,
  };
}
