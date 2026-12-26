import { useCallback, useLayoutEffect, useRef } from "react";
import { toast } from "sonner";
import { create } from "zustand";
import * as m from "@/paraglide/messages.js";
import {
  confirmRuntimeCreation,
  RuntimeCreationUnconfirmed,
} from "@/features/runtime-connection/recovery";
import {
  getRootOpeningEpoch,
  hasPendingRootEntry,
  getSpaceSnapshot,
  registerRootSpace,
  type SpaceInfo,
} from "@/features/space";
import { isGitAuthRequiredError } from "@/features/git";
import { getRootProjectErrorDescription } from "../lib/root-project-errors";

interface Pending {
  status: "sending" | "checking" | "running" | "unknown";
  check?: () => Promise<void>;
}

// The sidebar, empty Home and project switcher share a WebView. Keep the
// read action available across dialog unmounts and dismissed notifications.
const usePending = create<{ paths: Map<string, Pending> }>(() => ({
  paths: new Map(),
}));
let latest: object | undefined;

export function leaveProjectCreation() {
  latest = undefined;
}

export function projectCheckLabel(status?: Pending["status"]) {
  switch (status) {
    case "checking":
      return m.home_provision_check_label();
    case "unknown":
      return m.home_provision_unknown_label();
    case "running":
      return m.home_provision_running_label();
  }
}

export function useProjectCheck(path: string) {
  return usePending((state) => state.paths.get(path.trim()));
}

function publish(path: string, value?: Pending) {
  const paths = new Map(usePending.getState().paths);
  if (value) paths.set(path, value);
  else paths.delete(path);
  usePending.setState({ paths });
}

export function useHomeProvisioning() {
  const intent = useRef<object | undefined>(undefined);
  useLayoutEffect(
    () => () => {
      intent.current = undefined;
    },
    [],
  );

  const provision = useCallback(
    async (input: {
      path: string;
      name: string;
      kind: "create" | "clone";
      start: () => Promise<SpaceInfo>;
      open: (id: string) => Promise<boolean | void>;
      settled?: () => void;
    }) => {
      const { name } = input;
      const path = input.path.trim();
      const pending = usePending.getState().paths.get(path);
      if (pending) {
        await pending.check?.();
        return false;
      }
      const token = {};
      let blurred = false;
      const blur = () => {
        blurred = true;
      };
      latest = intent.current = token;
      const opening = getRootOpeningEpoch();
      const active = getSpaceSnapshot().activeRootId;
      const current = () =>
        latest === token &&
        intent.current === token &&
        !hasPendingRootEntry() &&
        opening === getRootOpeningEpoch() &&
        active === getSpaceSnapshot().activeRootId;
      const confirmed = m.home_provision_confirmed({ name });
      const refused = (error: unknown) =>
        input.kind === "clone" && isGitAuthRequiredError(error)
          ? m.home_provision_auth({ name })
          : (getRootProjectErrorDescription(error) ?? m.toast_error());
      const finish = () => {
        publish(path);
        input.settled?.();
      };
      publish(path, { status: "sending" });
      let checked = false;
      let project: SpaceInfo;
      window.addEventListener("blur", blur);
      try {
        project = await confirmRuntimeCreation(input.start(), {
          checking: m.home_provision_checking({ name }),
          description: path,
          running: m.home_provision_running({ name }),
          unknown: m.home_provision_unknown({ name }),
          confirmed,
          refused,
          onChecking() {
            checked = true;
            publish(path, { status: "checking" });
          },
          onPending(check, running) {
            publish(path, { status: running ? "running" : "unknown", check });
          },
          afterLateConfirmation: () => getSpaceSnapshot().refreshRootSpaces(),
          onLateSettled: finish,
        });
      } catch (error) {
        if (error instanceof RuntimeCreationUnconfirmed) {
          if (!usePending.getState().paths.get(path)?.check) finish();
          return false;
        }
        publish(path);
        // Clone credentials require the refusal receipt on the original
        // connection. Readback on a new channel cannot mint that receipt.
        const checkedAuth =
          checked && input.kind === "clone" && isGitAuthRequiredError(error);
        if (!checkedAuth && current() && (input.kind === "clone" || !blurred))
          throw error;
        input.settled?.();
        toast.error(refused(error));
        return false;
      } finally {
        window.removeEventListener("blur", blur);
      }
      finish();
      if (!current() || blurred) {
        await getSpaceSnapshot().refreshRootSpaces();
        if (checked || input.kind === "clone") toast.success(confirmed);
        return false;
      }
      // A direct create already published its snapshot in the Space store.
      if (checked || input.kind === "clone") registerRootSpace(project);
      if (checked) toast.success(confirmed);
      try {
        await input.open(project.id);
      } catch (error) {
        toast.error(m.home_open_project_error(), {
          description: getRootProjectErrorDescription(error),
        });
      }
      return latest === token;
    },
    [],
  );

  return provision;
}
