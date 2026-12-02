import { useState, type FormEvent } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import type { SshParticipantProfile } from "../api/machine-api";

export function MachineOwnerProfile({
  machine,
  proposed,
  notice,
  onConfirm,
  onCancel,
}: {
  machine: string;
  proposed: SshParticipantProfile;
  notice: string | null;
  onConfirm: (profile: SshParticipantProfile) => void;
  onCancel: () => void;
}) {
  const [name, setName] = useState(proposed.name);
  const [email, setEmail] = useState(proposed.email);

  function submit(event: FormEvent) {
    event.preventDefault();
    onConfirm({ name: name.trim(), email: email.trim() });
  }

  return (
    <form onSubmit={submit} className="flex min-h-0 flex-col gap-4">
      <div className="grid min-h-0 gap-3 overflow-y-auto">
        <p className="text-sm">
          {m.settings_machines_owner_profile({ machine })}
        </p>
        <Label htmlFor="ssh-owner-name">
          {m.settings_machines_owner_name()}
        </Label>
        <Input
          id="ssh-owner-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          required
          autoFocus
        />
        <Label htmlFor="ssh-owner-email">
          {m.settings_machines_owner_email()}
        </Label>
        <Input
          id="ssh-owner-email"
          type="email"
          value={email}
          onChange={(event) => setEmail(event.target.value)}
          required
        />
        {notice && (
          <p role="alert" className="text-destructive text-sm wrap-break-word">
            {notice}
          </p>
        )}
      </div>
      <DialogFooter>
        <Button variant="outline" type="button" onClick={onCancel}>
          {m.settings_cancel()}
        </Button>
        <Button type="submit" disabled={!name.trim() || !email.trim()}>
          {m.settings_machines_confirm()}
        </Button>
      </DialogFooter>
    </form>
  );
}
