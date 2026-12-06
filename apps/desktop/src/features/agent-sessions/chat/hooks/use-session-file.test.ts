import { expect, test } from "bun:test";
import { attachmentOf, draftParts, draftValue } from "../model/attachments";
import { attachmentSendParts } from "./chat-attachment-send";
import {
  observedAttachment,
  observedPathLike,
  requiresSessionSource,
  showsHostMediaTile,
  sessionExecutionCurrent,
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


test("linked local native-open presentation evidence never becomes wire authority", () => {
  const origin: SessionFileOrigin = {
    ...local,
    remote: true,
    hostOwned: true,
    hostNativeOpen: true,
    intent: {...local.intent, lease:"exact-lease",expectedParticipant:"same-device-owner"},
  };
  const badge=observedAttachment(origin,"m",{kind:"text",syntax:"link",literal:"/project/Report.pdf"},"/project/Report.pdf","Report.pdf");
  expect(badge.hostNativeOpen).toBe(true);
  expect(badge.sessionFile).toMatchObject({lease:"exact-lease",expectedParticipant:"same-device-owner",projectPath:"/project"});
  expect(badge.sessionFile).not.toHaveProperty("hostNativeOpen");
  expect(requiresSessionSource(origin,badge.path)).toBe(true);
  expect(showsHostMediaTile(origin,badge.path)).toBe(false);
});

test("linked media display and native actions share the same captured source guard", () => {
  const linked={address:{machineId:"local",projectId:"project"},machineName:"Local",available:true,projectPath:"/linked",lease:"lease-a",participantId:"owner-a"};
  const session={...local.intent.session,lease:"lease-a",projectPath:"/linked"};
  const intent={...local.intent,projectPath:"/linked",lease:"lease-a",expectedParticipant:"owner-a",reference:{kind:"custody" as const,reference:"key"}};
  expect(sessionExecutionCurrent(linked,session)).toBe(true);
  expect(sessionExecutionCurrent(linked,null,intent)).toBe(true);
  expect(sessionExecutionCurrent(linked,{...session,lease:"stale"})).toBe(false);
  expect(sessionExecutionCurrent(linked,session,{...intent,expectedParticipant:"old-owner"})).toBe(false);
  expect(sessionExecutionCurrent({...linked,available:false},session,intent)).toBe(false);
  expect(sessionExecutionCurrent({...linked,lease:"lease-b"},session,intent)).toBe(false);
});
