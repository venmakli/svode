import { createContext, useContext, useEffect, useMemo, useState } from "react";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useSessionExecution } from "../../hooks/session-execution-context";
import { homeFolder } from "../api/attachments";
import type { PathBase } from "../model/text-paths";

/** The working directory of the session the chat shows. */
export const SessionCwdContext = createContext<string | null>(null);

/** What paths in the session's text resolve against: its cwd and `~`. */
export function usePathBase(): PathBase {
  const cwd = useContext(SessionCwdContext);
  const execution = useSessionExecution();
  const remote = isRemoteCopyKey(cwd) || Boolean(execution);
  const [home, setHome] = useState<string | null>(null);
  useEffect(() => {
    if (remote) return;
    let cancelled = false;
    void homeFolder().then((folder) => {
      if (!cancelled) setHome(folder);
    });
    return () => {
      cancelled = true;
    };
  }, [remote]);
  return useMemo(() => ({ cwd, home: remote ? null : home, remote }), [cwd, home, remote]);
}
