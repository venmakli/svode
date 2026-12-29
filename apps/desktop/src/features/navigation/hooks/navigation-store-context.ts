import { createContext } from "react";
import type {
  NavigationStore,
  NavigationStoreState,
} from "../model/navigation-store";

/**
 * The navigation state of another project than the open one, for the
 * controls rendered under it; the open project's state otherwise.
 */
export interface NavigationBinding {
  store?: NavigationStore;
  fallback?: Pick<NavigationStoreState, "pinned" | "kept">;
}

export const NavigationStoreContext = createContext<NavigationBinding | null>(
  null,
);
