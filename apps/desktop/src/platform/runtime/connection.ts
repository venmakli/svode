import { desktopRuntime } from "./desktop";
import type { RuntimeProjection } from "./projection";
export type * from "./projection/connection";

export const readProjectConnection: RuntimeProjection["readProjectConnection"] =
  (...args) => desktopRuntime().readProjectConnection(...args);
export const retryProjectConnection: RuntimeProjection["retryProjectConnection"] =
  (...args) => desktopRuntime().retryProjectConnection(...args);
export const disconnectProjectConnection: RuntimeProjection["disconnectProjectConnection"] =
  (...args) => desktopRuntime().disconnectProjectConnection(...args);
