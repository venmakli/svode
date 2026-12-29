/**
 * Polls share the current read. A source change instead invalidates its
 * result and schedules one fresh read. Each binding owns its own lifetime.
 */
export function coalesceRefresh(
  read: (current: () => boolean) => Promise<void>,
) {
  let pending: Promise<void> | undefined;
  let revision = 0;

  function refresh(): Promise<void> {
    if (pending) return pending;
    const before = revision;
    const task: Promise<void> = read(() => revision === before).finally(() => {
      if (pending !== task) return;
      pending = undefined;
      if (revision !== before) return refresh();
    });
    pending = task;
    return task;
  }

  return {
    refresh,
    invalidate() {
      revision++;
      return refresh();
    },
    cancel() {
      revision++;
      pending = undefined;
    },
  };
}
