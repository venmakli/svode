import { listen } from "@/platform/native/events";
import { invokeWebViewport } from "@/platform/runtime/client";

export type WebTheme = "light" | "dark";
export type WebSource =
  | {
      kind: "project";
      projectPath: string;
      spaceId: string | null;
      targetPath: string;
      profile: "html" | "skill_html" | "static_app";
      itemId?: string;
    }
  | { kind: "local"; path: string };

export interface WebViewport {
  capabilityToken: string;
  viewportUrl: string;
  sizeBytes: number | null;
  modifiedAt: string | null;
}

export function openWebViewport(source: WebSource, theme: WebTheme) {
  return invokeWebViewport<WebViewport>(
    { type: "open_web_viewport", source, theme },
    source.kind === "project" ? source.projectPath : undefined,
  );
}

export function setWebViewportTheme(capabilityToken: string, theme: WebTheme) {
  return invokeWebViewport<void>({
    type: "set_web_viewport_theme",
    capabilityToken,
    theme,
  });
}

export function revokeWebViewport(capabilityToken: string) {
  return invokeWebViewport<void>({
    type: "revoke_web_viewport",
    capabilityToken,
  });
}

export async function listenWebSourceChanged(
  capabilityToken: string,
  onChange: (invalid: boolean) => void,
) {
  let terminal = false;
  const changed = (invalid: boolean) => {
    if (terminal) return;
    terminal = invalid;
    onChange(invalid);
  };
  const stop = await listen<{ capabilityToken: string; invalid?: boolean }>(
    "content:web-changed",
    (event) => {
      if (event.payload.capabilityToken === capabilityToken)
        changed(event.payload.invalid === true);
    },
  );
  // The root can be retired between issuing its viewport and this listener.
  // Re-prove the same native owner after subscription, never from a new route.
  try {
    await invokeWebViewport<void>({
      type: "validate_web_viewport",
      capabilityToken,
    });
  } catch {
    changed(true);
  }
  return stop;
}
