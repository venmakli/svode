import { desktopRuntime } from "./desktop";
import type { RuntimeProjection } from "./projection";
export type * from "./projection/signals";

export const spaceWatchReady: RuntimeProjection["spaceWatchReady"] = (
  ...args
) => desktopRuntime().spaceWatchReady(...args);
export const trackSpacePreparation: RuntimeProjection["trackSpacePreparation"] =
  (...args) => desktopRuntime().trackSpacePreparation(...args);
export const updateSpaceWatch: RuntimeProjection["updateSpaceWatch"] = (
  ...args
) => desktopRuntime().updateSpaceWatch(...args);
export const listenFileSignal: RuntimeProjection["listenFileSignal"] = (
  ...args
) => desktopRuntime().listenFileSignal(...args);
export const runtimeSignalConnection: RuntimeProjection["runtimeSignalConnection"] =
  (...args) => desktopRuntime().runtimeSignalConnection(...args);
export const listenSpaceWatchSignal: RuntimeProjection["listenSpaceWatchSignal"] =
  (...args) => desktopRuntime().listenSpaceWatchSignal(...args);
export const listenRelocationSignal: RuntimeProjection["listenRelocationSignal"] =
  (...args) => desktopRuntime().listenRelocationSignal(...args);
export const listenScopedSignal: RuntimeProjection["listenScopedSignal"] = (
  ...args
) => desktopRuntime().listenScopedSignal(...args);
export const listenProjectConnection: RuntimeProjection["listenProjectConnection"] =
  (...args) => desktopRuntime().listenProjectConnection(...args);
export const listenRuntimeRefresh: RuntimeProjection["listenRuntimeRefresh"] = (
  ...args
) => desktopRuntime().listenRuntimeRefresh(...args);
export const listenRuntimeSpaceRefresh: RuntimeProjection["listenRuntimeSpaceRefresh"] =
  (...args) => desktopRuntime().listenRuntimeSpaceRefresh(...args);
