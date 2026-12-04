import { createContext, useContext } from "react";
import type { LinkedSessionSourceView } from "../api";

/** Execution source follows the session/draft, not artifact selection. */
export const SessionExecutionContext = createContext<
  LinkedSessionSourceView | undefined
>(undefined);
export function useSessionExecution() {
  return useContext(SessionExecutionContext);
}
