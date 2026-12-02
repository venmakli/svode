import { useState, type FormEvent, type ReactNode } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { EmojiPicker } from "@/components/ui/emoji-picker";
import { DialogFooter } from "@/components/ui/dialog";
import type { ProjectProvisionRequest } from "@/platform/ssh/inspection-api";
import {
  isProjectCloneUrlValid,
  projectCloneTargetPath,
} from "../model/project-clone";

/** The same host-path form is used from Home and the authenticated machine
 * selection step. Its paths are input text, not device folder handles. */
export function RemoteProjectForm({
  kind,
  initial,
  machine,
  before,
  notice,
  onSubmit,
  onCancel,
}: {
  kind: ProjectProvisionRequest["kind"];
  initial?: ProjectProvisionRequest;
  machine: string;
  before?: ReactNode;
  notice?: string | null;
  onSubmit: (request: ProjectProvisionRequest) => void;
  onCancel: () => void;
}) {
  const create = initial?.kind === "create" ? initial : null;
  const clone = initial?.kind === "clone" ? initial : null;
  const [name, setName] = useState(create?.name ?? "");
  const [icon, setIcon] = useState(create?.icon ?? "📁");
  const [description, setDescription] = useState(create?.description ?? "");
  const [folder, setFolder] = useState(
    create?.path ??
      (clone
        ? clone.targetPath.slice(0, clone.targetPath.lastIndexOf("/")) || "/"
        : ""),
  );
  const [url, setUrl] = useState(clone?.url ?? "");
  const path = folder.trim();
  const validPath = path.startsWith("/");
  const trimmedUrl = url.trim();
  const validUrl = isProjectCloneUrlValid(trimmedUrl);
  const target =
    kind === "clone" && validPath
      ? projectCloneTargetPath(
          path.replace(/\/+$/, "") || "/",
          trimmedUrl,
        ).replace(/^\/\//, "/")
      : "";
  const valid =
    validPath && (kind === "create" ? !!name.trim() : validUrl && !!target);
  function submit(event: FormEvent) {
    event.preventDefault();
    if (!valid) return;
    onSubmit(
      kind === "create"
        ? {
            kind,
            name: name.trim(),
            icon,
            description: description.trim() || null,
            path,
          }
        : { kind, url: trimmedUrl, targetPath: target },
    );
  }
  return (
    <form onSubmit={submit} className="flex min-h-0 flex-col gap-4">
      <div className="grid gap-3 min-h-0 overflow-y-auto">
        {before}
        <p className="text-sm text-muted-foreground">
          {m.project_machine_on_host({ machine })}
        </p>
        {kind === "create" ? (
          <>
            <Label htmlFor="remote-project-name">
              {m.project_name_label()}
            </Label>
            <div className="flex gap-2">
              <EmojiPicker value={icon} onChange={setIcon} size="sm" />
              <Input
                id="remote-project-name"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder={m.project_name_placeholder()}
                autoFocus
              />
            </div>
          </>
        ) : (
          <>
            <Label htmlFor="remote-project-url">
              {m.home_clone_url_label()}
            </Label>
            <Input
              id="remote-project-url"
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder={m.home_clone_url_placeholder()}
              autoFocus
            />
            {trimmedUrl && !validUrl && (
              <p className="text-xs text-destructive">
                {m.git_clone_url_invalid()}
              </p>
            )}
          </>
        )}
        <Label htmlFor="remote-project-folder">
          {kind === "create"
            ? m.project_folder_label()
            : m.home_clone_target_label()}
        </Label>
        <Input
          id="remote-project-folder"
          value={folder}
          onChange={(e) => setFolder(e.target.value)}
          placeholder="/home/user/project"
        />
        {path && !validPath && (
          <p className="text-xs text-destructive">
            {m.project_machine_absolute_path()}
          </p>
        )}
        {kind === "clone" && target && (
          <p className="text-xs text-muted-foreground wrap-break-word">
            → {target}
          </p>
        )}
        {kind === "create" && (
          <>
            <Label htmlFor="remote-project-description">
              {m.project_description_label()}
            </Label>
            <Textarea
              id="remote-project-description"
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              placeholder={m.project_description_placeholder()}
              rows={3}
            />
          </>
        )}
        {notice && (
          <p role="alert" className="text-sm text-destructive wrap-break-word">
            {notice}
          </p>
        )}
      </div>
      <DialogFooter>
        <Button type="button" variant="outline" onClick={onCancel}>
          {m.project_cancel()}
        </Button>
        <Button type="submit" disabled={!valid}>
          {kind === "create" ? m.project_create() : m.home_clone_action()}
        </Button>
      </DialogFooter>
    </form>
  );
}
