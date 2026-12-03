import { expect, test } from "bun:test";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import * as m from "@/paraglide/messages.js";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { useMachineProfile } from "../hooks/use-machine-profile";
import {
  MachineProfileSection,
  RemoteAuthorSection,
} from "./participant-profile";
import type { ProfileSnapshot } from "../api/machine-api";

function profile(
  name: string,
  revision: string,
  participantId = "participant-a",
): ProfileSnapshot {
  return {
    participantId,
    revision,
    profile: { name, email: `${name.toLowerCase()}@example.test` },
  };
}

function Harness({
  machineId,
  edit,
}: {
  machineId: string;
  edit: (machineId: string) => void;
}) {
  const state = useMachineProfile(machineId, true);
  return (
    <>
      <RemoteAuthorSection
        machineName={machineId}
        profile={state}
        onEdit={() => edit(machineId)}
      />
      <MachineProfileSection profile={state} />
      <button data-draft onClick={() => state.edit("name", "Draft")} />
      <span data-can-save>{state.canSave ? "ready" : "blocked"}</span>
    </>
  );
}

test("host profile readback, CAS conflict and lost acknowledgement retain draft without retry", async () => {
  const dom = new JSDOM(
    "<!doctype html><html lang=en><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost" },
  );
  const restore = installDomGlobals(dom);
  const root = createRoot(dom.window.document.getElementById("app")!);
  let canonical = profile("Alice", "r1");
  let saveMode: "conflict" | "lost" = "conflict";
  const writes: Record<string, unknown>[] = [];
  const navigation: string[] = [];
  let unreachable = false;
  let resolveOldRead: ((snapshot: ProfileSnapshot) => void) | undefined;
  let holdOldRead = false;
  mockNativeIpc((command, args) => {
    const params = args as Record<string, unknown>;
    if (command === "ssh_read_owner_profile") {
      if (params.machineId === "build-b")
        return profile("Carol", "r21", "participant-b");
      if (unreachable) throw new Error("Disconnected");
      if (holdOldRead)
        return new Promise<ProfileSnapshot>((resolve) => {
          resolveOldRead = resolve;
        });
      return canonical;
    }
    if (command === "ssh_update_owner_profile") {
      writes.push(params);
      if (saveMode === "conflict") return { status: "conflict", canonical };
      canonical = {
        ...canonical,
        revision: "r3",
        profile: params.profile as ProfileSnapshot["profile"],
      };
      throw new Error("Lost reply");
    }
    throw new Error(`Unexpected command: ${command}`);
  });
  const text = () => dom.window.document.body.textContent ?? "";
  const values = () =>
    Array.from(
      dom.window.document.querySelectorAll<HTMLInputElement>("input"),
    ).map((node) => node.value);
  const button = (label: string) =>
    Array.from(
      dom.window.document.querySelectorAll<HTMLButtonElement>("button"),
    ).find((node) => node.textContent === label)!;
  async function click(target: HTMLButtonElement) {
    await act(async () => {
      target.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
  async function render(machine: string) {
    await act(async () => {
      root.render(
        <Harness
          key={machine}
          machineId={machine}
          edit={(id) => navigation.push(id)}
        />,
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
  try {
    await render("build-a");
    expect(text()).toContain(m.settings_profile_source({ machine: "build-a" }));
    expect(text()).toContain("Alice");
    expect(values()).toEqual(["Alice", "alice@example.test"]);
    await click(button(m.settings_profile_edit()));
    expect(navigation).toEqual(["build-a"]);
    await click(
      dom.window.document.querySelector<HTMLButtonElement>("[data-draft]")!,
    );
    expect(values()[0]).toBe("Draft");

    canonical = profile("Bob", "r2");
    await click(button(m.identity_save()));
    expect(writes).toHaveLength(1);
    expect(writes[0]).toMatchObject({
      machineId: "build-a",
      participantId: "participant-a",
      expectedRevision: "r1",
      profile: { name: "Draft", email: "alice@example.test" },
    });
    expect(text()).toContain(m.settings_git_identity_stale_title());
    expect(values()[0]).toBe("Draft");
    expect(button(m.identity_save()).disabled).toBe(true);
    await click(button(m.settings_git_identity_keep_draft()));

    saveMode = "lost";
    await click(button(m.identity_save()));
    expect(writes).toHaveLength(2);
    expect(writes[1]).toMatchObject({ expectedRevision: "r2" });
    expect(text()).toContain("Lost reply");
    expect(values()[0]).toBe("Draft");
    expect(button(m.identity_save()).disabled).toBe(true);

    unreachable = true;
    await click(button(m.settings_profile_check()));
    expect(text()).toContain("Disconnected");
    expect(values()[0]).toBe("Draft");
    expect(writes).toHaveLength(2);
    unreachable = false;
    await click(button(m.settings_profile_check()));
    expect(text()).toContain("Draft");
    expect(text()).not.toContain("Lost reply");
    expect(button(m.identity_save()).disabled).toBe(true);
    expect(writes).toHaveLength(2);

    holdOldRead = true;
    await click(button(m.settings_profile_check()));
    await render("build-b");
    expect(text()).toContain(m.settings_profile_source({ machine: "build-b" }));
    expect(values()).toEqual(["Carol", "carol@example.test"]);
    await act(async () => {
      resolveOldRead?.(canonical);
    });
    expect(values()).toEqual(["Carol", "carol@example.test"]);
  } finally {
    await act(async () => root.unmount());
    clearNativeMocks();
    restore();
    dom.window.close();
  }
});

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    CustomEvent: dom.window.CustomEvent,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    Node: dom.window.Node,
    document: dom.window.document,
    navigator: dom.window.navigator,
    window: dom.window,
  };
  const previous = new Map<string, PropertyDescriptor | undefined>();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
  return () => {
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  };
}
