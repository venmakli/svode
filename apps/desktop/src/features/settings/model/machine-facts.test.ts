import { expect, test } from "bun:test";
import { setLocale } from "@/paraglide/runtime";
import type {
  MachineReportDto,
  RuntimeGuaranteesDto,
} from "../api/machine-api";
import {
  bootStartLabel,
  desiredMode,
  effectiveMode,
  lastLogoutLabel,
  machineModeSummary,
} from "./machine-facts";

const empty: MachineReportDto = {
  phase: "runtimeStopped",
  diagnostic: null,
  version: "0.0.11",
  compatibility: null,
  guarantees: null,
  lifecycle: null,
  installation: {
    state: "installed",
    active: { kind: "standalone", version: "0.0.11", sshBridge: true },
    pending: null,
  },
  serviceEnabled: false,
  cleanupPending: false,
  connected: false,
  embedded: false,
};

test("a stopped on-demand runtime does not imply a logout guarantee", () => {
  setLocale("en", { reload: false });
  expect(effectiveMode(empty)).toBe("on_demand");
  expect(bootStartLabel(empty)).toBe("Does not start");
  expect(lastLogoutLabel(empty.guarantees)).toBe("Unknown");
  expect(desiredMode(empty)).toBe("permanent");
});

test("configured service does not promise startup or survival when the OS has not reported them", () => {
  const configured = { ...empty, serviceEnabled: true };
  expect(effectiveMode(configured)).toBe("permanent");
  expect(bootStartLabel(configured)).toBe("Unknown");
  expect(lastLogoutLabel(configured.guarantees)).toBe("Unknown");
  expect(desiredMode(configured)).toBe("on_demand");
});

test("last logout and reboot are independent machine facts", () => {
  const guarantees: RuntimeGuaranteesDto = {
    mode: "permanent",
    supervisor: "launchd_background",
    lastLogout: "unknown",
    bootStart: "unknown",
    condition: "background_session",
    action: "connect_explicitly",
  };
  const report = { ...empty, serviceEnabled: true, guarantees };
  expect(lastLogoutLabel(guarantees)).toBe("Unknown");
  expect(bootStartLabel(report)).toBe("Unknown");
  expect(
    bootStartLabel({
      ...report,
      guarantees: { ...guarantees, bootStart: "after_login" },
    }),
  ).toBe("After user login");
});

test("embedded and unverified installations cannot change machine mode", () => {
  expect(
    machineModeSummary({ ...empty, embedded: true, installation: null }),
  ).toBe("Embedded in Desktop");
  expect(
    desiredMode({ ...empty, embedded: true, installation: null }),
  ).toBeNull();
  expect(desiredMode({ ...empty, phase: "connected" })).toBeNull();
  expect(desiredMode({ ...empty, phase: "machineChanged" })).toBeNull();
});
