import { expect, test } from "bun:test";
import { queueParts, editedMessage } from "./queue";
import { draftParts, draftValue } from "./attachments";
import type { QueueRow } from "@/platform/agent-runtime/agent-queue";

test("the row editor preserves ordered upload slots and links without turning a slot into a device path", () => {
  const row: QueueRow = {
    id: "B",
    version: 2,
    sending: false,
    editing: true,
    uncertain: false,
    message: {
      mark: "agent_commits",
      attempt: "upload",
      parts: [
        { type: "device", slot: 0, name: "notes.txt" },
        { type: "text", text: " and " },
        { type: "file", path: "/project/plan.md", name: "plan.md" },
        { type: "device", slot: 1, name: "check.txt" },
      ],
    },
  };
  const parts = draftParts(draftValue(queueParts(row)));
  expect(editedMessage(parts, row.message)).toEqual(row.message);
  expect(() => editedMessage(parts.slice(1), row.message)).toThrow();
  expect(editedMessage(parts.slice(1, -1), row.message)).toEqual({
    mark: "agent_commits",
    parts: row.message.parts.slice(1, -1),
  });
});
