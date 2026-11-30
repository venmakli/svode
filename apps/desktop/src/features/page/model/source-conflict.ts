/**
 * A body draft that could not be written because the Page source changed
 * after the editor read it. The editor owns the draft and the actions; the
 * Page surface presents the choice and keeps navigation from dropping it.
 */
export interface PageSourceConflict {
  /** `reading` until a fresh read of the source gives the baseline to choose against. */
  status: "reading" | "ready" | "read_failed";
  pending: "write" | "load" | null;
  failure: "write" | "load" | "changed_again" | null;
  writeDraft(): void;
  loadFile(): void;
  retryRead(): void;
}

/** A body write whose result can only be checked by reading its source. */
export class UnconfirmedPageBody extends Error {
  constructor(
    readonly path: string,
    readonly check: () => Promise<boolean>,
    cause: unknown,
  ) {
    super("Page body write outcome unknown", { cause });
  }
}

export type PageSourceErrorKind =
  | "source_busy"
  | "source_stale"
  | "operation_outcome_unknown";

export function pageSourceErrorKind(
  error: unknown,
): PageSourceErrorKind | null {
  const value =
    error instanceof Error
      ? ((error as Error & { cause?: unknown }).cause ?? error)
      : error;
  if (!value || typeof value !== "object") return null;
  if ("class" in value && value.class === "operation_outcome_unknown")
    return "operation_outcome_unknown";
  const kind = (value as { kind?: unknown }).kind;
  return kind === "source_busy" || kind === "source_stale" ? kind : null;
}
