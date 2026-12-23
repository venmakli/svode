import { useCallback, useEffect } from "react";
import { useShellStore } from "@/app/shell/model";
import { registerRepositorySettingsOpener } from "@/features/git/app-shell";
import { useRootProjectNavigation } from "@/features/home";
import { passNavigationGuards } from "@/app/shell/navigation-guards";
import { SettingsDialog } from "@/features/settings";
import { watchServerSettingsRequests } from "@/platform/native/window";
import { registerVoiceSettingsOpener } from "@/features/voice-input";

import { settingsShortcutGroups } from "./settings-shortcuts";

export function SettingsDialogs() {
  const {
    settingsDestination,
    closeSettings,
    openAppSettings,
    openSpaceSettings,
  } = useShellStore();
  const onRootOpened = useCallback(() => {
    useShellStore.getState().openContentSurface();
  }, []);
  const { openPreparedRemoteCopy } = useRootProjectNavigation({
    beforeRootOpen: passNavigationGuards,
    onRootOpened,
  });
  useEffect(
    () =>
      registerRepositorySettingsOpener((settingsPath) =>
        openSpaceSettings(settingsPath, "git"),
      ),
    [openSpaceSettings],
  );
  useEffect(
    () => registerVoiceSettingsOpener(() => openAppSettings("sessions")),
    [openAppSettings],
  );
  useEffect(
    () => watchServerSettingsRequests(() => openAppSettings("machines")),
    [openAppSettings],
  );
  return settingsDestination ? (
    <SettingsDialog
      shortcutGroups={settingsShortcutGroups}
      destination={settingsDestination}
      onClose={closeSettings}
      onProjectReady={openPreparedRemoteCopy}
    />
  ) : null;
}
