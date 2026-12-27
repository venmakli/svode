import { clearMocks, mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "./events";

type RuntimeSignal = { name: string; payload: unknown };
const runtimeSignals = new WeakMap<Window, (signal: RuntimeSignal) => void>();

type MockOptions = NonNullable<Parameters<typeof mockIPC>[1]> & {
  rawRuntimeRequests?: boolean;
};

export function mockNativeIpc(
  handler: Parameters<typeof mockIPC>[0],
  options?: MockOptions,
) {
  mockIPC((command, args) => {
    if (command !== "runtime_request" || options?.rawRuntimeRequests) {
      return handler(command, args);
    }
    const input = args as {
      request:
        | { type: "call"; operation: string; params: Record<string, unknown> }
        | {
            type: "check_outcome";
            operation: string;
            params?: Record<string, unknown>;
            key: unknown;
          }
        | { type: "retry_local_home" }
        | {
            type: "linked_session_source";
            association: unknown;
            passive: boolean;
            force: boolean;
            activate?: boolean;
          }
        | { type: "linked_session_release"; lease: string }
        | {
            type: "linked_session_call";
            lease: string;
            operation: string;
            params: Record<string, unknown>;
          }
        | { type: "managed_attachment_import"; params: Record<string, unknown> }
        | { type: "check_attachment_import"; projectPath: string; key: unknown }
        | {
            type: "send_chat_attachments";
            projectPath: string;
            attempt: string;
            intent: unknown;
          }
        | {
            type: "cancel_chat_attachments";
            projectPath: string;
            attempt: string;
          }
        | {
            type: "check_chat_attachments";
            projectPath: string;
            attempt: string;
          }
        | { type: "session_content_issue"; projectPath: string; session: unknown; reference: unknown; lease?: string; expectedParticipant?: string }
        | { type: "session_content_native_open"; projectPath: string; session: unknown; reference: unknown; lease?: string; expectedParticipant?: string }
        | { type: "session_content_html_preview"; projectPath: string; session: unknown; reference: unknown; lease?: string; expectedParticipant?: string }
        | { type: "session_content_validate"; capabilityToken: string }
        | { type: "session_content_revoke"; capabilityToken: string }
        | { type: "open_web_viewport"; source: unknown; theme: unknown }
        | {
            type: "set_web_viewport_theme";
            capabilityToken: string;
            theme: unknown;
          }
        | { type: "revoke_web_viewport"; capabilityToken: string }
        | { type: "validate_web_viewport"; capabilityToken: string }
        | { type: "inspect_session_web_viewport"; capabilityToken: string }
        | { type: "prepare_git_credentials"; target: unknown }
        | {
            type: "save_git_credentials";
            target: unknown;
            planId: string;
            username: string;
            password: string;
          }
        | { type: "check_git_credentials"; target: unknown; planId: string }
        | { type: "connect_signals" }
        | { type: "set_signal_interest" };
      channel?: { onmessage: (signal: RuntimeSignal) => void };
    };
    if (
      input.request.type === "check_outcome" ||
      input.request.type === "retry_local_home"
    )
      return handler(input.request.type, input.request);
    if (input.request.type === "connect_signals") {
      if (!input.channel) throw new Error("Missing runtime signal channel");
      runtimeSignals.set(window, input.channel.onmessage);
      return 1;
    }
    if (input.request.type === "set_signal_interest") return null;
    if (
      input.request.type === "prepare_git_credentials" ||
      input.request.type === "save_git_credentials" ||
      input.request.type === "check_git_credentials"
    ) {
      const { type, ...params } = input.request;
      return handler(type, params);
    }
    if (
      input.request.type === "session_content_issue" ||
      input.request.type === "session_content_html_preview" ||
      input.request.type === "session_content_native_open" ||
      input.request.type === "session_content_validate" ||
      input.request.type === "session_content_revoke" ||
      input.request.type === "open_web_viewport" ||
      input.request.type === "set_web_viewport_theme" ||
      input.request.type === "revoke_web_viewport" ||
      input.request.type === "validate_web_viewport" ||
      input.request.type === "inspect_session_web_viewport"
    ) {
      const { type, ...params } = input.request;
      return handler(type, params);
    }
    if (
      input.request.type === "linked_session_source" ||
      input.request.type === "linked_session_release"
    )
      return handler(input.request.type, input.request);
    if (input.request.type === "linked_session_call")
      return handler(input.request.operation, {
        ...input.request.params,
        lease: input.request.lease,
        ...(input.channel ? { channel: input.channel } : {}),
      });
    if (input.request.type === "managed_attachment_import")
      return handler(input.request.type, input.request.params);
    if (input.request.type === "check_attachment_import")
      return handler(input.request.type, input.request);
    if (input.request.type === "send_chat_attachments")
      return handler(input.request.type, {
        ...input.request,
        channel: input.channel,
      });
    if (
      input.request.type === "cancel_chat_attachments" ||
      input.request.type === "check_chat_attachments"
    )
      return handler(input.request.type, input.request);
    if (
      input.request.operation === "watch_space" ||
      input.request.operation === "unwatch_space"
    )
      return null;
    return handler(
      input.request.operation,
      input.channel
        ? { ...input.request.params, channel: input.channel }
        : input.request.params,
    );
  }, options);
}

export function clearNativeMocks() {
  clearMocks();
}

/** The current window and webview, for code that listens to window events. */
export function mockNativeWindow(label = "main") {
  mockWindows(label);
}

// Existing native fixtures can deliver runtime signals through the same
// Channel as the Desktop adapter. Client-only events still use Tauri events.
export async function emitNativeTestEvent<T>(
  name: string,
  payload?: T,
): Promise<void> {
  if (
    name.startsWith("file:") ||
    name === "git-identity:global-changed" ||
    name === "git:auto-version" ||
    name === "git:committed" ||
    name === "git:publication" ||
    name === "git:repository-access-changed" ||
    name === "git:sync-state" ||
    name === "space:dirty" ||
    name === "space:synced" ||
    name === "projects:changed" ||
    name === "projects:machine-unbound" ||
    name === "projects:saved-copy-removed" ||
    name === "space:added" ||
    name === "space:removed" ||
    name === "space:status_changed" ||
    name === "content:relocation" ||
    name === "routines:invalidated" ||
    name === "runtime:refresh" ||
    name === "actors:invalidated" ||
    name === "agent-actors:invalidated" ||
    name === "agent-context:changed" ||
    name === "agents:custom-changed" ||
    name === "agents:enabled-changed" ||
    name === "space:lfs_state_changed" ||
    name === "space:assets_changed" ||
    name === "app-settings:variables-changed" ||
    name === "app-process:changed" ||
    name === "attachments:invalidated" ||
    name === "navigation:changed" ||
    name === "personal-view:changed" ||
    name === "mcp:status-changed"
  ) {
    runtimeSignals.get(window)?.({ name, payload });
    return;
  }
  await emit(name, payload);
}
