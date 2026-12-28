import { isDrivePath, pathKey } from "@/shared/lib/local-paths";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

/** Match the server's missing-file evidence, never a path inside another error. */
export function isMissingPageFile(
  error: unknown,
  path: string,
  space?: string,
): boolean {
  const message = error instanceof Error ? error.message : error;
  if (typeof message !== "string") return false;
  const missing =
    /^(?:Error: )?(?:File not found|No such file(?: or directory)?|Файл не найден): (.+)$/i.exec(
      message,
    )?.[1];
  if (!missing) return false;
  const relative = path.replaceAll("\\", "/");
  const actual = missing.replaceAll("\\", "/");
  if (actual === relative) return true;
  if (space && !isRemoteCopyKey(space))
    return (
      pathKey(actual) === pathKey(space.replace(/[\\/]$/, "") + "/" + relative)
    );
  // Remote keys and path-only callers do not expose the absolute Space directory.
  return (
    (actual.startsWith("/") || isDrivePath(actual)) &&
    actual.endsWith("/" + relative)
  );
}

export function pageReadRefusal(error: unknown): "denied" | "busy" | null {
  if (!error || typeof error !== "object") return null;
  if ("kind" in error && error.kind === "repository_access_denied")
    return "denied";
  if (!("class" in error)) return null;
  switch (error.class) {
    case "address_denied":
    case "projection_denied":
      return "denied";
    case "transport_busy":
      return "busy";
    default:
      return null;
  }
}
