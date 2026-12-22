import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import type { RootEntry, RootEntryResult } from "../model/types";

export function reportRootEntry(entry: RootEntryResult): RootEntry {
  if (typeof entry === "object") {
    toast.error(entry.failureMessage);
    return "failed";
  }
  if (entry === "failed") notifySpaceError();
  return entry;
}

export function notifySpaceError() {
  toast.error(m.toast_error());
}

export function notifyProjectCreated() {
  toast.success(m.toast_project_created());
}

export function notifyProjectDeleted() {
  toast.success(m.toast_project_deleted());
}

export function notifyCreatedSpaceOpenFailure() {
  toast.warning(m.space_create_open());
}

export function notifySpaceCreated() {
  toast.success(m.toast_space_created());
}

export function notifySpaceDeleted() {
  toast.success(m.toast_space_deleted());
}

export function notifyPageCreated() {
  toast.success(m.toast_page_created());
}
