import { useLayoutEffect, useRef, useState } from "react";
import type { ChangesFilter } from "../model/list-summary";

const PAGE_SIZE = 50;

export function useChangesAccordion(
  paths: string[],
  visiblePaths: string[],
  filter: ChangesFilter,
) {
  const [expanded, setExpanded] = useState<string[]>([]);
  const [pageWindow, setPageWindow] = useState({
    filter,
    count: PAGE_SIZE,
  });
  const [focusedPath, setFocusedPath] = useState<string | null>(null);
  const count = pageWindow.filter === filter ? pageWindow.count : PAGE_SIZE;
  const surviving = expanded.filter((path) => paths.includes(path));
  const shown = visiblePaths.filter(
    (path, index) =>
      index < count || surviving.includes(path) || path === focusedPath,
  );
  useLayoutEffect(() => {
    if (expanded.some((path) => !paths.includes(path))) {
      let cancelled = false;
      queueMicrotask(() => {
        if (!cancelled)
          setExpanded((current) =>
            current.filter((path) => paths.includes(path)),
          );
      });
      return () => {
        cancelled = true;
      };
    }
  }, [paths, expanded]);
  return {
    shown,
    expanded: surviving.filter((path) => visiblePaths.includes(path)),
    setExpanded: (next: string[]) =>
      setExpanded((current) => [
        ...current.filter((path) => !visiblePaths.includes(path)),
        ...next,
      ]),
    remaining: visiblePaths.length - shown.length,
    more: () => setPageWindow({ filter, count: count + PAGE_SIZE }),
    onFocus: (target: HTMLElement) => {
      setFocusedPath(
        target.closest<HTMLElement>("[data-changes-item]")?.dataset
          .changesItem ?? null,
      );
    },
  };
}

/** One focus owner for the entire sheet, including disappearing sections.
 * DOM identity disambiguates identical relative paths in different Spaces. */
export function useChangesList() {
  const [filter, setFilter] = useState<ChangesFilter>("all");
  const body = useRef<HTMLDivElement>(null);
  const focused = useRef<HTMLElement | null>(null);
  const previous = useRef<HTMLButtonElement[]>([]);
  const triggers = (list: HTMLElement) => [
    ...list.querySelectorAll<HTMLButtonElement>("[data-changes-item-trigger]"),
  ];
  useLayoutEffect(() => {
    const list = body.current;
    const item = focused.current;
    if (!list || !item) {
      previous.current = [];
      return;
    }
    const rows = triggers(list);
    if (!list.contains(item)) {
      const index = previous.current.findIndex((row) => item.contains(row));
      const next =
        previous.current.slice(index + 1).find((row) => list.contains(row)) ??
        previous.current
          .slice(0, index)
          .reverse()
          .find((row) => list.contains(row)) ??
        rows[Math.max(0, Math.min(index, rows.length - 1))];
      (next ?? list).focus({ preventScroll: true });
    }
    previous.current = rows;
  });
  return {
    body,
    filter,
    onFilterChange: (next: ChangesFilter) => {
      setFilter(next);
      if (body.current) body.current.scrollTop = 0;
    },
    onFocusCapture: (event: React.FocusEvent<HTMLDivElement>) => {
      focused.current = event.target.closest<HTMLElement>(
        "[data-changes-item]",
      );
      previous.current = focused.current ? triggers(event.currentTarget) : [];
    },
    onBlurCapture: (event: React.FocusEvent<HTMLDivElement>) => {
      if (event.relatedTarget) focused.current = null;
    },
  };
}
