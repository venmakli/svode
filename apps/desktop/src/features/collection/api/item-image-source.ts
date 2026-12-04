export function resolveItemImageSource({
  value,
  spacePath,
  itemPath,
}: {
  value: string;
  spacePath: string;
  itemPath: string;
}) {
  if (/^(https?:|data:|blob:|asset:|file:)/i.test(value)) return value;
  if (value.startsWith("/"))
    return relativeFromSpace(spacePath, normalizePath(value));
  if (value.startsWith("./") || value.startsWith("../")) {
    const parent = itemPath
      .replaceAll("\\", "/")
      .split("/")
      .slice(0, -1)
      .join("/");
    return parent ? `${parent}/${value}` : value;
  }
  return value;
}

export function resolveSpaceRelativeImageSource({
  value,
  spacePath,
}: {
  value: string;
  spacePath: string;
}) {
  if (/^(https?:|data:|blob:|asset:|file:)/i.test(value)) return value;
  return value.startsWith("/") ? relativeFromSpace(spacePath, value) : value;
}

export function spaceRelativeImageAbsPath(spacePath: string, value: string) {
  if (value.startsWith("/")) return normalizePath(value);
  return joinSpacePath(spacePath, value);
}

function joinSpacePath(spacePath: string, value: string) {
  const base = spacePath.replace(/\\/g, "/").replace(/\/$/, "");
  const rel = value.replace(/\\/g, "/").replace(/^\.\//, "");
  return normalizePath(`${base}/${rel}`);
}

function normalizePath(path: string) {
  const absolute = path.startsWith("/");
  const parts: string[] = [];
  for (const part of path.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") parts.pop();
    else parts.push(part);
  }
  return `${absolute ? "/" : ""}${parts.join("/")}`;
}

function relativeFromSpace(spacePath: string, path: string): string {
  const from = normalizePath(spacePath).split("/").filter(Boolean);
  const to = normalizePath(path).split("/").filter(Boolean);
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
