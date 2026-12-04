import type { Page } from "./types";

/** Adopt only a cover path that the structural result actually rebased.
 * A later local change of cover/position stays with the live metadata. */
export function relocatedCover(current: Page, outcome: Page) {
  const before = current.meta.cover;
  const after = outcome.meta.cover;
  if (
    before?.type !== "image" ||
    after?.type !== "image" ||
    current.path === outcome.path
  )
    return before;
  const oldFolder = current.path.replace(/\/README\.md$/i, "");
  const newFolder = outcome.path.replace(/\/README\.md$/i, "");
  if (
    oldFolder === current.path ||
    newFolder === outcome.path ||
    !before.path.startsWith(oldFolder + "/")
  )
    return before;
  if (after.path !== newFolder + before.path.slice(oldFolder.length))
    return before;
  return { ...before, path: after.path };
}

export function applyPageTitleOutcome(current: Page, outcome: Page): Page {
  return {
    ...current,
    path: outcome.path,
    warnings: outcome.warnings,
    meta: {
      ...current.meta,
      title: outcome.meta.title,
      updated: outcome.meta.updated,
      cover: relocatedCover(current, outcome),
    },
  };
}
