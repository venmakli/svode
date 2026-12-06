import {
  getRootOpeningEpoch,
  getSpaceSnapshot,
  hasPendingRootEntry,
  useSpace,
} from "@/features/space";
import {
  getActiveCopySession,
  isHostOwnedProject,
} from "@/platform/runtime/copy-address";
import { useSessionExecution } from "../../hooks/session-execution-context";
import { openInSystem } from "../api/attachments";
import { attachmentOf, folderAttachment } from "../model/attachments";
import { useOpenAttachment } from "./use-attachment-opener";
import { useLocalPathKind } from "./use-attachment-preview";
import { useSessionFileObservation } from "./use-session-file";

/** An observed project path is not a device-selected path. The existing
 * attachment opener locates the registered owner and proves it before an
 * OS handoff. Keep the legacy local folder intent only for that original
 * opening, never after switching or reattaching a copy. */
export function useLocalReference(path: string) {
  const projectPath = useSpace((state) => state.activeRootPath);
  const openingEpoch = getRootOpeningEpoch();
  const copySession = getActiveCopySession();
  const hostOwned = isHostOwnedProject(projectPath);
  const origin = useSessionFileObservation()?.origin;
  const linked = useSessionExecution();
  const openAttachment = useOpenAttachment();
  const current = () =>
    !linked &&
    !origin?.remote &&
    (!origin ||
      (origin.intent.projectPath === projectPath &&
        origin.openingEpoch === openingEpoch &&
        Boolean(origin.hostOwned) === hostOwned)) &&
    !hasPendingRootEntry() &&
    getSpaceSnapshot().activeRootPath === projectPath &&
    getRootOpeningEpoch() === openingEpoch &&
    getActiveCopySession() === copySession &&
    isHostOwnedProject(projectPath) === hostOwned;
  const kind = useLocalPathKind(current() ? path : null);
  const attachment = (kind === "directory" ? folderAttachment : attachmentOf)(
    path,
    undefined,
    hostOwned ? "host" : undefined,
    hostOwned ? (projectPath ?? undefined) : undefined,
  );
  if (hostOwned) attachment.openingEpoch = openingEpoch;
  const open =
    kind === "directory" || kind === "file"
      ? () => {
          if (!current()) return;
          if (kind === "directory" && !hostOwned) void openInSystem(path);
          else openAttachment?.(attachment);
        }
      : null;
  return { kind, attachment, open };
}
