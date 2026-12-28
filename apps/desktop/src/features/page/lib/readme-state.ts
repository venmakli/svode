export { isMissingPageFile as isReadmeMissingError } from "@/platform/pages/read-error";

export function humanizeOwnerPath(path: string) {
  const segment = path === "." ? "" : (path.split("/").pop() ?? path);
  return segment.replace(/[-_]+/g, " ").trim() || "README";
}
