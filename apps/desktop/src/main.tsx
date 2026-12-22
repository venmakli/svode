import { lazy, StrictMode, Suspense } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { Startup } from "./app/startup";
import { showInitialWindow } from "./platform/native/startup";

const Application = lazy(() => import("./app/application"));
const root = createRoot(document.getElementById("root")!);
flushSync(() => root.render(<Startup />));

// Hidden WebViews may suspend animation frames. In that case commit layout
// before showing, without waiting on the application bundle or local server.
if (document.hidden) {
  document.body.getBoundingClientRect();
  void showInitialWindow();
} else {
  requestAnimationFrame(() =>
    requestAnimationFrame(() => void showInitialWindow()),
  );
}
root.render(
  <Startup>
    <StrictMode>
      <Suspense fallback={null}>
        <Application />
      </Suspense>
    </StrictMode>
  </Startup>,
);
