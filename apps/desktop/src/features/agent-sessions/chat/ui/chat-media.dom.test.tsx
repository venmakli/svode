import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import type { Root } from "react-dom/client";
import type {
  AgentActivityItemDto,
  AgentMediaSegmentDto,
  AgentSessionKeyDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import type { HeldMedia } from "@/features/media/app-shell";
import { JSDOM } from "jsdom";

if (process.env.SVODE_CHAT_MEDIA_DOM !== "1") {
  test("chat media DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CHAT_MEDIA_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id='app'></div></body></html>",
    { url: "http://localhost/", pretendToBeVisual: true },
  );
  installDomGlobals(dom);
  const { createRoot } = await import("react-dom/client");

  const key: AgentSessionKeyDto = {
    agent: "codex",
    namespace: "acp",
    sessionId: "s1",
  };
  const sources: string[] = [];
  const revoked: string[] = [];
  const hostRequests: Record<string, unknown>[] = [];
  let refuseHost = false;
  let unsupportedHost = false;
  let nativeOpenDenied = false;
  const mediaReads: string[] = [];
  const systemOpened: string[] = [];
  const saved: string[] = [];
  let voiceReleased = false;
  const { mockNativeIpc } = await import("@/platform/native/testing");
  mockNativeIpc((command, args) => {
    const payload = (args ?? {}) as Record<string, unknown>;
    if (command === "session_content_revoke") {
      hostRequests.push({ type: command, ...payload });
      return null;
    }
    if (command === "session_content_native_open") {
      hostRequests.push({ type: command, ...payload });
      if (nativeOpenDenied) throw { class: "address_denied" };
      return null;
    }
    if (command === "session_content_issue") {
      hostRequests.push({ type: command, ...payload });
      if (refuseHost) throw { class: "address_denied" };
      if (unsupportedHost) throw { kind: "unsupported_format" };
      return {
        format: "png", family: "image", mimeType: "image/png",
        sizeBytes: 100, generation: "g", width: 400, height: 200,
        inlinePreview: true, displayName: "alias.png", capabilityToken: "host-token",
      };
    }
    if (command === "media_create_local_source") {
      const path = payload.path as string;
      sources.push(path);
      if (path === "/slow.png") return new Promise(() => {});
      if (path === "/gone.png") {
        throw { kind: "source_missing", message: "Media source is missing" };
      }
      if (path === "/huge.png") {
        throw { kind: "resource_limit", message: "Media is too large" };
      }
      if (path === "/photo.heic") {
        throw { kind: "unsupported_format", message: "Not supported" };
      }
      const video = path.endsWith(".mp4");
      return {
        format: video ? "mp4" : "png",
        family: video ? "video" : "image",
        mimeType: video ? "video/mp4" : "image/png",
        sizeBytes: 100,
        generation: "g",
        width: path === "/project/a.png" ? 400 : null,
        height: path === "/project/a.png" ? 200 : null,
        animated: false,
        intrinsicOversized: false,
        inlinePreview: !video,
        requiresRangeRequests: false,
        capabilityToken: `token:${path}`,
      };
    }
    if (command === "media_revoke_source") {
      revoked.push(payload.capabilityToken as string);
      return null;
    }
    if (command === "agent_runtime_media") {
      const segmentId = payload.segmentId as string;
      mediaReads.push(`${payload.itemId as string}/${segmentId}`);
      if (segmentId === "big") {
        return { outcome: "unavailable", reason: "too_large" };
      }
      if (segmentId === "old" || (segmentId === "voice" && voiceReleased)) {
        return { outcome: "unavailable", reason: "released" };
      }
      return { outcome: "available", mimeType: "audio/wav", data: "UklGRg==" };
    }
    if (command === "save_pasted_image") {
      // The data the runtime held, as the raw body of the write.
      saved.push(String((args as Uint8Array).length));
      return "/tmp/svode-pasted/voice.wav";
    }
    if (command === "plugin:shell|open") {
      systemOpened.push(payload.path as string);
      return null;
    }
    if (command === "path_exists") return payload.path !== "/gone.pdf";
    throw new Error(`unexpected command ${command}`);
  });
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, protocol: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;

  const m = await import("@/paraglide/messages.js");
  const { setLocale } = await import("@/paraglide/runtime");
  setLocale("en", { reload: false });
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const { ChatTimeline } = await import("./chat-timeline");
  const { ChatMediaView } = await import("./chat-media");
  const { getRootOpeningEpoch } = await import("@/features/space");
  const { setActiveHostOwnedProject } = await import("@/platform/runtime/copy-address");
  const { observedAttachment } = await import("../hooks/use-session-file");
  const { SessionExecutionContext } = await import("../../hooks/session-execution-context");
  const { AttachmentOpenerContext } =
    await import("../hooks/use-attachment-opener");
  const { HeldMediaOpenerContext } = await import("../hooks/use-media-opener");

  const opened: string[] = [];
  const held: HeldMedia[] = [];

  function segment(
    id: string,
    overrides: Partial<AgentMediaSegmentDto> = {},
  ): AgentMediaSegmentDto {
    return {
      id,
      kind: "image",
      name: null,
      mimeType: "image/png",
      path: `/project/${id}.png`,
      size: 2048,
      hasData: false,
      offset: null,
      ...overrides,
    };
  }

  function item(
    id: string,
    turnId: string,
    kind: Record<string, unknown>,
    summary = "",
  ): AgentActivityItemDto {
    return {
      id,
      turnId,
      status: "completed",
      summary,
      hasDetail: false,
      ...(kind.kind === "tool_call" || kind.kind === "agent_message"
        ? { media: [] }
        : {}),
      ...kind,
    } as AgentActivityItemDto;
  }

  const tool = (
    id: string,
    turnId: string,
    toolKind: string,
    media: AgentMediaSegmentDto[] = [],
  ) =>
    item(
      id,
      turnId,
      { kind: "tool_call", tool: toolKind, media, locations: [], mcpCalls: [] },
      `Row ${id}`,
    );

  const done = (turnId: string) =>
    item(`outcome:${turnId}`, turnId, {
      kind: "turn_outcome",
      reason: "end_turn",
      durationMs: 3000,
    });

  function snapshot(): AgentSessionSnapshotDto {
    return {
      seq: 1,
      session: key,
      connection: "ready",
      turn: {
        turnId: "t2",
        phase: "none",
        lastOutcome: "end_turn",
        status: {
          state: "idle",
          stopReason: "end_turn",
          source: "svode_runtime",
          confidence: "exact",
        },
      },
      items: [
        item("user:t1", "t1", { kind: "user_message", segments: [] }, "Draw"),
        tool("run", "t1", "execute"),
        tool("gen1", "t1", "other", [segment("a")]),
        tool("view", "t1", "read", [segment("seen")]),
        tool("gen2", "t1", "other", [
          segment("p1"),
          segment("p2"),
          segment("p3"),
          segment("p4"),
          segment("p5"),
        ]),
        item(
          "m1",
          "t1",
          {
            kind: "agent_message",
            media: [
              segment("voice", {
                kind: "audio",
                name: "voice",
                mimeType: "audio/wav",
                path: null,
                hasData: true,
                offset: 8,
              }),
              segment("report", {
                kind: "file",
                mimeType: "application/pdf",
                path: "/project/report.pdf",
                offset: 8,
              }),
              segment("lost", {
                kind: "file",
                mimeType: "application/pdf",
                path: "/gone.pdf",
                offset: 8,
              }),
            ],
          },
          "Before\n\nAfter",
        ),
        done("t1"),
        item("user:t2", "t2", { kind: "user_message", segments: [] }, "More"),
        tool("gen3", "t2", "other", [segment("x", { path: "/slow.png" })]),
        tool("gen4", "t2", "other", [segment("x", { path: "/gone.png" })]),
        tool("gen5", "t2", "other", [
          segment("big", { path: "/out/big.png", hasData: true }),
        ]),
        tool("gen6", "t2", "other", [
          segment("old", { path: null, hasData: true }),
        ]),
        tool("gen7", "t2", "other", [segment("x", { path: "/photo.heic" })]),
        tool("gen9", "t2", "other", [segment("x", { path: "/huge.png" })]),
        tool("gen8", "t2", "other", [
          segment("x", {
            kind: "video",
            mimeType: "video/mp4",
            path: "/clip.mp4",
          }),
        ]),
        item("m2", "t2", { kind: "agent_message" }, "Done"),
        done("t2"),
      ],
      pending: null,
      history: { source: "live", available: true, truncatedItems: null },
      writer: "acp",
      settings: [],
      commands: [],
      usage: null,
      title: null,
    } as unknown as AgentSessionSnapshotDto;
  }

  const mounted: Root[] = [];
  async function mount() {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    mounted.push(root);
    await act(async () => {
      root.render(
        <ThemeProvider theme="light" setTheme={() => {}}>
          <TooltipProvider>
            <AttachmentOpenerContext.Provider
              value={(attachment) => opened.push(attachment.path)}
            >
              <HeldMediaOpenerContext.Provider
                value={(media) => held.push(media)}
              >
                <ChatTimeline session={key} snapshot={snapshot()} />
              </HeldMediaOpenerContext.Provider>
            </AttachmentOpenerContext.Provider>
          </TooltipProvider>
        </ThemeProvider>,
      );
    });
    await settle();
  }

  const text = () => document.body.textContent ?? "";
  const rowOf = (id: string) =>
    Array.from(document.querySelectorAll("button")).find((button) =>
      button.textContent?.includes(`Row ${id}`),
    );
  const buttonByLabel = (label: string) =>
    Array.from(document.querySelectorAll("button")).find(
      (button) => button.getAttribute("aria-label") === label,
    );
  const tileOf = (id: string) =>
    rowOf(id)?.parentElement?.querySelector("[data-chat-media]");

  const summaryOf = (count: number) =>
    Array.from(document.querySelectorAll("button")).find((button) =>
      button.textContent?.includes(m.sessions_chat_turn_items({ count })),
    );
  const galleries = () =>
    Array.from(
      document.querySelectorAll(
        `[role=group][aria-label="${m.sessions_chat_turn_gallery()}"]`,
      ),
    );
  const follows = (first: Node, second: Node) =>
    Boolean(
      first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
    );

  test("prepared session tiles stream the exact source and never retry a refused source as device media", async () => {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    mounted.push(root);
    const attachment = observedAttachment({
      intent: { projectPath: "/selected-alias", session: key },
      openingEpoch: getRootOpeningEpoch(), remote: false, hostOwned: true,
    }, "message", { kind: "text", syntax: "image", literal: "alias.png" },
    "/selected-alias/alias.png", "alias.png");
    const media = {
      key: "alias", kind: "image" as const, path: attachment.path,
      name: "alias.png", mimeType: null, size: null, data: null, url: null,
      sessionAttachment: attachment,
    };
    const openedSources: { sessionFile: unknown; source: unknown; path: string }[] = [];
    const render = async (entry: typeof media & { projectArtifact?: boolean } = media, linked?: import("@/platform/agent-sessions/agent-sessions-api").LinkedSessionSourceView) => {
      await act(async () => root.render(
        <TooltipProvider>
          <AttachmentOpenerContext.Provider value={(file) => openedSources.push({ sessionFile: file.sessionFile, source: file.source, path: file.path })}>
            <SessionExecutionContext.Provider value={linked}>
              <ChatMediaView session={linked ? { ...key, lease: linked.lease, projectPath: linked.projectPath } : null} media={[entry]} />
            </SessionExecutionContext.Provider>
          </AttachmentOpenerContext.Provider>
        </TooltipProvider>
      ));
      await settle();
    };
    const before = sources.length;
    try {
      hostRequests.length = 0;
      await render();
      expect(container.querySelector("img")?.getAttribute("src")).toBe("svode-content://localhost/host-token");
      expect(hostRequests[0]).toEqual({ type: "session_content_issue", ...attachment.sessionFile });
      await click(container.querySelector("button[aria-label='alias.png']")!);
      expect(openedSources).toEqual([{ sessionFile: attachment.sessionFile, source: "session", path: attachment.path }]);
      // Same-machine in-project tile retains the original artifact click;
      // a host capability for displaying bytes is not its navigation target.
      setActiveHostOwnedProject("/selected-alias");
      await render({ ...media, key: "artifact", projectArtifact: true });
      await click(container.querySelector("button[aria-label='alias.png']")!);
      expect(openedSources.at(-1)).toEqual({ sessionFile: undefined, source: "host", path: attachment.path });
      // Unsupported preview keeps the explicit same-device native action.
      // It sends the observation (never the displayed path or a preview token).
      unsupportedHost = true;
      const beforeNative = systemOpened.length;
      await render({ ...media, key: "unsupported" });
      const nativeButton = () => Array.from(container.querySelectorAll("button")).find((button) => button.textContent === m.sessions_chat_media_open_in_app());
      expect(nativeButton()).toBeDefined();
      await click(nativeButton()!);
      expect(hostRequests.at(-1)).toEqual({ type: "session_content_native_open", ...attachment.sessionFile });
      nativeOpenDenied = true;
      await click(nativeButton()!);
      expect(systemOpened.length).toBe(beforeNative);
      setActiveHostOwnedProject(undefined);
      const linkedAttachment = { ...attachment, hostNativeOpen: true, sessionFile: { ...attachment.sessionFile!, lease: "linked", expectedParticipant: "participant" } };
      const linked = { address: { machineId: "local-machine", projectId: "linked-project" }, machineName: "Local", available: true, projectPath: linkedAttachment.sessionFile.projectPath, lease: "linked", participantId: "participant" };
      await render({ ...media, key: "linked-native", sessionAttachment: linkedAttachment }, linked);
      expect(nativeButton()).toBeDefined();
      await click(nativeButton()!);
      expect(hostRequests.at(-1)).toEqual({ type: "session_content_native_open", ...linkedAttachment.sessionFile });
      await render({ ...media, key: "linked-stale", sessionAttachment: linkedAttachment }, { ...linked, available: false });
      expect(nativeButton()).toBeUndefined();
      await render({ ...media, key: "external", sessionAttachment: { ...linkedAttachment, hostNativeOpen: false, sessionFile: { ...linkedAttachment.sessionFile!, projectPath: "svode-remote:foreign" } } });
      expect(nativeButton()).toBeUndefined();
      expect(systemOpened.length).toBe(beforeNative);
      unsupportedHost = false;
      nativeOpenDenied = false;
      setActiveHostOwnedProject("/selected-alias");
      refuseHost = true;
      await render({ ...media, key: "refused" });
      expect(container.querySelector("img")).toBeNull();
      expect(hostRequests.some((request) => request.type === "session_content_revoke")).toBe(true);
      expect(sources.length).toBe(before);
    } finally {
      setActiveHostOwnedProject(undefined);
      refuseHost = false;
      unsupportedHost = false;
      nativeOpenDenied = false;
      await unmountAll();
    }
  });

  test("a folded turn shows what it created in a gallery under the answer and folds the rows", async () => {
    try {
      await mount();
      // The rows of created media fold with the rest and count.
      expect(rowOf("gen1")).toBe(undefined);
      expect(rowOf("gen2")).toBe(undefined);
      expect(rowOf("run")).toBe(undefined);
      expect(Boolean(summaryOf(4))).toBe(true);
      const answer = Array.from(document.querySelectorAll("p")).find(
        (element) => element.textContent === "After",
      )!;
      const [gallery] = galleries();
      expect(follows(answer, gallery)).toBe(true);
      expect(sources.includes("/project/seen.png")).toBe(false);

      // Six images: 2×2 whose last tile opens the rest.
      const layout = gallery.querySelector("[data-media-layout]")!;
      expect(layout.getAttribute("data-media-layout")).toBe("grid");
      expect(layout.querySelectorAll("img").length).toBe(3);
      const more = Array.from(gallery.querySelectorAll("button")).find(
        (button) =>
          button.getAttribute("aria-label") ===
          m.sessions_chat_media_more_label({ count: 3 }),
      );
      await click(more);
      await settle();
      expect(
        gallery
          .querySelector("[data-media-layout]")!
          .getAttribute("data-media-layout"),
      ).toBe("expanded");
      expect(gallery.querySelectorAll("img").length).toBe(6);

      // Open, the rows show their tiles at their place; the tail stays.
      await click(summaryOf(4));
      await settle();
      expect(Boolean(rowOf("gen1"))).toBe(true);
      expect(Boolean(rowOf("run"))).toBe(true);
      expect(follows(rowOf("gen2")!, answer)).toBe(true);
      expect(galleries()[0]).toBe(gallery);
      expect(follows(answer, gallery)).toBe(true);

      // One image: uncropped, its place reserved by its known size.
      const single = tileOf("gen1")!.querySelector(
        "button[aria-label='a.png']",
      )!;
      expect(rowOf("gen1")!.getAttribute("aria-expanded")).toBe("false");
      expect(single.closest('button[data-slot="trace-collapsible-trigger"]')).toBeNull();
      expect(single.closest('[data-slot="trace-collapsible-content"]')).toBeNull();
      expect(
        (single.getAttribute("style") ?? "").includes(
          "aspect-ratio: 400 / 200",
        ),
      ).toBe(true);
      expect(single.querySelector("img")?.getAttribute("src")).toBe(
        "svode-media://localhost/token:/project/a.png",
      );
      await click(single);
      expect(opened).toEqual(["/project/a.png"]);

      // Five images: 2×2 whose last tile opens the rest.
      const rowLayout = tileOf("gen2")!.querySelector("[data-media-layout]")!;
      expect(rowLayout.getAttribute("data-media-layout")).toBe("grid");
      expect(rowLayout.querySelectorAll("img").length).toBe(3);
      await click(
        Array.from(tileOf("gen2")!.querySelectorAll("button")).find(
          (button) =>
            button.getAttribute("aria-label") ===
            m.sessions_chat_media_more_label({ count: 2 }),
        ),
      );
      await settle();
      const expanded = tileOf("gen2")!.querySelector("[data-media-layout]")!;
      expect(expanded.getAttribute("data-media-layout")).toBe("expanded");
      expect(expanded.querySelectorAll("img").length).toBe(5);
    } finally {
      await unmountAll();
      opened.length = 0;
    }
  });

  test("an agent message shows its media at their place: a player row and file cards", async () => {
    try {
      await mount();
      const before = Array.from(document.querySelectorAll("p")).find(
        (element) => element.textContent === "Before",
      )!;
      const audio = document.querySelector("audio")!;
      const replies = Array.from(document.querySelectorAll(".typeset > p"));
      expect(replies.map((part) => part.textContent)).toEqual([
        "Before",
        "After",
        "Done",
      ]);
      expect(audio.closest(".typeset")).toBeNull();
      expect(audio.getAttribute("src")?.startsWith("blob:")).toBe(true);
      expect(
        Boolean(
          before.compareDocumentPosition(audio) &
          Node.DOCUMENT_POSITION_FOLLOWING,
        ),
      ).toBe(true);
      expect((mediaReads ?? "").includes("m1/voice")).toBe(true);

      const report = buttonByLabel("report.pdf")!;
      expect(
        (report.closest("[data-slot=attachment]")?.textContent ?? "").includes(
          "PDF · 2 KB",
        ),
      ).toBe(true);
      const lost = Array.from(
        document.querySelectorAll("[data-slot=attachment]"),
      ).find((card) => card.textContent?.includes("gone.pdf"))!;
      expect(lost.getAttribute("data-media-state")).toBe("missing");
      expect(
        (lost.textContent ?? "").includes(m.sessions_chat_media_unavailable()),
      ).toBe(true);
      expect(lost.querySelector("button")).toBe(null);

      // Media without a file opens in the media peek, nothing written.
      const voice = Array.from(document.querySelectorAll("button")).find(
        (button) => button.textContent === "voice",
      );
      mediaReads.length = 0;
      await click(voice);
      await settle();
      expect(saved).toEqual([]);
      expect(systemOpened).toEqual([]);
      expect(
        held.map(({ key, name, family }) => ({ key, name, family })),
      ).toEqual([{ key: "m1:voice", name: "voice", family: "audio" }]);
      expect(mediaReads).toEqual([]);

      // The viewer reads the data on open into the memory of the window
      // and frees it on close.
      const [media] = held;
      const createdUrls: string[] = [];
      const revokedUrls: string[] = [];
      const { createObjectURL, revokeObjectURL } = URL;
      URL.createObjectURL = (blob: Blob) => {
        const url = createObjectURL(blob);
        createdUrls.push(url);
        return url;
      };
      URL.revokeObjectURL = (url: string) => {
        revokedUrls.push(url);
        revokeObjectURL(url);
      };
      try {
        const content = await media.load();
        expect(mediaReads).toEqual(["m1/voice"]);
        if ("unavailable" in content) throw new Error("unavailable");
        expect(content.url).toBe(createdUrls[0]);
        expect(content.mimeType).toBe("audio/wav");
        expect(content.sizeBytes).toBe(4);
        expect(saved).toEqual([]);
        content.release?.();
        expect(revokedUrls).toEqual([content.url]);
      } finally {
        URL.createObjectURL = createObjectURL;
        URL.revokeObjectURL = revokeObjectURL;
      }

      // "Open in app" writes the temp file once, on the action only.
      expect(media.action!.kind).toBe("app");
      expect(media.action!.label).toBe(m.sessions_chat_media_open_in_app());
      await act(async () => media.action!.run());
      expect(saved).toEqual(["4"]);
      expect(systemOpened).toEqual(["/tmp/svode-pasted/voice.wav"]);

      // Data the runtime let go is unavailable with its reason.
      voiceReleased = true;
      expect(await media.load()).toEqual({
        unavailable: m.sessions_chat_media_released(),
      });
    } finally {
      await unmountAll();
      systemOpened.length = 0;
      saved.length = 0;
      held.length = 0;
      voiceReleased = false;
    }
  });

  test("tiles show loading, a missing file, too large, released, an unreadable format and a video frame", async () => {
    try {
      await mount();
      // The rows of the finished turn, open.
      await click(summaryOf(7));
      await settle();
      const state = (id: string) =>
        tileOf(id)?.querySelector("[data-media-state]");

      const loading = state("gen3")!;
      expect(loading.getAttribute("data-media-state")).toBe("loading");
      expect((loading.className ?? "").includes("aspect-[4/3]")).toBe(true);

      const missing = state("gen4") as HTMLElement;
      expect(missing.getAttribute("data-media-state")).toBe("missing");
      expect(
        (missing.textContent ?? "").includes(
          m.sessions_chat_media_unavailable(),
        ),
      ).toBe(true);
      expect(missing.getAttribute("tabindex")).toBe("0");
      await act(async () => missing.focus());
      await settle();
      expect((text() ?? "").includes("/gone.png")).toBe(true);

      const large = state("gen5")!;
      expect(large.getAttribute("data-media-state")).toBe("too_large");
      expect(
        (large.textContent ?? "").includes(m.sessions_chat_media_too_large()),
      ).toBe(true);
      await click(
        Array.from(large.querySelectorAll("button")).find(
          (button) =>
            button.textContent === m.sessions_chat_media_open_in_app(),
        ),
      );
      expect(systemOpened).toEqual(["/out/big.png"]);

      // A local file the window refuses by its size opens in its app.
      const huge = state("gen9")!;
      expect(huge.getAttribute("data-media-state")).toBe("too_large");
      expect(
        (huge.textContent ?? "").includes(m.sessions_chat_media_too_large()),
      ).toBe(true);
      await click(
        Array.from(huge.querySelectorAll("button")).find(
          (button) =>
            button.textContent === m.sessions_chat_media_open_in_app(),
        ),
      );
      expect(systemOpened).toEqual(["/out/big.png", "/huge.png"]);

      const released = state("gen6")!;
      expect(released.getAttribute("data-media-state")).toBe("released");
      expect(
        (released.textContent ?? "").includes(m.sessions_chat_media_released()),
      ).toBe(true);
      expect(released.querySelector("button")).toBe(null);

      const unreadable = state("gen7")!;
      expect(unreadable.getAttribute("data-media-state")).toBe("error");
      expect((unreadable.textContent ?? "").includes("photo.heic")).toBe(true);
      expect(
        (unreadable.textContent ?? "").includes(
          m.sessions_chat_media_open_in_app(),
        ),
      ).toBe(true);

      const video = state("gen8")!;
      expect(video.getAttribute("data-media-state")).toBe("ready");
      expect(video.querySelector("video")?.getAttribute("preload")).toBe(
        "metadata",
      );
      expect(video.querySelector("video")?.getAttribute("src")).toBe(
        "svode-media://localhost/token:/clip.mp4",
      );
    } finally {
      await unmountAll();
    }
    // Unmounted tiles let their streams go.
    expect((revoked ?? "").includes("token:/clip.mp4")).toBe(true);
  });

  /** A turn that ends: running, then finished and folded. */
  function turnSnapshot(
    items: AgentActivityItemDto[],
    phase: "running" | "none",
  ): AgentSessionSnapshotDto {
    return {
      ...snapshot(),
      turn: {
        turnId: "t9",
        phase,
        lastOutcome: phase === "none" ? "end_turn" : null,
        status: {
          state: "running",
          source: "svode_runtime",
          confidence: "exact",
        },
      },
      items,
    } as AgentSessionSnapshotDto;
  }

  /**
   * Renders as a runtime update does, outside `act`: React commits and runs
   * effects in separate tasks, and the scroller observes each commit.
   */
  async function update(root: Root, value: AgentSessionSnapshotDto) {
    Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: false });
    try {
      root.render(
        <TooltipProvider>
          <ChatTimeline session={key} snapshot={value} />
        </TooltipProvider>,
      );
      for (let index = 0; index < 4; index += 1) {
        await new Promise((resolve) => window.requestAnimationFrame(resolve));
        await new Promise((resolve) => setTimeout(resolve, 0));
      }
    } finally {
      Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
    }
  }

  /**
   * Folds a turn whose tool calls created media while the timeline follows
   * its end, and returns where the scroller moved the viewport.
   */
  async function foldMoves(live: AgentActivityItemDto[]): Promise<number[]> {
    const earlier = [
      item("u0", "t0", { kind: "user_message", segments: [] }, "Hello"),
      item("m0", "t0", { kind: "agent_message" }, "Hi"),
      done("t0"),
      item("u9", "t9", { kind: "user_message", segments: [] }, "Draw"),
    ];
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    mounted.push(root);
    await act(async () => {
      root.render(
        <TooltipProvider>
          <ChatTimeline
            session={key}
            snapshot={turnSnapshot(earlier, "running")}
          />
        </TooltipProvider>,
      );
    });
    await settle();
    const viewport = container.querySelector<HTMLElement>(
      "[data-slot='message-scroller-viewport']",
    )!;
    // A long timeline at its end: the end is far below the first message.
    let top = 4900;
    const moves: number[] = [];
    Object.defineProperty(viewport, "clientHeight", { value: 100 });
    Object.defineProperty(viewport, "scrollHeight", { value: 5000 });
    Object.defineProperty(viewport, "scrollTop", {
      configurable: true,
      get: () => top,
      set: (value: number) => {
        moves.push(value);
        top = value;
      },
    });
    viewport.scrollTo = ((options: { top: number }) => {
      moves.push(options.top);
      top = options.top;
    }) as never;
    const rect = window.Element.prototype.getBoundingClientRect;
    window.Element.prototype.getBoundingClientRect = function () {
      return this === viewport
        ? new window.DOMRect(0, 0, 600, 100)
        : new window.DOMRect(0, -4900, 600, 5000);
    };
    try {
      await update(root, turnSnapshot([...earlier, ...live], "running"));
      moves.length = 0;
      await update(
        root,
        turnSnapshot(
          [
            ...earlier,
            ...live.map((entry) => ({
              ...entry,
              status: "completed" as const,
            })),
            done("t9"),
          ],
          "none",
        ),
      );
      return moves;
    } finally {
      window.Element.prototype.getBoundingClientRect = rect;
    }
  }

  test("folding a turn with created media keeps the timeline at its end", async () => {
    try {
      const moves = await foldMoves([
        tool("g9", "t9", "other", [segment("g", { path: "/project/g.png" })]),
        tool("r9", "t9", "execute"),
        item("m9", "t9", { kind: "agent_message" }, "Drawn"),
      ]);
      // Every move follows the end; none goes to a message above it.
      expect(moves.every((value) => value === 4900)).toBe(true);
      expect(rowOf("g9")).toBe(undefined);
      expect(rowOf("r9")).toBe(undefined);
      expect(
        Boolean(galleries()[0]?.querySelector("[aria-label='g.png']")),
      ).toBe(true);
    } finally {
      await unmountAll();
    }
  });

  test("folding a turn into as many rows keeps the timeline at its end, not at an earlier turn", async () => {
    try {
      // [reasoning, answer] folds into [summary, answer]: the row count stays.
      const moves = await foldMoves([
        item("r7", "t9", { kind: "reasoning" }, "Thinking"),
        item("m7", "t9", { kind: "agent_message" }, "Done"),
      ]);
      expect(moves.every((value) => value === 4900)).toBe(true);
    } finally {
      await unmountAll();
    }
  });

  test("a MEDIA line at the end of a message the agent still writes shows once the message ends", async () => {
    const message = (text: string) =>
      item("m8", "t9", { kind: "agent_message" }, text);
    const user = item(
      "u8",
      "t9",
      { kind: "user_message", segments: [] },
      "Show",
    );
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    mounted.push(root);
    const render = async (value: AgentSessionSnapshotDto) => {
      await act(async () =>
        root.render(
          <TooltipProvider>
            <ChatTimeline session={key} snapshot={value} />
          </TooltipProvider>,
        ),
      );
      await settle();
    };
    try {
      sources.length = 0;
      await render(
        turnSnapshot([user, message("Here:\nMEDIA:/project/m.png")], "running"),
      );
      expect(sources.includes("/project/m.png")).toBe(false);
      await render(
        turnSnapshot(
          [user, message("Here:\nMEDIA:/project/m.png"), done("t9")],
          "none",
        ),
      );
      expect(sources.includes("/project/m.png")).toBe(true);
      expect(Boolean(buttonByLabel("m.png"))).toBe(true);
    } finally {
      await unmountAll();
    }
  });

  async function unmountAll() {
    for (const root of mounted.splice(0)) {
      await act(async () => root.unmount());
    }
  }

  async function click(element: Element | undefined) {
    if (!element) throw new Error("nothing to click");
    await act(async () => {
      element.dispatchEvent(new window.MouseEvent("click", { bubbles: true }));
    });
  }

  async function settle() {
    for (let index = 0; index < 10; index += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
    }
  }
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
    customElements: dom.window.customElements,
    CSSStyleSheet: dom.window.CSSStyleSheet,
    DOMRect: dom.window.DOMRect,
    Document: dom.window.Document,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    PointerEvent: dom.window.MouseEvent,
    ShadowRoot: dom.window.ShadowRoot,
    SVGElement: dom.window.SVGElement,
    ResizeObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
    },
    document: dom.window.document,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    navigator: dom.window.navigator,
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    window: dom.window,
  };
  for (const [key, value] of Object.entries(values)) {
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
}
