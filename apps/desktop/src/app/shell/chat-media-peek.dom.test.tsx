import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useContext, useEffect, useState } from "react";
import type { ChatAttachment, OpenChatHeldMedia } from "@/features/agent-sessions";
import type { HeldMedia } from "@/features/media/app-shell";
import type { SpaceInfo } from "@/features/space";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_CHAT_MEDIA_PEEK_DOM !== "1") {
  test("chat media outside the project opens in the media peek", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CHAT_MEDIA_PEEK_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = await createTestDom();
  const doc = dom.document;
  window.HTMLElement.prototype.scrollTo = () => {};
  const PREVIEW = {
    id: "com.apple.Preview",
    label: "Preview",
    kind: "application",
    isDefault: true,
    icon: null,
  };
  const calls: Array<{ command: string; args: Record<string, unknown> }> = [];
  const FAMILY: Record<string, ["image" | "video" | "audio", string]> = {
    png: ["image", "image/png"],
    mp4: ["video", "video/mp4"],
    mp3: ["audio", "audio/mpeg"],
  };
  let token = 0;
  let sessionMode: "ready" | "old" | "pending" | "html" | "unsupported" = "ready";
  let completeIssue: ((value: unknown) => void) | undefined;
  const sessionDescriptor = () => ({
    capabilityToken: `session-token-${++token}`, displayName: "Actual.png",
    family: "image", mimeType: "image/png", format: "png", generation: "g1", sizeBytes: 2048,
    height: 48, width: 64, inlinePreview: true, intrinsicOversized: false,
    requiresRangeRequests: false, animated: false,
  });

  mockNativeIpc(
    (command, raw) => {
      const args = (raw ?? {}) as Record<string, unknown>;
      calls.push({ command, args });
      if (command === "session_content_issue") {
        if (sessionMode === "html")
          throw {
            class: "operation",
            code: "content_source",
            evidence: {
              kind: "capability_unavailable",
              reason: "session_html_unavailable",
              displayName: "Actual.html",
            },
          };
        if (sessionMode === "old") throw {class:"capability_unavailable"};
        if (sessionMode === "unsupported") throw {kind:"unsupported_format"};
        if (sessionMode === "pending") return new Promise(resolve => {completeIssue=resolve;});
        return sessionDescriptor();
      }
      if (command === "open_web_viewport")
        return {
          capabilityToken: "html-" + ++token,
          viewportUrl: "http://127.0.0.1:4020/Actual.html",
          sizeBytes: 13,
          modifiedAt: null,
        };
      if (command === "inspect_session_web_viewport")
        return {
          capabilityToken: "raw-" + token,
          format: "html",
          sizeBytes: 13,
          generation: "g",
          encoding: "utf-8",
          modifiedAt: "2026-11-02T10:00:00Z",
        };
      if (
        [
          "validate_web_viewport",
          "revoke_web_viewport",
          "set_web_viewport_theme",
        ].includes(command)
      )
        return null;
      if (command === "session_content_validate" || command === "session_content_revoke" || command === "session_content_native_open") return null;
      if (command === "media_create_local_source") {
        const format = String(args.path).split(".").at(-1)!;
        const [family, mimeType] = FAMILY[format]!;
        token += 1;
        return {
          animated: false,
          capabilityToken: `token-${token}`,
          family,
          format,
          generation: "g1",
          height: family === "image" ? 48 : null,
          inlinePreview: family === "image",
          intrinsicOversized: false,
          mimeType,
          requiresRangeRequests: false,
          sizeBytes: 2048,
          width: family === "image" ? 64 : null,
        };
      }
      if (command === "media_local_list_external_apps") return [PREVIEW];
      if (
        command === "media_local_open_external" ||
        command === "media_local_reveal_external" ||
        command === "media_revoke_source" ||
        command === "plugin:shell|open"
      )
        return null;
      if (command.startsWith("plugin:event|")) return 1;
      throw new Error(`Unexpected IPC: ${command}`);
    },
    { shouldMockEvents: true },
  );
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, protocol: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;
  window.matchMedia = (() => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  })) as unknown as typeof window.matchMedia;

  const m = await import("@/paraglide/messages.js");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { Sheet, SheetContent, SheetTitle } =
    await import("@/components/ui/sheet");
  const { ChatAttachmentOpenerContext, ChatHeldMediaOpenerContext } =
    await import("@/features/agent-sessions");
  const { getRootOpeningEpoch, registerRootSpace } = await import("@/features/space");
  const { usePeekStackEntry } =
    await import("@/shared/hooks/use-peek-stack-entry");
  const { closeTopPeek } = await import("@/shared/lib/peek-stack");
  const { ChatAttachmentPeekProvider } = await import("./chat-attachment-peek");

  registerRootSpace({
    id: "root",
    name: "Project",
    path: "/project",
  } as SpaceInfo);

  async function settle() {
    await act(async () => {
      for (let index = 0; index < 10; index += 1)
        await new Promise((resolve) => setTimeout(resolve, 5));
    });
  }
  async function click(element: HTMLElement) {
    await act(async () => element.click());
    await settle();
  }
  async function pressEscape(element: HTMLElement) {
    await act(async () => {
      element.focus();
      element.dispatchEvent(
        new window.KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await settle();
  }
  const commands = (name: string) =>
    calls.filter((call) => call.command === name).map((call) => call.args);
  const sheets = () => doc.querySelectorAll('[data-slot="sheet-content"]');
  const mediaPeek = () =>
    [...sheets()].find((sheet) => sheet.querySelector("[data-peek-top-bar]"));
  const identity = () =>
    mediaPeek()?.querySelector("[data-peek-identity]")?.textContent;

  let open: ((attachment: ChatAttachment) => void) | null =
    null;
  let openHeld: OpenChatHeldMedia | null = null;
  function Opener() {
    const opener = useContext(ChatAttachmentOpenerContext);
    const heldOpener = useContext(ChatHeldMediaOpenerContext);
    useEffect(() => {
      open = opener;
      openHeld = heldOpener;
    });
    return null;
  }

  /** Media the chat holds, recording what the viewer does with it. */
  function heldMedia(
    overrides: Partial<HeldMedia> & {
      content?: Awaited<ReturnType<HeldMedia["load"]>>;
    } = {},
  ) {
    const log: string[] = [];
    const { content, ...rest } = overrides;
    const media: HeldMedia = {
      key: "m1:image",
      name: "image.png",
      family: "image",
      load: async () => {
        log.push("load");
        return (
          content ?? {
            url: "blob:http://localhost/held-image",
            mimeType: "image/png",
            sizeBytes: 4,
            release: () => log.push("release"),
          }
        );
      },
      action: {
        kind: "app",
        label: m.sessions_chat_media_open_in_app(),
        run: async () => {
          log.push("open in app");
        },
      },
      ...rest,
    };
    return { media, log };
  }
  async function openHeldMedia(media: HeldMedia) {
    await act(async () => openHeld!(media));
    await settle();
  }
  const heldAction = () =>
    mediaPeek()?.querySelector<HTMLElement>("[data-held-media-action]");
  async function openAttachment(path: string) {
    await act(async () =>
      open!({ path, name: path.split("/").at(-1) ?? path }),
    );
    await settle();
  }

  /** The session peek: a sheet on the peek stack with the chat inside. */
  function SessionPeek() {
    const [opened, setOpened] = useState(true);
    usePeekStackEntry(opened, () => setOpened(false));
    return (
      <Sheet open={opened} onOpenChange={setOpened}>
        <SheetContent data-session-peek>
          <SheetTitle>Session</SheetTitle>
          <Opener />
        </SheetContent>
      </Sheet>
    );
  }

  test("an image, a video and an audio outside the project open in the media peek, not in their app", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    // A generated image, a pasted image of the OS temp folder, a video, an audio.
    for (const path of [
      "/Users/me/.codex/generated/photo.png",
      "/var/folders/ab/T/svode-pasted/pasted.png",
      "/tmp/out/clip.mp4",
      "/tmp/out/voice.mp3",
    ]) {
      calls.length = 0;
      await openAttachment(path);
      const name = path.split("/").at(-1)!;
      // One media: its name, no Changes, no Expand, no counter.
      expect(identity()).toBe(name);
      expect(commands("media_create_local_source")).toEqual([{ path }]);
      expect(commands("plugin:shell|open")).toEqual([]);
      expect(commands("content_source_issue")).toEqual([]);
      expect(
        mediaPeek()!.querySelector(`[aria-label="${m.peek_expand()}"]`),
      ).toBeNull();
      expect(mediaPeek()!.querySelector("[data-changes-trigger]")).toBeNull();

      // Closing revokes the capability of the file.
      await click(
        mediaPeek()!.querySelector<HTMLElement>(
          `[aria-label="${m.peek_close()}"]`,
        )!,
      );
      expect(mediaPeek()).toBe(undefined);
      expect(commands("media_revoke_source")).toEqual([
        { capabilityToken: `token-${token}` },
      ]);
    }
    await dom.render(null);
  });

  test("Open with launches the default app and Show in Finder reveals the file by its path", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    const path = "/tmp/out/photo.png";
    calls.length = 0;
    await openAttachment(path);
    const primary = mediaPeek()!.querySelector<HTMLElement>(
      "[data-external-open-primary]",
    )!;
    expect(primary.getAttribute("aria-label")).toBe("Open in Preview");
    await click(primary);
    expect(commands("media_local_open_external")).toEqual([
      { path, appId: PREVIEW.id },
    ]);
    // Nothing else opens the file on its own.
    expect(commands("plugin:shell|open")).toEqual([]);

    const chevron = mediaPeek()!.querySelector<HTMLElement>(
      `[aria-label="${m.external_open_with()}"]`,
    )!;
    await act(async () => {
      chevron.dispatchEvent(
        new window.KeyboardEvent("keydown", {
          key: "ArrowDown",
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await settle();
    await click(doc.querySelector<HTMLElement>("[data-external-open-reveal]")!);
    expect(commands("media_local_reveal_external")).toEqual([{ path }]);
    // The peek stays open after an action.
    expect(identity()).toBe("photo.png");
    await dom.render(null);
  });

  test("a document, a folder and a network path outside the project open in the system as before", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    calls.length = 0;
    for (const path of [
      "/tmp/out/report.pdf",
      "/tmp/out/notes.txt",
      "/tmp/out/folder",
      "//server/share/photo.png",
    ]) {
      await openAttachment(path);
      expect(sheets().length).toBe(0);
    }
    expect(commands("plugin:shell|open").map((args) => args.path)).toEqual([
      "/tmp/out/report.pdf",
      "/tmp/out/notes.txt",
      "/tmp/out/folder",
      "//server/share/photo.png",
    ]);
    expect(commands("media_create_local_source")).toEqual([]);
    await dom.render(null);
  });

  test("media without a file opens in the media peek from the memory of the window, its app only by Open in app", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    calls.length = 0;
    const { media, log } = heldMedia();
    await openHeldMedia(media);
    // One media by its name, read once, nothing asked of Desktop.
    expect(identity()).toBe("image.png");
    expect(log).toEqual(["load"]);
    expect(mediaPeek()!.querySelector("img")?.getAttribute("src")).toBe(
      "blob:http://localhost/held-image",
    );
    expect(
      calls.filter((call) => !call.command.startsWith("plugin:event|")),
    ).toEqual([]);
    expect(
      mediaPeek()!.querySelector(`[aria-label="${m.peek_expand()}"]`),
    ).toBeNull();
    expect(mediaPeek()!.querySelector("[data-changes-trigger]")).toBeNull();

    // One action, without a list of applications or Finder.
    const action = heldAction()!;
    expect(action.getAttribute("data-held-media-action")).toBe("app");
    expect(action.getAttribute("aria-label")).toBe(
      m.sessions_chat_media_open_in_app(),
    );
    expect(
      mediaPeek()!.querySelector(`[aria-label="${m.external_open_with()}"]`),
    ).toBeNull();
    await click(action);
    expect(log).toEqual(["load", "open in app"]);
    expect(identity()).toBe("image.png");

    // Closing frees the data.
    await click(
      mediaPeek()!.querySelector<HTMLElement>(
        `[aria-label="${m.peek_close()}"]`,
      )!,
    );
    expect(mediaPeek()).toBe(undefined);
    expect(log).toEqual(["load", "open in app", "release"]);
    expect(
      calls.filter((call) => !call.command.startsWith("plugin:event|")),
    ).toEqual([]);
    await dom.render(null);
  });

  test("both chat hosts fit view-only snapshots below five percent and return focus even without the trigger", async () => {
    const size = { width: 632, height: 632 };
    const previous = globalThis.ResizeObserver;
    const observers = new Set<() => void>();
    globalThis.ResizeObserver = class {
      constructor(private callback: ResizeObserverCallback) {}
      private update = () => this.callback([], this);
      observe(node: Element) {
        if (node.getAttribute("aria-label") !== m.media_image_viewport()) return;
        Object.defineProperties(node, {
          clientWidth: { get: () => size.width },
          clientHeight: { get: () => size.height },
        });
        observers.add(this.update);
        this.update();
      }
      disconnect() { observers.delete(this.update); }
      unobserve() {}
    };
    const button = (label: string) => mediaPeek()!.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`)!;
    try {
      for (const axis of ["width", "height"] as const) {
        const child = axis === "height";
        await dom.render(
          <TooltipProvider>
            <ChatAttachmentPeekProvider>
              {child ? <SessionPeek /> : <Opener />}
            </ChatAttachmentPeekProvider>
          </TooltipProvider>,
        );
        await settle();
        const host = doc.querySelector("[data-session-peek]") ?? doc.body;
        const fallback = doc.createElement("div");
        fallback.tabIndex = -1;
        const trigger = doc.createElement("button");
        host.append(fallback, trigger);
        trigger.focus();
        const signal = new AbortController().signal;
        const releases: string[] = [];
        const media = heldMedia({
          action: undefined, key: axis, name: "Mermaid",
          content: {
            url: "blob:diagram", mimeType: "image/svg+xml", sizeBytes: 512,
            snapshot: { width: 120, height: 120, [axis]: 15_000 },
            release: () => releases.push(axis),
          },
        }).media;
        calls.length = 0;
        await act(async () => openHeld!(media, { signal, fallback }));
        await settle();
        expect(identity()).toBe("Mermaid");
        expect(heldAction()).toBeNull();
        expect(mediaPeek()!.querySelector("[data-external-open-primary]")).toBeNull();
        const image = mediaPeek()!.querySelector("img")!;
        expect(image.style[axis]).toBe("600px");
        await click(button(m.media_zoom_out()));
        expect(image.style[axis]).toBe("600px");
        size[axis] = 1000;
        await act(async () => { for (const update of observers) update(); });
        await click(button(m.media_zoom_out()));
        expect(image.style[axis]).toBe("600px");
        size[axis] = 632;
        await act(async () => { for (const update of observers) update(); });
        await click(button(m.media_zoom_in()));
        expect(image.style[axis]).toBe("750px");
        await click(button(m.media_actual_size()));
        expect(image.style[axis]).toBe("15000px");
        const viewport = mediaPeek()!.querySelector<HTMLElement>(`[aria-label="${m.media_image_viewport()}"]`)!;
        viewport.setPointerCapture = () => {};
        viewport.hasPointerCapture = () => false;
        await act(async () => {
          for (const [name, position] of [["pointerdown", 100], ["pointermove", 20], ["pointerup", 20]] as const) {
            viewport.dispatchEvent(new window.MouseEvent(name, { bubbles: true, clientX: position, clientY: position }));
          }
        });
        expect(axis === "width" ? viewport.scrollLeft : viewport.scrollTop).toBe(80);
        await click(button(m.media_fit()));
        expect(image.style[axis]).toBe("600px");
        if (child) {
          trigger.remove();
          await pressEscape(button(m.media_fit()));
          expect(doc.activeElement === fallback).toBe(true);
        } else {
          await click(button(m.peek_close()));
          expect(doc.activeElement === trigger).toBe(true);
        }
        expect(releases).toEqual([axis]);
        expect(calls.filter((call) => !call.command.startsWith("plugin:event|"))).toEqual([]);
        fallback.remove();
        trigger.remove();
        await dom.render(null);
      }
    } finally {
      globalThis.ResizeObserver = previous;
      await dom.render(null);
    }
  });

  test("late view-only media release once after replacement, dismissal or session change, and failure offers no external action", async () => {
    await dom.render(<TooltipProvider><ChatAttachmentPeekProvider><Opener /></ChatAttachmentPeekProvider></TooltipProvider>);
    const close = async () => click(mediaPeek()!.querySelector<HTMLButtonElement>(`button[aria-label="${m.peek_close()}"]`)!);
    for (const mode of ["replace", "close", "switch"]) {
      const controller = new AbortController();
      const releases: string[] = [];
      let finish!: () => void;
      const media = heldMedia({
        action: undefined, key: mode, name: "Waiting",
        load: () => new Promise(resolve => {
          finish = () => resolve({
            url: "blob:late", mimeType: "image/svg+xml", sizeBytes: 20,
            release: () => releases.push(mode),
          });
        }),
      }).media;
      await act(async () => openHeld!(media, { signal: controller.signal, fallback: null }));
      await settle();
      expect(identity()).toBe("Waiting");
      if (mode === "replace") {
        await openHeldMedia(heldMedia({ action: undefined, name: "Next", key: "next" }).media);
      } else if (mode === "close") await close();
      else await act(async () => controller.abort());
      await settle();
      await act(async () => finish());
      await settle();
      expect(identity()).toBe(mode === "replace" ? "Next" : undefined);
      if (mode === "replace") await close();
      expect(releases).toEqual([mode]);
    }
    await openHeldMedia(heldMedia({ action: undefined, load: async () => { throw new Error("failed"); } }).media);
    expect(heldAction()).toBeNull();
    expect(mediaPeek()!.querySelector("[data-external-open-primary]")).toBeNull();
    expect(mediaPeek()!.textContent).not.toContain(m.media_runtime_error_description());
    expect(mediaPeek()!.textContent).toContain(m.attachments_retry());
    await close();
    await dom.render(null);
  });

  test("a shown external image loads without a referrer and opens in the browser only by its action", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    const url = "https://cdn.example.com/a/logo.png";
    const { media, log } = heldMedia({
      key: url,
      name: "logo",
      content: { url, remote: true, mimeType: null, sizeBytes: null },
      action: {
        kind: "browser",
        label: m.sessions_chat_media_open_in_browser(),
        run: async () => {
          log.push("browser");
        },
      },
    });
    await openHeldMedia(media);
    expect(identity()).toBe("logo");
    const image = mediaPeek()!.querySelector("img")!;
    expect(image.getAttribute("src")).toBe(url);
    expect(image.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(image.hasAttribute("crossorigin")).toBe(false);
    const action = heldAction()!;
    expect(action.getAttribute("aria-label")).toBe(
      m.sessions_chat_media_open_in_browser(),
    );
    await click(action);
    expect(log).toEqual(["load", "browser"]);
    await dom.render(null);
  });

  test("data the runtime let go shows its reason without a way out", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <Opener />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    const reason = m.sessions_chat_media_released();
    const { media } = heldMedia({ content: { unavailable: reason } });
    await openHeldMedia(media);
    const text = mediaPeek()!.textContent ?? "";
    expect(text.includes(m.media_unavailable_title())).toBe(true);
    expect(text.includes(reason)).toBe(true);
    expect(heldAction() ?? null).toBeNull();
    expect(text.includes(m.attachments_retry())).toBe(false);
    await dom.render(null);
  });

  test("from the session peek held media opens as its child: Esc closes only it and frees the data", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <SessionPeek />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    await settle();
    const { media, log } = heldMedia();
    await openHeldMedia(media);
    expect(identity()).toBe("image.png");
    await pressEscape(heldAction()!);
    expect(mediaPeek()).toBe(undefined);
    expect(Boolean(doc.querySelector("[data-session-peek]"))).toBe(true);
    expect(log).toEqual(["load", "release"]);
    await dom.render(null);
  });

  test("qualified session media use the admitted viewer and revoke; old peers and late replies do not fall back", async () => {
    await dom.render(<TooltipProvider><ChatAttachmentPeekProvider><SessionPeek/></ChatAttachmentPeekProvider></TooltipProvider>);
    await settle();
    const b='svode-remote:["machine-b","project-b"]';
    const intent: ChatAttachment = {
      path:"/collision/photo.png",name:"Label.png",source:"session",openingEpoch:getRootOpeningEpoch(),
      sessionFile:{projectPath:b,session:{agent:"codex",namespace:"acp",sessionId:"session-b"},lease:"lease-b",expectedParticipant:"participant-b",
        reference:{kind:"activity",item:{itemId:"message-b",selector:{kind:"text",syntax:"link",literal:"/collision/photo.png"}}}},
    };
    calls.length=0;
    await act(async()=>open!(intent)); await settle();
    expect(identity()).toBe("Actual.png");
    expect(commands("session_content_issue")).toEqual([{ ...intent.sessionFile! }]);
    expect(commands("media_create_local_source")).toEqual([]);
    expect(commands("media_local_list_external_apps")).toEqual([]);
    expect(commands("plugin:shell|open")).toEqual([]);
    const image=mediaPeek()!.querySelector("img");
    expect(image?.getAttribute("src")).toContain("svode-content://localhost/session-token-");
    expect(mediaPeek()!.querySelector("[data-changes-trigger]")).toBeNull();
    const issued=`session-token-${token}`;
    await click(mediaPeek()!.querySelector<HTMLElement>(`[aria-label="${m.peek_close()}"]`)!);
    expect(commands("session_content_revoke")).toEqual([{capabilityToken:issued}]);
    sessionMode="old";
    await act(async()=>open!(intent)); await settle();
    expect(doc.body.textContent).toContain(m.runtime_error_remote_surface_update_host());
    expect(commands("media_create_local_source")).toEqual([]);
    await act(async()=>closeTopPeek()); await settle();
    sessionMode="pending";
    await act(async()=>open!(intent)); await settle();
    expect(completeIssue).toBeDefined();
    await act(async()=>closeTopPeek()); await settle();
    const late=sessionDescriptor();
    await act(async()=>completeIssue!(late)); await settle();
    expect(commands("session_content_revoke").at(-1)).toEqual({capabilityToken:late.capabilityToken});
    expect(mediaPeek()).toBeUndefined();
    sessionMode="ready";
    await dom.render(null);
  });

  test("unsupported same-machine observed source offers the native action without a preview or raw path", async () => {
    await dom.render(<TooltipProvider><ChatAttachmentPeekProvider><Opener/></ChatAttachmentPeekProvider></TooltipProvider>);
    await settle();
    sessionMode = "unsupported";
    const capture: ChatAttachment = {
      path: "/outside/unknown.dat", name: "Document.dat", source: "session", openingEpoch: getRootOpeningEpoch(), hostNativeOpen: true,
      sessionFile: { projectPath: "/project", session: { agent: "codex", namespace: "acp", sessionId: "native-local" }, reference: { kind: "activity", item: { itemId: "tool", selector: { kind: "tool_location", path: "/outside/unknown.dat" } } } },
    };
    const action = () => Array.from(doc.querySelectorAll("button")).find((button) => button.textContent === m.sessions_chat_media_open_in_app());
    try {
      calls.length = 0;
      await act(async()=>open!(capture)); await settle();
      expect(doc.body.textContent).toContain(m.sessions_chat_source_unsupported());
      expect(action()).toBeDefined();
      await click(action()!);
      expect(commands("session_content_native_open")).toEqual([{ ...capture.sessionFile! }]);
      expect(commands("plugin:shell|open")).toEqual([]);
      expect(commands("media_create_local_source")).toEqual([]);
      await act(async()=>closeTopPeek()); await settle();
      await act(async()=>open!({ ...capture, hostNativeOpen: false, sessionFile: { ...capture.sessionFile!, projectPath: "svode-remote:foreign" }})); await settle();
      expect(action()).toBeUndefined();
    } finally {
      sessionMode = "ready";
      await dom.render(null);
    }
  });

  test("observed and retained HTML open only the exact personal source in a document Peek", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <SessionPeek />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    await settle();
    sessionMode = "html";
    const session = {
      agent: "codex",
      namespace: "acp" as const,
      sessionId: "session-b",
    };
    const projectPath = 'svode-remote:["machine-b","project-b"]';
    const references = [
      {
        kind: "activity" as const,
        item: {
          itemId: "message-b",
          selector: {
            kind: "text" as const,
            syntax: "link" as const,
            literal: "../outside/report.html",
          },
        },
      },
      {
        kind: "activity" as const,
        item: {
          itemId: "user-b",
          selector: {
            kind: "user_link" as const,
            uri: "file:///outside/report.html",
          },
        },
      },
      {
        kind: "activity" as const,
        item: {
          itemId: "tool-b",
          selector: { kind: "tool_location" as const, path: "opaque-source" },
        },
      },
      { kind: "custody" as const, reference: "retained-html" },
    ];
    const openings = [];
    for (const reference of references) {
      const intent = {
        projectPath,
        session,
        lease: "lease-b",
        expectedParticipant: "participant-b",
        reference,
      };
      calls.length = 0;
      await act(async () =>
        open!({
          path: "opaque-source",
          name: "Label.html",
          source: "session",
          openingEpoch: getRootOpeningEpoch(),
          sessionFile: intent,
        }),
      );
      await settle();
      expect(identity()).toBe("Actual.html");
      expect(commands("session_content_issue")).toEqual([intent]);
      expect(commands("open_web_viewport")[0]?.source).toEqual({
        kind: "session",
        ...intent,
      });
      expect(commands("content_source_issue")).toEqual([]);
      expect(commands("plugin:shell|open")).toEqual([]);
      expect(mediaPeek()?.querySelector("iframe")).not.toBeNull();
      const opening = commands("inspect_session_web_viewport")[0]
        ?.capabilityToken;
      expect(opening).toBeDefined();
      openings.push(opening);
      await click(
        mediaPeek()!.querySelector<HTMLElement>(
          `[aria-label="${m.peek_close()}"]`,
        )!,
      );
      expect(commands("revoke_web_viewport")).toContainEqual({
        capabilityToken: opening,
      });
      expect(doc.querySelector("iframe")).toBeNull();
    }
    expect(new Set(openings).size).toBe(references.length);
    sessionMode = "ready";
    await dom.render(null);
  });

  test("from the session peek the media peek is its child: Esc and ⌘W close only it", async () => {
    await dom.render(
      <TooltipProvider>
        <ChatAttachmentPeekProvider>
          <SessionPeek />
        </ChatAttachmentPeekProvider>
      </TooltipProvider>,
    );
    await settle();
    const path = "/tmp/out/photo.png";
    calls.length = 0;
    await openAttachment(path);
    expect(identity()).toBe("photo.png");
    expect(Boolean(doc.querySelector("[data-session-peek]"))).toBe(true);

    // Tab to Close shows its tooltip; it does not hold the Esc.
    const close = mediaPeek()!.querySelector<HTMLElement>(
      `[aria-label="${m.peek_close()}"]`,
    )!;
    await act(async () => close.focus());
    await settle();
    expect(Boolean(doc.querySelector('[data-slot="tooltip-content"]'))).toBe(
      true,
    );
    await pressEscape(close);
    expect(mediaPeek()).toBe(undefined);
    expect(Boolean(doc.querySelector("[data-session-peek]"))).toBe(true);
    expect(commands("media_revoke_source").length).toBe(1);

    await openAttachment(path);
    expect(identity()).toBe("photo.png");
    await act(async () => {
      closeTopPeek();
    });
    await settle();
    expect(mediaPeek()).toBe(undefined);
    expect(Boolean(doc.querySelector("[data-session-peek]"))).toBe(true);
    expect(commands("media_revoke_source").length).toBe(2);

    await dom.render(null);
    clearNativeMocks();
    await dom.dispose();
  });
}
