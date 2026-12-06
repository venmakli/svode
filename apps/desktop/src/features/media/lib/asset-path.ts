import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

export function portableDocumentPath(
  path: string | null | undefined,
  space: string,
): string | undefined {
  if (!path) return undefined;
  const normalized = path.replaceAll("\\", "/");
  if (!normalized.startsWith("/") && !/^[a-z]:\//i.test(normalized))
    return normalized;
  const base = space.replaceAll("\\", "/").replace(/\/$/, "") + "/";
  return normalized.startsWith(base)
    ? normalized.slice(base.length)
    : undefined;
}
export function portableAssetPath(
  path: string,
  project: string,
  space: string,
  doc?: string,
): string | undefined {
  const normalized = path.replaceAll("\\", "/");
  if (!normalized.startsWith("/") && !/^[a-z]:\//i.test(normalized))
    return normalized;
  if (isRemoteCopyKey(project)) return undefined;
  const root = project.replaceAll("\\", "/").replace(/\/$/, "") + "/";
  if (!normalized.startsWith(root)) return undefined;
  const from = [
    ...space.replaceAll("\\", "/").split("/").filter(Boolean),
    ...(doc?.split("/").slice(0, -1) ?? []),
  ];
  const to = normalized.split("/").filter(Boolean);
  let common = 0;
  while (
    common < from.length &&
    common < to.length &&
    from[common] === to[common]
  )
    common++;
  return [...Array(from.length - common).fill(".."), ...to.slice(common)].join(
    "/",
  );
}
