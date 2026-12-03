import { useSpace } from "@/features/space";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { resolveNewSessionTarget, type NewSessionSpaceRef } from "../model";
import { useAgentSessionScopes } from "./use-agent-session-scopes";

/** Where "New session" starts a session for the Space of the main area object. */
export function useNewSessionTarget(space: NewSessionSpaceRef | null) {
  const path = useSpace((state) => state.activeRootPath);
  const spacesStatus = useSpace((state) => state.spacesStatus);
  return resolveNewSessionTarget(
    useAgentSessionScopes(),
    space,
    isRemoteCopyKey(path)
      ? spacesStatus
      : path === null &&
          (isRemoteCopyKey(space?.spacePath) || isRemoteCopyKey(space?.spaceId))
        ? "pending"
        : "ready",
  );
}
