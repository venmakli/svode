import { useState } from "react";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Label } from "@/components/ui/label";
import {
  copyAddress,
  copyChoices,
  copyKey,
  groupForCopy,
  useProjectCopies,
} from "@/features/project-copies";
import { useSpace } from "@/features/space";
import {
  useProjectMachines,
  type SshSavedMachine,
} from "@/features/project-provisioning";
import type {
  ProjectAddress,
  CopyMutation,
} from "@/platform/project-copies/copies-api";
import { getNativeErrorMessage } from "@/platform/native/errors";
import * as m from "@/paraglide/messages.js";
import { AddMachineDialog } from "./add-machine-dialog";

/** Client-only settings; no portable project config is saved here. */
export function ProjectCopiesSection({ projectPath }: { projectPath: string }) {
  const { catalog, loaded, error, refresh, mutate } = useProjectCopies();
  const { rootSpaces, loadRootSpaces } = useSpace();
  const current = rootSpaces.find((project) => project.path === projectPath);
  const origin = current && catalog ? copyAddress(current.id, catalog) : null;
  const group = groupForCopy(catalog, current?.id ?? null);
  const choices =
    origin && catalog && current
      ? copyChoices(catalog, group, current.id, rootSpaces)
      : [];
  const [linkOpen, setLinkOpen] = useState(false);
  const [machine, setMachine] = useState("");
  const [browse, setBrowse] = useState<{
    machine: SshSavedMachine;
    origin: ProjectAddress;
  } | null>(null);
  const [failure, setFailure] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  const machines = useProjectMachines(linkOpen);
  const usedMachines = new Set(
    choices.map((choice) => choice.address.machineId),
  );
  const candidates = catalog
    ? rootSpaces.filter((project) => {
        const address = copyAddress(project.id, catalog);
        return (
          address?.machineId === machine &&
          !usedMachines.has(address.machineId) &&
          !groupForCopy(catalog, project.id) &&
          project.status === "ready"
        );
      })
    : [];
  const selectable = candidates.filter(
    (project) =>
      project.machineName == null ||
      candidates.filter((candidate) => candidate.name === project.name)
        .length === 1,
  );
  const machineOptions = catalog
    ? [
        {
          id: catalog.localMachineId,
          name: m.settings_machines_this_computer(),
        },
        ...machines.map((saved) => saved.machine),
      ].filter((item) => !usedMachines.has(item.id))
    : [];

  async function change(mutation: CopyMutation) {
    if (!origin || pending) return;
    setPending(true);
    setFailure(null);
    try {
      await mutate(origin, mutation);
      if (mutation.kind === "link") setLinkOpen(false);
    } catch (issue) {
      setFailure(getNativeErrorMessage(issue));
    } finally {
      setPending(false);
    }
  }

  return (
    <section
      aria-label={m.project_copies_title()}
      className="flex min-w-0 flex-col gap-3"
    >
      <h4 className="text-sm font-semibold">{m.project_copies_title()}</h4>
      {!loaded && (
        <p className="text-sm text-muted-foreground" role="status">
          {m.project_copies_title()}…
        </p>
      )}
      {error && (
        <div className="flex flex-col items-start gap-2">
          <p role="alert" className="text-sm text-destructive">
            {m.project_copies_failed()}: {error}
          </p>
          <Button size="sm" variant="outline" onClick={() => void refresh()}>
            {m.changes_retry()}
          </Button>
        </div>
      )}
      {choices.map((choice) => (
        <div
          key={choice.key}
          className="flex min-w-0 items-center gap-2 text-sm"
        >
          <div className="min-w-0 flex-1">
            <div className="truncate">{choice.machineName}</div>
            {choice.key === current?.id && (
              <div className="text-xs text-muted-foreground">
                {m.project_copies_current()}
              </div>
            )}
            {choice.project && choice.project.name !== current?.name && (
              <div className="truncate text-xs text-muted-foreground">
                {choice.project.name}
              </div>
            )}
          </div>
          {group && (
            <Button
              size="sm"
              variant="ghost"
              disabled={pending}
              onClick={() =>
                void change({ kind: "unlink", copy: choice.address })
              }
            >
              {m.project_copies_unlink()}
            </Button>
          )}
        </div>
      ))}
      {group && catalog && (
        <div className="flex flex-wrap items-center justify-between gap-2">
          <Label htmlFor="project-copy-home-default">
            {m.project_copies_home_default()}
          </Label>
          <Select
            value={copyKey(group.home, catalog.localMachineId)}
            disabled={pending}
            onValueChange={(key) => {
              const address = choices.find(
                (choice) => choice.key === key,
              )?.address;
              if (address) void change({ kind: "setHome", copy: address });
            }}
          >
            <SelectTrigger
              id="project-copy-home-default"
              className="max-w-full"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectGroup>
                {choices.map((choice) => (
                  <SelectItem key={choice.key} value={choice.key}>
                    {choice.machineName}
                  </SelectItem>
                ))}
              </SelectGroup>
            </SelectContent>
          </Select>
        </div>
      )}
      {failure && !linkOpen && (
        <p role="alert" className="text-sm text-destructive">
          {failure}
        </p>
      )}
      {origin && (
        <Button
          className="self-start"
          size="sm"
          variant="outline"
          disabled={pending}
          onClick={() => {
            setFailure(null);
            setMachine("");
            setLinkOpen(true);
          }}
        >
          {m.project_copies_link()}
        </Button>
      )}
      <Dialog
        open={linkOpen}
        onOpenChange={(open) => {
          if (!pending) setLinkOpen(open);
        }}
      >
        <DialogContent className="flex max-h-[calc(100%-2rem)] flex-col sm:max-w-md">
          <DialogHeader>
            <DialogTitle>{m.project_copies_link()}</DialogTitle>
            <DialogDescription>
              {m.project_copies_choose_machine()}
            </DialogDescription>
          </DialogHeader>
          {machineOptions.length ? (
            <Select
              value={machine}
              onValueChange={setMachine}
              disabled={pending}
            >
              <SelectTrigger
                aria-label={m.project_copies_choose_machine()}
                className="w-full"
              >
                <SelectValue placeholder={m.project_copies_choose_machine()} />
              </SelectTrigger>
              <SelectContent>
                <SelectGroup>
                  {machineOptions.map((item) => (
                    <SelectItem key={item.id} value={item.id}>
                      {item.name}
                    </SelectItem>
                  ))}
                </SelectGroup>
              </SelectContent>
            </Select>
          ) : (
            <p className="text-sm text-muted-foreground">
              {m.project_copies_no_machines()}
            </p>
          )}
          {machine && (
            <div className="flex min-h-0 flex-col gap-2 overflow-y-auto">
              <h4 className="text-sm font-medium">
                {m.project_copies_choose_project()}
              </h4>
              {selectable.map((project) => (
                <Button
                  key={project.id}
                  variant="outline"
                  disabled={pending}
                  className="h-auto justify-start whitespace-normal text-left"
                  onClick={() => {
                    if (!catalog) return;
                    const copy = copyAddress(project.id, catalog);
                    if (copy) void change({ kind: "link", copy });
                  }}
                >
                  <span className="min-w-0">
                    <span className="block">{project.name}</span>
                    {!project.machineName && (
                      <span className="block break-all text-xs text-muted-foreground">
                        {project.path}
                      </span>
                    )}
                  </span>
                </Button>
              ))}
              {!selectable.length && (
                <p className="text-sm text-muted-foreground">
                  {m.project_copies_no_candidates()}
                </p>
              )}
              {machine !== catalog?.localMachineId && origin && (
                <Button
                  variant="outline"
                  disabled={pending}
                  onClick={() => {
                    const saved = machines.find(
                      (item) => item.machine.id === machine,
                    );
                    if (!saved) return;
                    setLinkOpen(false);
                    setBrowse({ machine: saved, origin });
                  }}
                >
                  {m.project_copies_browse()}
                </Button>
              )}
            </div>
          )}
          {failure && (
            <p role="alert" className="text-sm text-destructive">
              {failure}
            </p>
          )}
          <DialogFooter>
            <Button
              variant="outline"
              disabled={pending}
              onClick={() => setLinkOpen(false)}
            >
              {m.settings_cancel()}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      {browse && (
        <AddMachineDialog
          open
          target={{
            savedMachine: browse.machine.machine.id,
            linkOrigin: browse.origin,
          }}
          targetAddress={browse.machine.address}
          onOpenChange={(open) => {
            if (!open) setBrowse(null);
          }}
          onProjectReady={async () => {
            await Promise.all([loadRootSpaces(), refresh()]);
            return true;
          }}
        />
      )}
    </section>
  );
}
