import type { ShortcutGroup } from "@/shared/lib/shortcut-description";
import { useState } from "react";
import * as m from "@/paraglide/messages.js";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@/components/ui/dialog";
import { SidebarProvider } from "@/components/ui/sidebar";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { useSpace } from "@/features/space";
import type { SettingsDestination } from "../model/settings-destination";
import { useSettingsNavigation } from "../hooks/use-settings-navigation";
import { AppSettingsContent } from "./app-settings-content";
import { APP_SETTINGS_NAV_ITEMS } from "./app-settings-navigation";
import { ProjectSettingsContent } from "./project-settings-content";
import { getProjectSettingsNavItems } from "./project-settings-navigation";
import { SettingsPage } from "./settings-layout";
import {
  SettingsNavigation,
  type SettingsNavigationGroup,
} from "./settings-navigation";

export function SettingsDialog({
  destination: request,
  shortcutGroups,
  onClose,
  onProjectReady,
}: {
  destination: SettingsDestination;
  shortcutGroups: readonly ShortcutGroup[];
  onClose: () => void;
  onProjectReady: (key: string) => Promise<boolean>;
}) {
  const { activeRootPath, spaces } = useSpace();
  const { destination, navigate, close, registerLeaveGuard, pendingServer } =
    useSettingsNavigation(request, onClose);
  const [returnFocus] = useState(() =>
    document.activeElement instanceof HTMLElement
      ? document.activeElement
      : null,
  );
  const projectItems = getProjectSettingsNavItems();
  const groups: SettingsNavigationGroup[] = [
    {
      label: "Svode",
      items: APP_SETTINGS_NAV_ITEMS.map((item) => ({
        label: item.label(),
        icon: item.icon,
        destination: { scope: "app", section: item.key },
      })),
    },
  ];
  if (activeRootPath)
    groups.push({
      label: m.settings_project_label(),
      items: projectItems.map((item) => ({
        label: item.label,
        icon: item.icon,
        destination: {
          scope: "project",
          spacePath: activeRootPath,
          section: item.key,
        },
      })),
    });
  const validProjectTarget =
    destination.scope === "project" &&
    activeRootPath &&
    (destination.spacePath === activeRootPath ||
      spaces.some((space) => space.path === destination.spacePath)) &&
    projectItems.some((item) => item.key === destination.section);
  const appSection =
    destination.scope === "app" &&
    APP_SETTINGS_NAV_ITEMS.some((item) => item.key === destination.section)
      ? destination.section
      : "git-identity";

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <DialogContent
        className="flex h-[90dvh] w-[90vw] max-w-none flex-col overflow-hidden p-0 sm:max-w-none"
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          const target =
            returnFocus?.isConnected && returnFocus !== document.body
              ? returnFocus
              : document.querySelector<HTMLElement>(
                  "[data-settings-return-focus]",
                );
          target?.focus();
        }}
      >
        <DialogTitle className="sr-only">{m.settings_title()}</DialogTitle>
        <DialogDescription className="sr-only">
          {m.settings_title()}
        </DialogDescription>
        {pendingServer && (
          <p role="status" className="px-4 pt-3 pr-12 text-sm">
            {m.settings_machines_finish_editing()}
          </p>
        )}
        <SidebarProvider
          className="min-h-0 min-w-0 max-w-full flex-1 flex-col items-stretch overflow-hidden md:flex-row"
          style={{ minHeight: 0 }}
        >
          <SettingsNavigation
            groups={groups}
            destination={destination}
            onNavigate={navigate}
          />
          {destination.scope === "app" ? (
            <SettingsPage
              title={
                APP_SETTINGS_NAV_ITEMS.find(
                  (item) => item.key === appSection,
                )?.label() ?? ""
              }
            >
              <AppSettingsContent
                shortcutGroups={shortcutGroups}
                registerLeaveGuard={registerLeaveGuard}
                section={appSection}
                projectPath={activeRootPath ?? undefined}
                machineId={destination.machineId}
                machineRequest={
                  destination === request || destination.machineId
                    ? destination
                    : undefined
                }
                focusProfile={destination.focusProfile}
                onProjectReady={onProjectReady}
              />
            </SettingsPage>
          ) : validProjectTarget ? (
            <SettingsPage
              title={
                projectItems.find((item) => item.key === destination.section)
                  ?.label ?? ""
              }
            >
              <ProjectSettingsContent
                key={activeRootPath}
                destination={destination}
                onEditMachineProfile={(machineId) =>
                  navigate({
                    scope: "app",
                    section: "machines",
                    machineId,
                    focusProfile: true,
                  })
                }
                registerLeaveGuard={registerLeaveGuard}
              />
            </SettingsPage>
          ) : (
            <div className="min-w-0 flex-1 p-4 pr-12">
              <Alert>
                <AlertDescription>
                  {m.settings_owner_unavailable()}
                </AlertDescription>
              </Alert>
            </div>
          )}
        </SidebarProvider>
      </DialogContent>
    </Dialog>
  );
}
