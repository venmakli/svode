import { useEffect, useRef, useState } from "react";
import { PortalContext } from "@ariakit/react";
import { SquarePen } from "lucide-react";
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet";
import { usePeekStackEntry } from "@/shared/hooks/use-peek-stack-entry";
import { Skeleton } from "@/components/ui/skeleton";
import { PeekIdentity, PeekTopBar } from "@/shared/ui/peek-top-bar";
import { ChangesControl } from "@/features/changes";
import { OpenWithControl } from "@/features/external-open";
import type { RoutineLaunchLink } from "@/features/routines/catalog";
import type {
  AgentSession,
  AgentSessionTarget,
  NewSessionDraftTarget,
} from "../model";
import { keepLayerOpenOnEscape } from "@/shared/lib/escape-key";
import {
  AGENT_SESSION_CONTENT_ATTRIBUTE,
  agentSessionContentKey,
  isInsideAgentSessionContent,
} from "../lib/session-content";
import type { ComposerFocusRequest } from "../chat/hooks/use-composer-focus";
import { ComposerActiveContext } from "../chat/hooks/use-composer-dictation";
import { NewSessionDraft } from "../chat/ui/new-session-draft";
import type { StartedSession } from "../chat/hooks/use-new-session-draft";
import { useAgentSessionChangesTarget } from "../hooks/use-agent-session-space";
import { AgentSessionContent } from "./session-view";
import * as m from "@/paraglide/messages.js";

interface AgentSessionPeekProps {
  composerFocus?: ComposerFocusRequest | null;
  onForked?: (id: string) => void;
  target: AgentSessionTarget | null;
  /**
   * Tells one opening of a session from the next. While it stays, a new
   * target is the peek following its terminal to the session the agent went
   * on to, shown in place (DF-163 R4).
   */
  openingKey?: number;
  /** A new session draft shown instead of a session. */
  draft?: NewSessionDraftTarget | null;
  /** The draft's first send created this session; the peek now shows it. */
  onDraftStarted?: (started: StartedSession) => void;
  onOpenAgentSettings?: () => void;
  /** Focus goes to the terminal instead of the peek chrome. */
  focusTerminal?: boolean;
  onOpenChange: (open: boolean) => void;
  /** Opens the session in the main area; resolves false when a guard kept the stack. */
  onExpand: (
    target: AgentSessionTarget,
    session: AgentSession | null,
  ) => Promise<boolean>;
  onOpenRoutine(routine: RoutineLaunchLink): void;
}

/** Session in the Page Peek pattern: a wide temporary panel over the context. */
export function AgentSessionPeek({
  composerFocus,
  onForked,
  target,
  openingKey,
  draft = null,
  onDraftStarted,
  onOpenAgentSettings,
  focusTerminal = false,
  onOpenChange,
  onExpand,
  onOpenRoutine,
}: AgentSessionPeekProps) {
  // Keep the last content while the sheet animates out.
  const current = target ?? draft;
  const [shown, setShown] = useState(current);
  if (current && current !== shown) setShown(current);
  const shownTarget = shown && "sessionId" in shown ? shown : null;
  const shownDraft = shown && "draftId" in shown ? shown : null;
  const open = Boolean(current);
  const expandingRef = useRef(false);
  const [expanding, setExpanding] = useState(false);
  // The composer's `@` and `/` searches render inside the sheet, whose
  // scroll lock otherwise swallows the wheel outside it.
  const [content, setContent] = useState<HTMLElement | null>(null);
  usePeekStackEntry(open, () => onOpenChange(false));
  useEffect(() => {
    if (target) expandingRef.current = false;
  }, [target]);

  const expand = async (session: AgentSession | null) => {
    if (!shownTarget || expandingRef.current) return;
    expandingRef.current = true;
    setExpanding(true);
    try {
      if (!(await onExpand(shownTarget, session))) expandingRef.current = false;
    } finally {
      setExpanding(false);
    }
  };

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent
        ref={setContent}
        side="right"
        showCloseButton={false}
        overlayClassName="bg-black/25 backdrop-blur-none supports-backdrop-filter:backdrop-blur-none"
        className="gap-0 p-0 pt-2 pb-6 data-[side=right]:sm:max-w-none"
        style={{ width: "min(1120px, max(720px, 66vw), 94vw)" }}
        onEscapeKeyDown={(event) => {
          // Esc inside the session belongs to the agent, e.g. to interrupt a turn.
          if (isInsideAgentSessionContent(event.target))
            keepLayerOpenOnEscape(event);
        }}
        onOpenAutoFocus={(event) => {
          // The terminal takes focus itself once it is attached.
          if (focusTerminal) event.preventDefault();
        }}
        onCloseAutoFocus={(event) => {
          // Expanding hands focus to the main area instead of the opener.
          if (expandingRef.current) event.preventDefault();
        }}
      >
        <SheetTitle className="sr-only">{m.sessions_peek_title()}</SheetTitle>
        <PortalContext.Provider value={content}>
          {shownDraft && (
            <div
              {...{ [AGENT_SESSION_CONTENT_ATTRIBUTE]: "" }}
              className="flex h-full min-h-0 flex-col"
            >
              <NewSessionDraft
                key={shownDraft.draftId}
                spacePath={shownDraft.spacePath}
                onStarted={(started) => onDraftStarted?.(started)}
                onOpenAgentSettings={() => onOpenAgentSettings?.()}
                renderHeader={() => (
                  <PeekTopBar
                    identity={
                      <PeekIdentity
                        icon={<SquarePen />}
                        name={m.sessions_new_title()}
                      />
                    }
                    onClose={() => onOpenChange(false)}
                  />
                )}
              />
            </div>
          )}
          {shownTarget && (
            <ComposerActiveContext.Provider value={open}>
              <AgentSessionContent
                onForked={onForked}
                composerFocus={composerFocus}
                key={agentSessionContentKey(shownTarget, openingKey)}
                target={shownTarget}
                open={open}
                focusTerminal={focusTerminal}
                onOpenRoutine={onOpenRoutine}
                onOpenAgentSettings={onOpenAgentSettings}
                renderChrome={({ view, identity, status, menu, openWith }) => (
                  <PeekTopBar
                    identity={
                      identity ? (
                        <PeekIdentity
                          icon={identity.icon}
                          name={identity.title}
                        />
                      ) : (
                        <Skeleton className="mx-1 h-4 w-40" />
                      )
                    }
                    info={status}
                    menu={menu}
                    changes={<SessionSpaceChanges session={view.session} />}
                    openWith={
                      openWith ? <OpenWithControl groups={[openWith]} /> : null
                    }
                    onExpand={() => void expand(view.session)}
                    expandDisabled={expanding}
                    onClose={() => onOpenChange(false)}
                  />
                )}
              />
            </ComposerActiveContext.Provider>
          )}
        </PortalContext.Provider>
      </SheetContent>
    </Sheet>
  );
}

/** The "Changes" of the session's Space. */
function SessionSpaceChanges({ session }: { session: AgentSession | null }) {
  const target = useAgentSessionChangesTarget(session);
  return target ? <ChangesControl origin="peek" target={target} /> : null;
}
