import { create } from "zustand";
import type { Page } from "../model";

export interface PageTitleOutcome {
  key: number;
  scopePath: string;
  previousPath: string;
  page: Page;
}

interface PageTitleOutcomeState {
  titleOutcomeBySourceKey: Record<string, PageTitleOutcome>;
  publishTitleOutcome: (
    scopePath: string,
    previousPath: string,
    page: Page,
  ) => void;
}

let nextTitleOutcomeKey = 1;

function normalizePageIdentityPart(value: string) {
  return value.replaceAll("\\", "/").replace(/\/+$/g, "");
}

export function pageTitleOutcomeSourceKey(scopePath: string, path: string) {
  return `${normalizePageIdentityPart(scopePath)}\0${normalizePageIdentityPart(path)}`;
}

export const usePageTitleOutcomeStore = create<PageTitleOutcomeState>(
  (set) => ({
    titleOutcomeBySourceKey: {},
    publishTitleOutcome: (scopePath, previousPath, page) =>
      set((state) => ({
        titleOutcomeBySourceKey: {
          ...state.titleOutcomeBySourceKey,
          [pageTitleOutcomeSourceKey(scopePath, previousPath)]: {
            key: nextTitleOutcomeKey++,
            scopePath: normalizePageIdentityPart(scopePath),
            previousPath,
            page,
          },
        },
      })),
  }),
);

// A title save can report its move before it returns the canonical Page.
// Match only the actual in-flight write for this source, never an old outcome.
const savingTitles = new Map<string, Promise<string | null>>();

export function trackPageTitleSave(
  scopePath: string,
  path: string,
  save: Promise<Page>,
) {
  const key = pageTitleOutcomeSourceKey(scopePath, path);
  // The field saver still handles errors on the original promise. A failed
  // save cannot claim a move reported by another writer.
  const destination = save.then(
    (page) => page.path,
    () => null,
  );
  savingTitles.set(key, destination);
  void destination.then(() => {
    if (savingTitles.get(key) === destination) savingTitles.delete(key);
  });
}

export function pendingPageTitlePath(scopePath: string, path: string) {
  return savingTitles.get(pageTitleOutcomeSourceKey(scopePath, path));
}

// A successful title move can precede the owner render. Observe only moves
// since this consumer acquired the source, so a reused path starts fresh.
export function capturePageTitlePath(scopePath: string, path: string) {
  const key = pageTitleOutcomeSourceKey(scopePath, path);
  const current = () =>
    usePageTitleOutcomeStore.getState().titleOutcomeBySourceKey[key];
  const initial = current();
  return () => {
    const outcome = current();
    return (
      !outcome ||
      outcome === initial ||
      pageTitleOutcomeSourceKey(scopePath, outcome.page.path) === key
    );
  };
}
