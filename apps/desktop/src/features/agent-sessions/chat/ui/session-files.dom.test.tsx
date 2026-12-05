import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import type {
  AgentActivityItemDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { createTestDom } from "@/shared/testing/dom";
import type { Attachment } from "../model/attachments";

if (process.env.SVODE_SESSION_FILES_DOM !== "1") {
  test("session files carry their own admitted origin through chat UI", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_SESSION_FILES_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 45_000);
} else {
  const dom = await createTestDom();
  window.HTMLElement.prototype.scrollTo = () => {};
  const { mockNativeIpc, clearNativeMocks } =
    await import("@/platform/native/testing");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const { AttachmentOpenerContext } =
    await import("../hooks/use-attachment-opener");
  const { SessionExecutionContext } =
    await import("../../hooks/session-execution-context");
  const { SessionCwdContext } = await import("../hooks/use-path-base");
  const { ChatTimeline } = await import("./chat-timeline");
  const { PendingCard } = await import("./pending-card");
  const { registerRootSpace } = await import("@/features/space");
  const m = await import("@/paraglide/messages.js");
  registerRootSpace({ id: "A", path: "/artifact/A", name: "A" } as never);
  const b = 'svode-remote:["machine-b","project-b"]';
  const lease = "b-lease";
  const session = {
    agent: "codex",
    namespace: "acp" as const,
    sessionId:
      'svode-remote:["machine-b","project-b","runtime-session:participant-b","same-id"]',
    projectPath: b,
    lease,
  };
  const opened: Attachment[] = [];
  const commands: string[] = [];
  mockNativeIpc(
    (command) => {
      commands.push(command);
      if (command.startsWith("plugin:event|")) return 1;
      if (command === "agent_runtime_detail")
        return {
          outcome: "available",
          blocks: [
            { type: "text", text: "[Plan artifact](../outside/plan.pdf)" },
          ],
        };
      throw new Error("Unexpected file probe: " + command);
    },
    { shouldMockEvents: true },
  );

  const item = (id: string, kind: Record<string, unknown>, summary = "") =>
    ({
      id,
      turnId: "t",
      status: "completed",
      hasDetail: false,
      summary,
      ...kind,
    }) as AgentActivityItemDto;
  const scopedPath =
    'svode-remote:["machine-b","project-b","session-file","/collision/changed.pdf"]';
  const uri =
    'svode-remote:["machine-b","project-b","session-file","file:///collision/user.pdf"]';
  const ref = "svode-session-attachment:retained";
  const snapshot: AgentSessionSnapshotDto = {
    seq: 1,
    session,
    connection: "ready",
    turn: {
      turnId: "t",
      phase: "none",
      lastOutcome: "end_turn",
      status: {
        state: "idle",
        stopReason: "end_turn",
        source: "svode_runtime",
        confidence: "exact",
      },
    },
    pending: null,
    history: {
      source: "live",
      available: true,
      truncatedItems: null,
      truncatedTurns: null,
    },
    writer: "acp",
    settings: [],
    commands: [],
    usage: null,
    title: null,
    items: [
      item("u", {
        kind: "user_message",
        segments: [
          { type: "link", uri, name: "User PDF" },
          { type: "link", uri: ref, name: "Retained PNG" },
          { type: "text", text: "[@Replay](file:///collision/replay.pdf)" },
        ],
      }),
      item("edit", {
        kind: "tool_call",
        tool: "edit",
        media: [],
        mcpCalls: [],
        locations: [
          {
            path: scopedPath,
            sourceRef: scopedPath,
            change: "created",
            lines: null,
          },
        ],
      }),
      item(
        "a",
        {
          kind: "agent_message",
          media: [
            {
              id: "media",
              kind: "audio",
              name: "Recorded WAV",
              mimeType: "audio/wav",
              path: scopedPath,
              sourceRef: scopedPath,
              size: 20,
              hasData: false,
              offset: null,
            },
          ],
        },
        "[Relative PDF](../outside/report.pdf:42) and `/collision/a.pdf`\n\n![Host picture](../outside/image.png)\n\nMEDIA:/collision/movie.mp4",
      ),
      item("outcome", {
        kind: "turn_outcome",
        reason: "end_turn",
        durationMs: 20,
      }),
    ],
  };

  test("structured/replayed attachments, text, images, media and no-diff locations use B, never A or device paths", async () => {
    await dom.render(
      <ThemeProvider theme="light" setTheme={() => undefined}>
        <TooltipProvider>
          <SessionExecutionContext.Provider
            value={{
              address: { machineId: "machine-b", projectId: "project-b" },
              machineName: "Machine B",
              projectPath: b,
              participantId: "participant-b",
              lease,
              available: true,
            }}
          >
            <SessionCwdContext.Provider value={b}>
              <AttachmentOpenerContext.Provider
                value={(attachment) => opened.push(attachment)}
              >
                <ChatTimeline session={session} snapshot={snapshot} />
              </AttachmentOpenerContext.Provider>
            </SessionCwdContext.Provider>
          </SessionExecutionContext.Provider>
        </TooltipProvider>
      </ThemeProvider>,
    );
    async function click(label: string) {
      const button = [
        ...dom.document.querySelectorAll<HTMLButtonElement>("button"),
      ].find(
        (button) =>
          button.getAttribute("aria-label") === label ||
          button.textContent === label,
      );
      expect(button, label).toBeDefined();
      await act(async () => button!.click());
    }
    for (const name of [
      "User PDF",
      "Retained PNG",
      "Replay",
      "Relative PDF",
      "a.pdf",
      "Host picture",
      "movie.mp4",
      "Recorded WAV",
    ])
      await click(name);
    const changed = [
      ...dom.document.querySelectorAll<HTMLButtonElement>("button"),
    ].find((button) =>
      button.textContent?.includes(m.sessions_chat_changed_files({ count: 1 })),
    );
    expect(changed).toBeDefined();
    await act(async () => changed!.click());
    const location = [
      ...dom.document.querySelectorAll<HTMLButtonElement>("button"),
    ].find(
      (button) =>
        button.textContent?.includes("changed.pdf") && button !== changed,
    );
    expect(location).toBeDefined();
    await act(async () => location!.click());
    expect(opened).toHaveLength(9);
    for (const attachment of opened) {
      expect(attachment.sessionFile).toMatchObject({
        projectPath: b,
        lease,
        expectedParticipant: "participant-b",
        session: {
          agent: session.agent,
          namespace: session.namespace,
          sessionId: session.sessionId,
        },
      });
    }
    expect(opened[0].sessionFile?.reference).toEqual({
      kind: "activity",
      item: { itemId: "u", selector: { kind: "user_link", uri } },
    });
    expect(opened[1].sessionFile?.reference).toEqual({
      kind: "custody",
      reference: ref,
    });
    expect(opened[2].sessionFile?.reference).toEqual({
      kind: "activity",
      item: {
        itemId: "u",
        selector: { kind: "user_link", uri: "file:///collision/replay.pdf" },
      },
    });
    expect(opened[3].sessionFile?.reference).toEqual({
      kind: "activity",
      item: {
        itemId: "a",
        selector: {
          kind: "text",
          syntax: "link",
          literal: "../outside/report.pdf:42",
        },
      },
    });
    expect(opened.at(-1)?.sessionFile?.reference).toEqual({
      kind: "activity",
      item: {
        itemId: "edit",
        selector: { kind: "tool_location", path: scopedPath },
      },
    });
    // Pending permission plan text has a real tool item and detail, too.
    await dom.render(
      <ThemeProvider theme="light" setTheme={() => undefined}>
        <TooltipProvider>
          <SessionExecutionContext.Provider
            value={{
              address: { machineId: "machine-b", projectId: "project-b" },
              machineName: "Machine B",
              projectPath: b,
              participantId: "participant-b",
              lease,
              available: true,
            }}
          >
            <SessionCwdContext.Provider value={b}>
              <AttachmentOpenerContext.Provider
                value={(attachment) => opened.push(attachment)}
              >
                <PendingCard
                  session={session}
                  pending={{
                    id: "pending",
                    kind: "permission",
                    title: "Plan",
                    toolCallId: "plan",
                    options: [],
                    fields: [],
                    state: "pending",
                  }}
                  toolCall={item("plan", {
                    kind: "tool_call",
                    tool: "switch_mode",
                    hasDetail: true,
                    media: [],
                    locations: [],
                    mcpCalls: [],
                  })}
                  takeFocus={false}
                  cancelling={false}
                  error={null}
                  onAnswer={() => {}}
                  onStop={() => {}}
                />
              </AttachmentOpenerContext.Provider>
            </SessionCwdContext.Provider>
          </SessionExecutionContext.Provider>
        </TooltipProvider>
      </ThemeProvider>,
    );
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 30));
    });
    await click("Plan artifact");
    expect(opened.at(-1)?.sessionFile).toMatchObject({
      projectPath: b,
      lease,
      expectedParticipant: "participant-b",
      reference: {
        kind: "activity",
        item: {
          itemId: "plan",
          selector: {
            kind: "text",
            syntax: "link",
            literal: "../outside/plan.pdf",
          },
        },
      },
    });
    expect(
      commands.filter((command) =>
        /path_kind|path_exists|media_create_local_source|git_status|shell\|open/.test(
          command,
        ),
      ),
    ).toEqual([]);
    await dom.render(null);
    clearNativeMocks();
    await dom.dispose();
  });
}
