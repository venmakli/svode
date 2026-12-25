import { useLayoutEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { createSessionActivity, EMPTY_ACTIVITY } from "../api/session-activity";
import type { AgentSessionKeyDto } from "../api/chat";

const empty = () => EMPTY_ACTIVITY;
const noopSubscribe = () => () => undefined;

/**
 * Live activity of a session: a snapshot, then its deltas. A gap in
 * delivery or an explicit reopen starts again from a runtime snapshot.
 */
export function useSessionActivity(
  session: AgentSessionKeyDto | null,
  epoch = 0,
) {
  const agent = session?.agent;
  const namespace = session?.namespace;
  const sessionId = session?.sessionId;
  const assignment = session?.assignment ?? null;
  const lease = session?.lease;
  const projectPath = session?.projectPath;
  const activity = useMemo(
    () =>
      agent && namespace && sessionId
        ? createSessionActivity(
            { agent, namespace, sessionId, lease, projectPath },
            assignment,
          )
        : null,
    [agent, namespace, sessionId, lease, projectPath, assignment],
  );
  const state = useSyncExternalStore(
    activity?.subscribe ?? noopSubscribe,
    activity?.getSnapshot ?? empty,
  );
  const followed = useRef({ activity, epoch });
  useLayoutEffect(() => {
    if (
      followed.current.activity === activity &&
      followed.current.epoch !== epoch
    ) {
      activity?.refresh();
    }
    followed.current = { activity, epoch };
  }, [activity, epoch]);
  return { ...state, activity };
}
