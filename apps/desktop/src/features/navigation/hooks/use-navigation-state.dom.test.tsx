import { expect, test } from "bun:test";
import { act } from "react";
import { useStore } from "zustand";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import { useProjectNavigationStore } from "./use-navigation-state";

function HomeProject({ path }: { path: string }) {
  const store = useProjectNavigationStore(path);
  const first = useStore(store, (state) => state.pinned[0]);
  return <span>{first?.title}</span>;
}

test("Home navigation reads after Project interest and releases superseded interests", async () => {
  const dom = await createTestDom();
  const firstProject = "/first";
  const selectedProject = "/selected";
  const firstInterest = Promise.withResolvers<void>();
  const selectedInterest = Promise.withResolvers<void>();
  const reads: string[] = [];
  const interests: Array<[project: string, enabled: boolean]> = [];
  let title = "Before move";
  let deliver: ((message: unknown) => void) | undefined;

  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel, connectionId } = args as {
        request:
          | { type: "connect_signals" }
          | {
              type: "set_signal_interest";
              scope: { kind: string; project: string };
              enabled: boolean;
            }
          | {
              type: "call";
              operation: string;
              params: { projectPath: string };
            };
        channel?: { onmessage: (message: unknown) => void };
        connectionId?: number;
      };
      if (request.type === "connect_signals") {
        deliver = channel?.onmessage;
        return 49;
      }
      if (request.type === "set_signal_interest") {
        expect(connectionId).toBe(49);
        expect(request.scope.kind).toBe("project");
        const { project } = request.scope;
        interests.push([project, request.enabled]);
        if (!request.enabled) return null;
        return project === firstProject
          ? firstInterest.promise
          : selectedInterest.promise;
      }
      expect(request.operation).toBe("navigation_read");
      reads.push(request.params.projectPath);
      return {
        pinned: [{ key: { kind: "page", path: "Note.md" }, title }],
        kept: [],
      };
    },
    { rawRuntimeRequests: true },
  );

  const changed = (projectPath: string) =>
    deliver?.({ name: "navigation:changed", payload: { projectPath } });

  try {
    await dom.render(<HomeProject path={firstProject} />);
    expect(interests).toEqual([[firstProject, true]]);
    expect(reads).toEqual([]);

    await dom.render(<HomeProject path={selectedProject} />);
    expect(interests).toEqual([
      [firstProject, true],
      [selectedProject, true],
    ]);
    expect(reads).toEqual([]);

    await act(async () => firstInterest.resolve());
    expect(interests.at(-1)).toEqual([firstProject, false]);
    expect(reads).toEqual([]);

    await act(async () => selectedInterest.resolve());
    expect(reads).toEqual([selectedProject]);
    expect(dom.document.querySelector("span")?.textContent).toBe("Before move");

    title = "After move";
    await act(async () => changed(firstProject));
    expect(reads).toEqual([selectedProject]);
    await act(async () => changed(selectedProject));
    expect(reads).toEqual([selectedProject, selectedProject]);
    expect(dom.document.querySelector("span")?.textContent).toBe("After move");

    await dom.render(null);
    expect(interests.at(-1)).toEqual([selectedProject, false]);
    await act(async () => changed(selectedProject));
    expect(reads).toHaveLength(2);
  } finally {
    firstInterest.resolve();
    selectedInterest.resolve();
    await dom.render(null);
    clearNativeMocks();
    await dom.dispose();
  }
});
