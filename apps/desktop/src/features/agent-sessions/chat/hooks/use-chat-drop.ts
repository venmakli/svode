import {
  createContext,
  useCallback,
  useContext,
  useLayoutEffect,
  useRef,
  type RefObject,
} from "react";
import { useSessionExecution } from "../../hooks/session-execution-context";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { toast } from "sonner";
import {
  useResourceDropTarget,
  type DroppedResources,
} from "@/features/space/resource-drag";
import type { LogicalPoint } from "@/platform/native/file-drop";
import {
  droppedPathAttachments,
  droppedResourceAttachment,
} from "../api/attachments";
import type { Attachment } from "../model/attachments";
import * as m from "@/paraglide/messages.js";

/** The composer field of a session surface, as a drop on the surface reaches it. */
export interface ComposerDropReceiver {
  /**
   * Inserts badges at `point` over the field, else at its caret, or at the
   * end of the draft when it did not have focus; the field takes focus.
   */
  insert(attachments: Attachment[], point: LogicalPoint): void;
}

const ComposerDropContext =
  createContext<RefObject<ComposerDropReceiver | null> | null>(null);

export const ComposerDropProvider = ComposerDropContext.Provider;

/** The composer field takes the drops of the surface around it while mounted. */
export function useComposerDropReceiver(receiver: ComposerDropReceiver | null) {
  const receiverRef = useContext(ComposerDropContext);
  useLayoutEffect(() => {
    if (!receiverRef || !receiver) return;
    receiverRef.current = receiver;
    return () => {
      if (receiverRef.current === receiver) receiverRef.current = null;
    };
  }, [receiver, receiverRef]);
}

/**
 * Drops on a session surface (Stage 10 `08` R5): files and folders of the
 * OS and sidebar resources become badges of the draft. A known refusal
 * leaves the draft as it is; so does a dropped object that is not there,
 * named in a refusal line as a paste names it.
 */
export function useChatDrop(refusal: string | null) {
  const execution = useSessionExecution();
  const executionProject = execution
    ? (execution.projectPath ?? null)
    : undefined;
  const selectedExecution=Boolean(execution);
  const selectedRemote = execution
    ? isRemoteCopyKey(executionProject)
    : undefined;
  const containerRef = useRef<HTMLDivElement | null>(null);
  const receiverRef = useRef<ComposerDropReceiver | null>(null);
  const origin = useRef<object | null>(null);
  useLayoutEffect(() => {
    const token = {};
    origin.current = token;
    return () => {
      if (origin.current === token) origin.current = null;
    };
  }, [
    executionProject,
    selectedRemote,
    execution?.lease,
    execution?.targetAdmission,
  ]);
  const onDrop = useCallback(
    async (dropped: DroppedResources, point: LogicalPoint) => {
      const receiver = receiverRef.current;
      const captured = origin.current;
      if (!receiver || !captured) return;
      const result =
        dropped.kind === "paths"
          ? await droppedPathAttachments(dropped.paths, selectedRemote)
          : await droppedResourceAttachment(dropped.resource,executionProject,selectedExecution);
      if (origin.current !== captured || receiverRef.current !== receiver)
        return;
      if (!result.ok) {
        toast.error(
          result.folders
            ? m.sessions_chat_device_folder_refused()
            : m.sessions_chat_drop_unavailable({
                name: result.unavailable.join(", "),
              }),
        );
        return;
      }
      if (receiverRef.current !== receiver) return;
      receiver.insert(result.attachments, point);
    },
    [executionProject,selectedRemote,selectedExecution],
  );
  const { overlay, handlers } = useResourceDropTarget({
    containerRef,
    enabled: true,
    refusal,
    onDrop,
  });
  return { containerRef, receiverRef, overlay, handlers };
}
