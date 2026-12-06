import { useCallback } from "react";

import {
  useCollectionItemPeek,
  type CollectionItemPeekScreen,
} from "@/features/collection/app-shell";
import type { CollectionPropertyDefinition } from "@/features/properties";

import {
  agentContextPeekIdentity,
  findAgentContextDetailItem,
  type AgentContextPeekTarget,
} from "../model/detail-items";
import type { AgentContextItem, AgentContextSnapshot } from "../model/types";
import { createAgentContextItemScreen } from "../ui/item-detail";
import { createSkillFileScreen } from "../ui/skill-file-detail";

/**
 * The peek of the "Context": an item, a plugin's component or a skill's file
 * opened in it. It shows the item of each new snapshot and closes once the
 * item, or the skill of the file, is gone.
 */
export function useAgentContextPeek({
  instanceKey,
  projectPath,
  spacePath,
  spaceId,
  onOpenProviders,
  properties,
  snapshot,
}: {
  instanceKey: string;
  projectPath: string;
  spacePath: string;
  spaceId: string | null;
  onOpenProviders?: () => void;
  properties: readonly CollectionPropertyDefinition<AgentContextItem>[];
  /** Null while the "Context" is not read. */
  snapshot: AgentContextSnapshot | null;
}) {
  const peek = useCollectionItemPeek(agentContextPeekIdentity);
  const items = snapshot?.items ?? null;
  const find = useCallback(
    (target: AgentContextPeekTarget) =>
      items
        ? findAgentContextDetailItem(
            items,
            instanceKey,
            target.kind === "item" ? target : target.skill,
          )
        : null,
    [instanceKey, items],
  );
  const render = useCallback(
    (
      item: AgentContextItem,
      target: AgentContextPeekTarget,
    ): CollectionItemPeekScreen =>
      target.kind === "file"
        ? createSkillFileScreen({
            file: target.file,
            projectPath,
            spacePath,
            spaceId,
            item,
            generation: snapshot?.generation ?? -1,
            onClose: () => void peek.close(),
          })
        : createAgentContextItemScreen(item, properties, {
            onOpenProviders,
            peek,
            selection: target,
            projectPath,
            spacePath,
            generation: snapshot?.generation ?? -1,
          }),
    [
      onOpenProviders,
      peek,
      properties,
      projectPath,
      spacePath,
      spaceId,
      snapshot?.generation,
    ],
  );
  return { find, peek, render };
}
