import { useState, type ReactNode } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import {
  chooseStandaloneArchive,
  type SshInstallOffer,
} from "../api/machine-api";

export function MachineInstallConsent({
  offer,
  version,
  notice,
  children,
  onApprove,
  onCancel,
}: {
  offer: SshInstallOffer;
  version: string;
  notice: string | null;
  children: ReactNode;
  onApprove: (archive: string) => void;
  onCancel: () => void;
}) {
  const [archive, setArchive] = useState<string | null>(null);
  const [selecting, setSelecting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function chooseArchive() {
    setSelecting(true);
    setError(null);
    try {
      const selected = await chooseStandaloneArchive();
      if (selected) setArchive(selected);
    } catch (reason) {
      setError(String(reason));
    } finally {
      setSelecting(false);
    }
  }

  return (
    <div className="flex flex-col min-h-0 gap-4">
      <div className="overflow-y-auto min-h-0 grid gap-4">
        {children}
        <div className="grid gap-2 text-sm">
          <h3 className="font-medium">
            {offer === "install"
              ? m.settings_machines_install_consent({ version })
              : m.settings_machines_update_consent({ version })}
          </h3>
          <p>{m.settings_machines_install_location()}</p>
          <p>{m.settings_machines_install_changes()}</p>
          {offer === "update" && <p>{m.settings_machines_update_waits()}</p>}
        </div>
        <div className="grid gap-2">
          <Button
            variant="outline"
            disabled={selecting}
            onClick={() => void chooseArchive()}
          >
            {m.settings_machines_choose_archive()}
          </Button>
          <p className="text-sm text-muted-foreground wrap-break-word">
            {archive ?? m.settings_machines_archive_required()}
          </p>
          {(error || notice) && (
            <p
              role="alert"
              className="text-sm text-destructive wrap-break-word whitespace-pre-wrap"
            >
              {error || notice}
            </p>
          )}
        </div>
      </div>
      <DialogFooter>
        <Button variant="outline" onClick={onCancel}>
          {m.settings_cancel()}
        </Button>
        <Button
          disabled={!archive || selecting}
          onClick={() => archive && onApprove(archive)}
        >
          {offer === "install"
            ? m.settings_machines_install_action()
            : m.settings_machines_update_action()}
        </Button>
      </DialogFooter>
    </div>
  );
}
