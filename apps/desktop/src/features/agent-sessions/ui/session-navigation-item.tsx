import { BotMessageSquare, Server } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { useAgentAdapterDictionary } from "@/features/agent-adapters";
import {
  NavigationSidebarItem,
  type NavigationItem,
  type NavigationKey,
} from "@/features/navigation";
import { useAgentSessionCatalog, useAgentSessionSpace } from "../hooks";
import { sessionTimeLabel } from "../lib";
import {
  agentSessionForNavigationKey,
  agentSessionHasId,
  agentSessionHasLaunchId,
  type AgentSession,
  type AgentSessionTarget,
} from "../model";
import {
  SessionStatusMarker,
  statusMarkerLabel,
  statusTooltipDetail,
} from "./session-status";

interface AgentSessionNavigationItemProps {
  navigationKey: NavigationKey;
  /** Last known title, shown while the catalog does not list the session. */
  fallbackTitle: string;
  /** The session shown as the main area object. */
  mainTarget: AgentSessionTarget | null;
  onOpen: (session: AgentSession) => void;
  /** The object of the row's Pin, Unpin or Keep in Now button. */
  stepItem: NavigationItem | null;
  /** An active or temporary session is kept in Now before pinned. */
  keepable?: boolean;
  onClose?: () => void;
  /** Closing removes the row of a working session, which keeps working. */
  closeKeepsWorking?: boolean;
  temporary?: boolean;
  onKeep?: () => void;
  /** A pinned session in a list that mixes it with others. */
  pinned?: boolean;
  /**
   * A session of another project than the open one: it is resolved against
   * that project's list and its Space named by `spaceName`.
   */
  project?: {
    sessions: readonly AgentSession[];
    spaceName: (session: AgentSession) => string | null;
    retry?: () => void;
  };
}

/**
 * A session row of a sidebar navigation section: the session sign with its
 * status marker, and in the tooltip the time of its status, as the session
 * header shows it, and its agent and Space. A session the catalog does not
 * list is unavailable.
 */
export function AgentSessionNavigationItem({
  navigationKey,
  fallbackTitle,
  mainTarget,
  onOpen,
  stepItem,
  keepable,
  onClose,
  closeKeepsWorking,
  temporary,
  onKeep,
  pinned,
  project,
}: AgentSessionNavigationItemProps) {
  const refresh = useAgentSessionCatalog((state) => state.load);
  const catalogSession = useAgentSessionCatalog((state) =>
    project
      ? null
      : agentSessionForNavigationKey(navigationKey, state.sessions),
  );
  const session = project
    ? agentSessionForNavigationKey(navigationKey, project.sessions)
    : catalogSession;
  const catalogSpace = useAgentSessionSpace(project ? null : session);
  const spaceName =
    project && session ? project.spaceName(session) : catalogSpace?.name;
  const agents = useAgentAdapterDictionary();
  const unavailable = Boolean(
    session?.sourceUnavailable ||
    (session?.linked && !session.linked.available),
  );
  const active = Boolean(
    session &&
    mainTarget &&
    (agentSessionHasId(session, mainTarget.sessionId) ||
      (mainTarget.launchId !== null &&
        agentSessionHasLaunchId(session, mainTarget.launchId))),
  );

  return (
    <NavigationSidebarItem
      title={session?.title ?? fallbackTitle}
      icon={<BotMessageSquare className="size-4" />}
      status={
        session
          ? {
              marker: <SessionStatusMarker session={session} />,
              label: statusMarkerLabel(session),
              tooltipSuffix: () => sessionTimeLabel(session),
            }
          : undefined
      }
      trailing={
        session?.linked ? (
          <Server
            className="!size-3 shrink-0 text-muted-foreground"
            aria-label={m.sessions_source_name({
              machine: session.linked.machineName,
            })}
          />
        ) : undefined
      }
      tooltip={
        session && (
          <>
            <span>{statusTooltipDetail(session)}</span>
            {session.linked && (
              <span>
                {m.sessions_source_name({
                  machine: session.linked.machineName,
                })}
              </span>
            )}
            {unavailable && (
              <span>
                {m.sessions_source_unavailable({
                  time: (session.sourceConfirmedAt ?? session.linked?.confirmedAt)
                    ? new Date((session.sourceConfirmedAt ?? session.linked?.confirmedAt)!).toLocaleString()
                    : "—",
                })}{" "}
                · {m.sessions_source_retry()}
              </span>
            )}
            <span>
              {agents.label(session.source)}
              {spaceName ? ` · ${spaceName}` : ""}
            </span>
          </>
        )
      }
      active={active}
      unavailable={!session || unavailable}
      onRetry={
        unavailable
          ? (project?.retry ?? (() => void refresh({ force: true, activateLinked: true })))
          : undefined
      }
      onOpen={() => {
        if (session) onOpen(session);
      }}
      stepItem={stepItem}
      keepable={keepable}
      onClose={onClose}
      closeHint={
        closeKeepsWorking ? m.navigation_close_keeps_working() : undefined
      }
      temporary={temporary}
      onKeep={onKeep}
      pinned={pinned}
    />
  );
}
