import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import {
  setActiveCopySession,
  setActiveHostOwnedProject,
} from "@/platform/runtime/copy-address";
import { RuntimeCreationNeedsCheck } from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import {
  captureManagedImportCopy,
  importManagedAttachment,
  requireManagedImportCapability,
} from "./attachments-api";

function installWindow() {
  const previous = globalThis.window;
  const dom = new JSDOM("", { url: "http://localhost/" });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  return () => {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previous,
    });
    dom.window.close();
  };
}

test("copy retirement does not discard an accepted import key or replay its bytes", async () => {
  const restore = installWindow();
  const project = 'svode-remote:["machine","project-a"]';
  const destination = {
    projectPath: project,
    spaceId: null,
    contentPath: "Plan.md",
    sourcePath: "/device/guide.pdf",
  };
  const key = { instanceId: "instance", key: "operation" };
  const completed = {
    contentPath: "Plan/README.md",
    attachmentPath: "Plan/guide.pdf",
    markdownUrl: "guide.pdf",
    coverPath: "Plan/guide.pdf",
    fileName: "guide.pdf",
    mime: "application/pdf",
    sizeBytes: 16,
    changedPaths: ["Plan/guide.pdf"],
  };
  let accept: () => void = () => undefined;
  let rejectReply: (reason: unknown) => void = () => undefined;
  const admitted = new Promise<void>((resolve) => {
    accept = resolve;
  });
  const requests: unknown[] = [];
  setActiveCopySession(17);
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = (args as { request: { type: string } }).request;
      if (request.type === "project_connection_status")
        return { phase: "connected", capabilities: ["attachment_import"] };
      requests.push(args);
      if (request.type === "managed_attachment_import") {
        accept();
        return new Promise((_, reject) => {
          rejectReply = reject;
        });
      }
      if (request.type === "check_attachment_import") return completed;
      throw new Error(request.type);
    },
    { rawRuntimeRequests: true },
  );
  try {
    const original = importManagedAttachment({
      ...destination,
      copySession: captureManagedImportCopy(project),
    });
    await admitted;
    setActiveCopySession(18);
    rejectReply({ class: "creation_outcome_unknown", key });
    let recovery: RuntimeCreationNeedsCheck | undefined;
    try {
      await original;
    } catch (error) {
      if (error instanceof RuntimeCreationNeedsCheck) recovery = error;
      else throw error;
    }
    expect(recovery).toBeDefined();
    expect(await recovery!.check()).toEqual(completed);
    expect(requests).toEqual([
      {
        request: {
          type: "managed_attachment_import",
          params: { ...destination, operationId: expect.any(String) },
        },
        copySession: 17,
        recipient: "source",
      },
      {
        request: { type: "check_attachment_import", projectPath: project, key },
      },
    ]);
  } finally {
    setActiveCopySession(undefined);
    restore();
  }
});

test("unstructured local IPC loss checks the original operation UUID, not a new upload", async () => {
  const restore = installWindow();
  const projectPath = "/original/local-project";
  const input = {
    projectPath,
    spaceId: null,
    contentPath: "Plan.md",
    sourcePath: "/device/guide.pdf",
  };
  const completed = {
    contentPath: "Plan/README.md",
    attachmentPath: "Plan/guide.pdf",
    markdownUrl: "guide.pdf",
    coverPath: "Plan/guide.pdf",
    fileName: "guide.pdf",
    mime: "application/pdf",
    sizeBytes: 16,
    changedPaths: ["Plan/guide.pdf"],
  };
  let issuedId: string | undefined;
  const mutations: string[] = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = (
        args as {
          request: {
            type: string;
            params?: { operationId: string };
            operationId?: string;
            projectPath?: string;
          };
        }
      ).request;
      if (request.type === "managed_attachment_import") {
        issuedId = request.params?.operationId;
        mutations.push(request.type);
        throw new Error("IPC reply lost after publish");
      }
      if (request.type === "check_attachment_import") {
        expect(request.projectPath).toBe(projectPath);
        expect(request.operationId).toBe(issuedId);
        return completed;
      }
      throw new Error(request.type);
    },
    { rawRuntimeRequests: true },
  );
  try {
    let recovery: RuntimeCreationNeedsCheck | undefined;
    try {
      await importManagedAttachment(input);
    } catch (error) {
      if (error instanceof RuntimeCreationNeedsCheck) recovery = error;
      else throw error;
    }
    expect(issuedId).toBeTruthy();
    expect(recovery).toBeDefined();
    expect(await recovery!.check()).toEqual(completed);
    expect(mutations).toEqual(["managed_attachment_import"]);
  } finally {
    restore();
  }
});

test("cancellation addresses only the original admitted import UUID and awaits its outcome", async () => {
  const restore = installWindow();
  let issuedId: string | undefined;
  const controller = new AbortController();
  const projectPath = "/original/project";
  let resolvePublish: (value: unknown) => void = () => {};
  let admitted: () => void = () => {};
  const started = new Promise<void>((resolve) => {
    admitted = resolve;
  });
  const completed = {
    contentPath: "Plan/README.md",
    attachmentPath: "Plan/guide.pdf",
    markdownUrl: "guide.pdf",
    coverPath: "Plan/guide.pdf",
    fileName: "guide.pdf",
    mime: "application/pdf",
    sizeBytes: 16,
    changedPaths: ["Plan/guide.pdf"],
  };
  const calls: string[] = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = (
        args as {
          request: {
            type: string;
            params?: { operationId: string };
            operationId?: string;
            projectPath?: string;
          };
        }
      ).request;
      calls.push(request.type);
      if (request.type === "managed_attachment_import") {
        issuedId = request.params?.operationId;
        return new Promise((resolve) => {
          resolvePublish = resolve;
          admitted();
        });
      }
      if (request.type === "cancel_attachment_import") {
        expect(request.operationId).toBe(issuedId);
        expect(request.projectPath).toBe(projectPath);
        // Cancellation can race an already published result; it cannot undo it.
        resolvePublish(completed);
        return null;
      }
      throw new Error(request.type);
    },
    { rawRuntimeRequests: true },
  );
  try {
    const result = importManagedAttachment({
      projectPath,
      spaceId: null,
      contentPath: "Plan.md",
      sourcePath: "/device/guide.pdf",
      signal: controller.signal,
    });
    await started;
    controller.abort();
    expect(await result).toEqual(completed);
    expect(calls).toEqual([
      "managed_attachment_import",
      "cancel_attachment_import",
    ]);
  } finally {
    restore();
  }
});

test("a prepared native project uses the real host capability gate without becoming a remote copy", async () => {
  const restore = installWindow();
  const projectPath = "/native/project";
  const input = {
    projectPath,
    spaceId: null,
    contentPath: "Plan.md",
    sourcePath: "/device/guide.pdf",
  };
  const completed = {
    contentPath: "Plan/README.md",
    attachmentPath: "Plan/guide.pdf",
    markdownUrl: "guide.pdf",
    coverPath: "Plan/guide.pdf",
    fileName: "guide.pdf",
    mime: "application/pdf",
    sizeBytes: 16,
    changedPaths: ["Plan/guide.pdf"],
  };
  let status: { phase: string; capabilities?: string[] } | null = null;
  let preflights = 0;
  const mutations: unknown[] = [];
  setActiveHostOwnedProject(projectPath);
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = (
        args as { request: { type: string; projectPath?: string } }
      ).request;
      if (request.type === "project_connection_status") {
        expect(request.projectPath).toBe(projectPath);
        preflights += 1;
        return status;
      }
      expect(request.type).toBe("managed_attachment_import");
      mutations.push(args);
      return completed;
    },
    { rawRuntimeRequests: true },
  );
  try {
    // Both the initial preparatory check (before a picker opens) and the
    // actual byte import reject a missing/stopped/missing-capability host.
    for (const unavailable of [
      null,
      { phase: "runtimeStopped", capabilities: ["attachment_import"] },
      { phase: "connected", capabilities: [] },
    ]) {
      status = unavailable;
      const reason =
        unavailable?.phase === "connected"
          ? m.runtime_error_capability_unavailable()
          : m.runtime_error_connection_unavailable();
      await expect(requireManagedImportCapability(projectPath)).rejects.toThrow(
        reason,
      );
      await expect(importManagedAttachment(input)).rejects.toThrow(reason);
    }
    expect(mutations).toEqual([]);
    expect(preflights).toBe(6);

    status = { phase: "connected", capabilities: ["attachment_import"] };
    expect(captureManagedImportCopy(projectPath)).toBeUndefined();
    expect(await importManagedAttachment(input)).toEqual(completed);
    expect(mutations).toHaveLength(1);
    expect(mutations[0]).toMatchObject({
      request: { type: "managed_attachment_import", params: input },
    });
    expect(mutations[0]).not.toHaveProperty("copySession");

    // Compatibility embedded placement remains unchanged until the cutover.
    setActiveHostOwnedProject(undefined);
    status = null;
    expect(await importManagedAttachment(input)).toEqual(completed);
    expect(preflights).toBe(7);
    expect(mutations).toHaveLength(2);
  } finally {
    setActiveHostOwnedProject(undefined);
    restore();
  }
});
