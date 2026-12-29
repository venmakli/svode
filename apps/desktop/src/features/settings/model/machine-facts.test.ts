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
  guaranteeAction,
  guaranteeCondition,
  lastLogoutLabel,
  machineModeSummary,
  serverIndicatorHint,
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
};

test("a stopped on-demand runtime does not imply a logout guarantee", () => {
  setLocale("en", { reload: false });
  expect(effectiveMode(empty)).toBe("on_demand");
  expect(String(bootStartLabel(empty))).toBe("Does not start");
  expect(String(lastLogoutLabel(empty.guarantees))).toBe("Unknown");
  expect(desiredMode(empty)).toBe("permanent");
});

test("the server check belongs only to installed local Desktops and follows the effective mode", () => {
  const local: MachineReportDto = {
    ...empty,
    localClient: true,
    installation: {
      state: "installed",
      active: { kind: "desktop", version: "0.0.11", sshBridge: true },
      pending: null,
    },
  };
  expect(serverIndicatorHint(local, "unknown")).toBeUndefined();
  expect(
    serverIndicatorHint({ ...local, localClient: false }, "Win32"),
  ).toBeUndefined();
  expect(
    serverIndicatorHint({ ...empty, localClient: true }, "MacIntel"),
  ).toBeUndefined();
  try {
    for (const locale of ["ru", "en"] as const) {
      setLocale(locale, { reload: false });
      const linux = serverIndicatorHint(local, "Linux x86_64");
      expect(linux).toContain("StatusNotifierItem");
      expect(linux).toContain(locale === "ru" ? "подключений" : "connections");
      expect(linux).toContain(
        locale === "ru" ? "без значка" : "without an icon",
      );
      const windows = serverIndicatorHint(local, "Win32");
      expect(windows).toContain(locale === "ru" ? "Пуск" : "Start menu");
      expect(windows).toContain(
        locale === "ru" ? "подключений" : "connections",
      );
      const mac = serverIndicatorHint(
        { ...local, serviceEnabled: true },
        "MacIntel",
      );
      expect(mac).toContain("Finder");
      expect(mac).toContain(locale === "ru" ? "служба" : "service");
      expect(mac).toContain(
        locale === "ru" ? "Проверить сервер Svode" : "Check Svode Server",
      );
      const unknown = serverIndicatorHint(
        { ...local, serviceEnabled: null },
        "MacIntel",
      );
      expect(unknown).toContain(
        locale === "ru" ? "может продолжить" : "may keep running",
      );
    }
  } finally {
    setLocale("en", { reload: false });
  }
});

test("configured service does not promise startup or survival when the OS has not reported them", () => {
  const configured = { ...empty, serviceEnabled: true };
  expect(effectiveMode(configured)).toBe("permanent");
  expect(String(bootStartLabel(configured))).toBe("Unknown");
  expect(String(lastLogoutLabel(configured.guarantees))).toBe("Unknown");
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
  expect(String(lastLogoutLabel(guarantees))).toBe("Unknown");
  expect(String(bootStartLabel(report))).toBe("Unknown");
  expect(
    String(
      bootStartLabel({
        ...report,
        guarantees: { ...guarantees, bootStart: "after_login" },
      }),
    ),
  ).toBe("After user login");
});

test("unverified installations cannot change machine mode", () => {
  expect(
    String(
      machineModeSummary({
        ...empty,
        installation: null,
        serviceEnabled: null,
      }),
    ),
  ).toBe("Unknown");
  expect(desiredMode({ ...empty, installation: null })).toBeNull();
  expect(desiredMode({ ...empty, phase: "connected" })).toBeNull();
  expect(desiredMode({ ...empty, phase: "machineChanged" })).toBeNull();
});

test("Windows task guarantees refer to the OS interactive session, not launchd", () => {
  setLocale("en", { reload: false });
  const guarantees: RuntimeGuaranteesDto = {
    mode: "permanent",
    supervisor: "task_scheduler",
    lastLogout: "no",
    bootStart: "after_login",
    condition: "interactive_session",
    action: "keep_interactive_session",
  };
  expect(String(bootStartLabel({ ...empty, guarantees }))).toBe(
    "After user login",
  );
  expect(String(lastLogoutLabel(guarantees))).toBe("No");
  expect(String(guaranteeCondition(guarantees))).toBe(
    "The Task Scheduler service depends on an interactive Windows user session.",
  );
  expect(String(guaranteeAction(guarantees))).toBe(
    "Leave the Windows user signed in.",
  );
});
