import { expect, test } from "bun:test";
import { attachmentOf, draftParts, draftValue } from "../model/attachments";
import { attachmentSendParts } from "./chat-attachment-send";
import {
  observedAttachment,
  observedPathLike,
  requiresSessionSource,
  showsHostMediaTile,
  type SessionFileOrigin,
} from "./use-session-file";

const local: SessionFileOrigin = {
  intent: {
    projectPath: "/project",
    session: { agent: "fixture", namespace: "acp", sessionId: "same-id" },
  },
  openingEpoch: 9,
  remote: false,
};

test("personal local session ordinary outside files require a proof; existing project and device paths do not silently retarget", () => {
  expect(requiresSessionSource(local, "/outside/Report.pdf")).toBe(true);
  expect(requiresSessionSource(local, "/outside/Track.wav")).toBe(true);
  expect(requiresSessionSource(local, "/outside/View.html")).toBe(true);
  expect(requiresSessionSource(local, "/project/Report.pdf")).toBe(false);
  expect(requiresSessionSource(local, "/outside/folder/")).toBe(false);
  expect(requiresSessionSource(local, "/outside/notes.txt")).toBe(false);
  expect(requiresSessionSource(local, "/outside/legacy.doc")).toBe(false);
  const prepared = { ...local, hostOwned: true };
  expect(requiresSessionSource(prepared, "/outside/legacy.doc")).toBe(true);
  expect(requiresSessionSource(prepared, "/outside/folder/")).toBe(true);
  expect(requiresSessionSource(prepared, "/project/Report.pdf")).toBe(false);
  expect(
    requiresSessionSource({ ...local, remote: true }, "/project/Report.pdf"),
  ).toBe(true);
  expect(requiresSessionSource(null, "/outside/device.png")).toBe(false);
  expect(observedPathLike("Report.pdf:42")).toBe(true);
});

test("an observed history reference is not a device or host composer input", () => {
  const attachment = observedAttachment(
    local,
    "message",
    { kind: "text", syntax: "link", literal: "/outside/Report.pdf" },
    "/outside/Report.pdf",
    "Report.pdf",
  );
  expect(attachment.sessionFile?.projectPath).toBe("/project");
  expect(attachment.openingEpoch).toBe(9);
  expect(() =>
    attachmentSendParts([{ type: "attachment", attachment }], "/project"),
  ).toThrow();
  const replayedDraft = draftParts(
    draftValue([{ type: "attachment", attachment }]),
  );
  expect(() => attachmentSendParts(replayedDraft, "/project")).toThrow();
  expect(
    attachmentSendParts(
      [
        {
          type: "attachment",
          attachment: attachmentOf(
            "/outside/Report.pdf",
            "Report.pdf",
            "device",
          ),
        },
      ],
      "/project",
    ),
  ).toBeNull();
});

test("prepared local source keeps project media tiles but requires exact host proof", () => {
  const prepared = { ...local, hostOwned: true };
  // Preserve local artifact navigation and its HTML-to-App rule. The
  // inline media tile itself has a distinct guarded stream.
  expect(requiresSessionSource(prepared, "/project/Report.pdf")).toBe(false);
  expect(requiresSessionSource(prepared, "/project/Clip.mp4")).toBe(false);
  expect(requiresSessionSource(prepared, "/project/Preview.html")).toBe(false);
  expect(requiresSessionSource(prepared, "/outside/Track.wav")).toBe(true);
  expect(requiresSessionSource(prepared, "/project/Page.md")).toBe(false);
  expect(showsHostMediaTile(prepared, "/project/Clip.mp4")).toBe(true);
  expect(showsHostMediaTile(prepared, "/outside/Clip.mp4")).toBe(false);
  expect(
    showsHostMediaTile({ ...prepared, remote: true }, "/project/Clip.mp4"),
  ).toBe(false);
  expect(showsHostMediaTile(local, "/project/Clip.mp4")).toBe(false);
});
