import * as m from "@/paraglide/messages.js";
import { Alert, AlertDescription } from "@/components/ui/alert";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { ShortcutGroup } from "@/shared/lib/shortcut-description";
import type { SettingsLeaveGuard } from "../model/settings-destination";
import { useAppSettingsAbout } from "../hooks/use-app-settings-about";
import { useAppSettingsAppearance } from "../hooks/use-app-settings-appearance";
import { useGlobalIdentitySettings } from "../hooks/use-global-identity-settings";
import type { AppSettingsSection } from "../model";
import {
  AppAboutSection,
  AppAppearanceSection,
  AppGitIdentitySection,
} from "./app-settings-sections";
import { AppShortcutsSection } from "./app-shortcuts-section";
import { GlobalVariablesSection } from "./app-variables-section";
import { MachinesSection } from "./machines-section";
import { ProvidersSection } from "./providers-section";
import { VoiceInputGroup } from "./voice-input-group";

export function AppSettingsContent({
  section,
  projectPath,
  machineId,
  machineRequest,
  focusProfile,
  shortcutGroups,
  registerLeaveGuard,
  onProjectReady,
}: {
  section: AppSettingsSection;
  onProjectReady: (key: string) => Promise<boolean>;
  projectPath?: string;
  machineId?: string;
  machineRequest?: object;
  focusProfile?: boolean;
  shortcutGroups: readonly ShortcutGroup[];
  registerLeaveGuard: (guard: SettingsLeaveGuard) => () => void;
}) {
  const appearanceSettings = useAppSettingsAppearance();
  const aboutSettings = useAppSettingsAbout();
  return (
    <>
      {section === "git-identity" && <GlobalIdentitySettingsContent />}
      {section === "appearance" && (
        <AppAppearanceSection settings={appearanceSettings} />
      )}
      {section === "variables" && (
        <GlobalVariablesHost
          projectPath={projectPath}
          registerLeaveGuard={registerLeaveGuard}
        />
      )}
      {section === "providers" && (
        <ProvidersSection projectPath={projectPath} />
      )}
      {section === "machines" && (
        <MachinesSection
          focusMachineId={machineId}
          focusRequest={machineRequest}
          focusProfile={focusProfile}
          onProjectReady={onProjectReady}
          registerLeaveGuard={registerLeaveGuard}
        />
      )}
      {section === "sessions" && <VoiceInputGroup />}
      {section === "shortcuts" && (
        <AppShortcutsSection groups={shortcutGroups} />
      )}
      {section === "about" && <AppAboutSection {...aboutSettings} />}
    </>
  );
}

function GlobalIdentitySettingsContent() {
  const settings = useGlobalIdentitySettings(true);
  return <AppGitIdentitySection settings={settings} />;
}

function GlobalVariablesHost({
  projectPath,
  registerLeaveGuard,
}: {
  projectPath?: string;
  registerLeaveGuard: (guard: SettingsLeaveGuard) => () => void;
}) {
  const remote = isRemoteCopyKey(projectPath);
  const { status } = useProjectConnection(
    remote ? (projectPath ?? null) : null,
  );
  const blocked = remote
    ? !projectRuntimeAvailable(status)
      ? m.runtime_error_connection_unavailable()
      : status?.capabilities?.includes("variables") === false
        ? m.runtime_error_capability_unavailable()
        : null
    : null;
  if (blocked)
    return (
      <Alert>
        <AlertDescription>{blocked}</AlertDescription>
      </Alert>
    );
  return (
    <>
      {remote && (
        <Alert>
          <AlertDescription>
            {m.settings_runtime_host({
              machine:
                status?.machineName ?? m.runtime_connection_remote_machine(),
            })}
          </AlertDescription>
        </Alert>
      )}
      <GlobalVariablesSection
        key={projectPath}
        registerLeaveGuard={registerLeaveGuard}
      />
    </>
  );
}
