import { useLayoutEffect, useRef, useState } from "react";
import { toast } from "sonner";
import { getLocale } from "@/paraglide/runtime.js";
import * as m from "@/paraglide/messages.js";
import {
  cancelContentCopy,
  saveContentCopy,
} from "@/platform/content-source/export-api";
import { exportError } from "../api/export-error";

export function useFileExport(capabilityToken: string, filename: string) {
  const [pending, setPending] = useState(false);
  const active = useRef<string | null>(null);
  const generation = useRef(0);
  useLayoutEffect(() => {
    return () => {
      generation.current += 1;
      const id = active.current;
      active.current = null;
      if (id) void cancelContentCopy(id).catch(() => undefined);
    };
  }, [capabilityToken]);

  function cancel() {
    const id = active.current;
    if (id) void cancelContentCopy(id).catch(() => undefined);
  }
  function save() {
    // React's pending state alone cannot prevent duplicate clicks in one frame.
    if (active.current) return;
    const id = crypto.randomUUID();
    active.current = id;
    const admitted = generation.current;
    setPending(true);
    void saveContentCopy({
      capabilityToken,
      filename,
      attemptId: id,
      locale: getLocale(),
    })
      .then(
        (outcome) => {
          if (
            generation.current === admitted &&
            active.current === id &&
            outcome === "saved"
          )
            toast.success(m.file_export_saved());
        },
        (error: unknown) => {
          if (generation.current === admitted && active.current === id)
            toast.error(exportError(error));
        },
      )
      .finally(() => {
        if (generation.current !== admitted || active.current !== id) return;
        active.current = null;
        setPending(false);
      });
  }
  return { pending, save, cancel };
}
