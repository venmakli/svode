import type { ReactNode } from "react";
import {
  NavigationStoreContext,
  type NavigationBinding,
} from "../hooks/navigation-store-context";

/** Binds the navigation controls inside to another project's state. */
export function NavigationStoreProvider({
  store,
  fallback,
  children,
}: NavigationBinding & {
  children: ReactNode;
}) {
  return (
    <NavigationStoreContext.Provider value={{ store, fallback }}>
      {children}
    </NavigationStoreContext.Provider>
  );
}
