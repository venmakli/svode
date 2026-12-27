import * as m from "@/paraglide/messages.js";
import { localHomeError } from "../local-home-error";
import type { CopyAddress } from "./copy-address";
import type { Delivery, DeviceCommands, RuntimeClient } from "./transport";

export class RuntimeCapabilityUnavailableError extends Error {}
export class RemoteRuntimeActionError extends Error {}
export class RuntimeOutcomeUnknownError extends Error {}
export class RuntimeCreationRunning extends Error {}

type ProjectOutcome =
  | { status: "running" | "unknown" }
  | { status: "completed"; value: unknown }
  | {
      status: "failed";
      error: { class: string; code?: string; evidence?: unknown };
    };

export class RuntimeCopySupersededError extends Error {}
export { LocalHomeConnectionError } from "../local-home-error";

export function remoteActionFailureMessage(
  error: unknown,
  fallback: string,
): string {
  return error instanceof RemoteRuntimeActionError ||
    error instanceof RuntimeOutcomeUnknownError
    ? error.message
    : fallback;
}

export class RuntimeCreationNeedsCheck extends Error {
  constructor(
    private readonly readOutcome: () => Promise<unknown>,
    cause: unknown,
    readonly runtimeInstanceId?: string,
  ) {
    super(m.runtime_error_outcome_unknown(), { cause });
  }

  /** The outcome operation reads the result type of the original call. */
  check<T = unknown>(): Promise<T> {
    return this.readOutcome() as Promise<T>;
  }
}

export function createCalls(
  client: RuntimeClient,
  device: DeviceCommands,
  copy: CopyAddress,
) {
  const { getActiveCopySession, isCurrentCopySession, isRemoteCopyKey } = copy;
  async function checkProjectCreation(operation: string, key: unknown) {
    // Only a recorded failure can reject the original action. The read
    // itself can fail with domain-shaped evidence (including a kind).
    const outcome = await invokeRuntimeRequest<ProjectOutcome>({
      type: "check_project_creation",
      operation,
      key: key ?? null,
    }).catch((cause) => {
      throw new RuntimeOutcomeUnknownError(m.runtime_error_outcome_unknown(), {
        cause,
      });
    });
    if (outcome.status === "completed") return outcome.value;
    if (outcome.status === "running") throw new RuntimeCreationRunning();
    if (
      outcome.status === "failed" &&
      [
        "capability_unavailable",
        "address_denied",
        "projection_denied",
        "invalid_parameters",
      ].includes(outcome.error.class)
    ) {
      throw {
        kind: outcome.error.class,
        message: m.runtime_error_capability_unavailable(),
      };
    }
    if (outcome.status === "failed" && outcome.error.class === "operation") {
      const { evidence, code } = outcome.error;
      if (evidence && typeof evidence === "object" && "kind" in evidence)
        throw evidence;
      throw {
        kind: code,
        message: typeof evidence === "string" ? evidence : undefined,
      };
    }
    throw new RuntimeOutcomeUnknownError(m.runtime_error_outcome_unknown());
  }

  function invokeRuntime<T>(
    operation: string,
    params: Record<string, unknown> = {},
    connectionId?: number,
    interestRevision?: number,
  ): Promise<T> {
    return invokeRuntimeCall(operation, params, {
      connectionId,
      interestRevision,
    });
  }

  /** A native presentation command with a runtime-owned source already
   * captured by its arguments. Use the existing runtime error vocabulary,
   * without inferring or retargeting the action from the current project. */
  function invokeRuntimeDeviceCommand<T>(
    command: string,
    params: Record<string, unknown>,
  ): Promise<T> {
    return invokeRuntimeRequest<T>(
      { type: "device_command" },
      {},
      undefined,
      () => device.invoke<T>(command, params),
    );
  }

  /** Installation commands have no dependency on the active window route. */
  function invokeHome<T>(
    operation: string,
    params: Record<string, unknown> = {},
  ): Promise<T> {
    return invokeRuntimeRequest<T>({ type: "call", operation, params });
  }

  function openHomeStream<TResult, TMessage>(
    operation: string,
    params: Record<string, unknown>,
    onMessage: (message: TMessage) => void,
  ): Promise<TResult> {
    return invokeRuntimeRequest<TResult, TMessage>(
      { type: "call", operation, params },
      { onMessage },
    );
  }

  /** The client admits only saved-copy navigation and catalogue operations. */
  function invokeSavedNavigation<T>(
    operation: string,
    params: Record<string, unknown>,
  ): Promise<T> {
    return invokeRuntimeRequest<T>(
      { type: "call", operation, params },
      { saved: true },
    );
  }

  /** Open an ordered stream from the runtime operation and return its result. */
  function openRuntimeStream<TResult, TMessage>(
    operation: string,
    params: Record<string, unknown>,
    onMessage: (message: TMessage) => void,
    connectionId?: number,
  ): Promise<TResult> {
    return invokeRuntimeCall<TResult, TMessage>(operation, params, {
      onMessage,
      connectionId,
    });
  }

  /** Host registry management is explicit on a separately authenticated saved copy,
   * independent of the current window's opened project. */
  function removeRemoteProject(
    projectKey: string,
    deleteFiles: boolean,
    checkOnly: boolean,
  ): Promise<void> {
    return invokeRuntimeRequest({
      type: "remove_remote_project",
      projectKey,
      deleteFiles,
      checkOnly,
    });
  }

  async function invokeRuntimeCall<T, Message = unknown>(
    operation: string,
    params: Record<string, unknown>,
    transport: Delivery<Message>,
  ): Promise<T> {
    const repair = device.repairRequest?.<T>(operation, params);
    if (repair)
      return invokeRuntimeRequest<T>(
        { type: "device_command" },
        {},
        undefined,
        repair,
      );
    const copySession = getActiveCopySession();
    const { onMessage } = transport;
    if (onMessage) {
      transport.onMessage = (message) => {
        if (isCurrentCopySession(copySession)) onMessage(message);
      };
    }
    return invokeRuntimeRequest<T, Message>(
      { type: "call", operation, params },
      transport,
      copySession,
    );
  }

  /** The source is a device file path or bounded virtual File bytes, never
   * a parameter of a host runtime mutation. */
  function captureManagedImportCopy(projectPath: string): number | undefined {
    return isRemoteCopyKey(projectPath) ? getActiveCopySession() : undefined;
  }

  function invokeManagedAttachment<T>(
    params: Record<string, unknown>,
    virtualBytes: Uint8Array | undefined,
    copySession: number | undefined,
    signal?: AbortSignal,
  ): Promise<T> {
    const operationId = crypto.randomUUID();
    const request = {
      type: "managed_attachment_import",
      params: { ...params, operationId },
    };
    const send = virtualBytes
      ? () =>
          device.importVirtual<T>(virtualBytes, {
            ...params,
            operationId,
            copySession,
          })
      : undefined;
    if (signal?.aborted)
      return Promise.reject({ kind: "attachment_import_cancelled" });
    const cancel = () => {
      void invokeRuntimeRequest({
        type: "cancel_attachment_import",
        projectPath: params.projectPath,
        operationId,
      }).catch(() => undefined);
    };
    signal?.addEventListener("abort", cancel, { once: true });
    return invokeRuntimeRequest<T>(request, {}, copySession, send).finally(() =>
      signal?.removeEventListener("abort", cancel),
    );
  }

  /** An admitted linked source is independent of the artifact copy's admission. */
  function readLinkedSessionSource<T>(
    association: Record<string, unknown>,
    passive: boolean,
    force: boolean,
    activate = false,
  ): Promise<T> {
    return invokeRuntimeRequest({
      type: "linked_session_source",
      association,
      passive,
      force,
      ...(activate && !passive ? { activate: true } : {}),
    });
  }

  function invokeLinkedSession<T>(
    lease: string,
    operation: string,
    params: Record<string, unknown> = {},
  ): Promise<T> {
    return invokeRuntimeRequest({
      type: "linked_session_call",
      lease,
      operation,
      params,
    });
  }

  function openLinkedSessionStream<T, M>(
    lease: string,
    operation: string,
    params: Record<string, unknown>,
    onMessage: (message: M) => void,
  ): Promise<T> {
    return invokeRuntimeRequest<T, M>(
      { type: "linked_session_call", lease, operation, params },
      { onMessage },
    );
  }

  function releaseLinkedSession(lease: string): Promise<void> {
    return invokeRuntimeRequest({ type: "linked_session_release", lease });
  }

  /** Device paths are accepted only by this typed, Send-time adapter. */
  function sendChatAttachments<T, TProgress>(
    request: {
      projectPath: string;
      attempt: string;
      intent: Record<string, unknown>;
      lease?: string;
      expectedParticipant?: string;
    },
    copySession: number | undefined,
    onProgress: (progress: TProgress) => void,
    signal: AbortSignal,
  ): Promise<T> {
    if (signal.aborted)
      return Promise.reject(
        new RuntimeCopySupersededError(m.runtime_error_restarted()),
      );

    const cancel = () =>
      void invokeRuntimeRequest({
        type: "cancel_chat_attachments",
        projectPath: request.projectPath,
        attempt: request.attempt,
      }).catch(() => undefined);
    signal.addEventListener("abort", cancel, { once: true });
    return invokeRuntimeRequest<T, TProgress>(
      { type: "send_chat_attachments", ...request },
      { onMessage: onProgress },
      request.lease ? undefined : copySession,
    ).finally(() => signal.removeEventListener("abort", cancel));
  }

  function checkChatAttachments<T>(
    projectPath: string,
    attempt: string,
    lease?: string,
    expectedParticipant?: string,
  ): Promise<T> {
    return invokeRuntimeRequest<T>({
      type: "check_chat_attachments",
      projectPath,
      attempt,
      ...(lease ? { lease, expectedParticipant } : {}),
    });
  }

  /** A credential ticket is tied to its captured machine/copy. No generic
   * runtime Call or ambient active-copy session may submit its password. */
  async function invokeGitCredentialRequest<T>(
    request: Record<string, unknown>,
    copySession: number | undefined,
  ): Promise<T> {
    const saving = request.type === "save_git_credentials";
    if (!isCurrentCopySession(copySession))
      throw new RuntimeCopySupersededError(m.runtime_error_restarted());
    try {
      const result = await client.request<T>(request, {
        ...(copySession === undefined ? {} : { copySession }),
      });
      if (!isCurrentCopySession(copySession))
        throw new RuntimeOutcomeUnknownError(m.runtime_error_outcome_unknown());
      return result;
    } catch (error) {
      // A definite typed host refusal is not an ambiguous save. Do not keep
      // raw evidence as the error/cause; only its stable class is pertinent.
      if (error && typeof error === "object" && "class" in error) {
        if (
          error.class === "operation" ||
          error.class === "invalid_parameters" ||
          error.class === "capability_unavailable"
        )
          throw new RuntimeCapabilityUnavailableError(
            m.git_remote_auth_save_failed(),
          );
      }
      if (saving)
        throw new RuntimeOutcomeUnknownError(m.runtime_error_outcome_unknown());
      throw new RuntimeCapabilityUnavailableError(
        m.git_remote_auth_plan_failed(),
      );
    }
  }

  /** Device-only isolated presentation; source operations are not exposed to
   * the renderer. Cleanup identifies the original token, not the current copy. */
  function invokeWebViewport<T>(
    request: Record<string, unknown>,
    projectPath?: string,
  ): Promise<T> {
    return invokeRuntimeRequest<T>(
      request,
      {},
      isRemoteCopyKey(projectPath) ||
        (request.type === "open_web_viewport" &&
          (request.source as { kind?: string } | undefined)?.kind === "session")
        ? getActiveCopySession()
        : undefined,
    );
  }

  /** Explicit session-source route; native checks exact captured lease and consumer.
   * Cleanup by token is intentionally independent of the current artifact copy. */
  function invokeSessionContent<T>(
    request: Record<string, unknown>,
  ): Promise<T> {
    return invokeRuntimeRequest<T>(
      request,
      {},
      [
        "session_content_issue",
        "session_content_html_preview",
        "session_content_native_open",
      ].includes(String(request.type))
        ? getActiveCopySession()
        : undefined,
    );
  }

  /** Deliberate recovery of the device's local Home connection, not a refresh. */
  function retryLocalHomeRuntime(): Promise<void> {
    return invokeRuntimeRequest({ type: "retry_local_home" });
  }

  /** Re-admit the currently bound degraded local project, without recording an open. */
  function recheckLocalProjectConfiguration<T>(
    id: string,
    explicit: boolean,
  ): Promise<T> {
    return invokeRuntimeRequest({
      type: "recheck_project_configuration",
      id,
      explicit,
    });
  }

  async function invokeRuntimeRequest<T, Message = unknown>(
    request: Record<string, unknown>,
    transport: Delivery<Message> = {},
    copySession?: number,
    send?: () => Promise<T>,
  ): Promise<T> {
    if (!isCurrentCopySession(copySession)) {
      throw new RuntimeCopySupersededError(m.runtime_error_restarted());
    }
    // An accepted import has an original owner independent of the current
    // renderer selection. Its caller handles the scoped UI handoff.
    const preserveImportOutcome =
      request.type === "session_content_issue" ||
      (request.type === "open_web_viewport" &&
        (request.source as { kind?: string } | undefined)?.kind ===
          "session") ||
      request.type === "managed_attachment_import" ||
      request.type === "send_chat_attachments" ||
      request.type === "check_chat_attachments" ||
      request.operation === "terminal_spawn_session";
    try {
      const result = await (send
        ? send()
        : client.request<T, Message>(request, {
            ...transport,
            ...(copySession === undefined ? {} : { copySession }),
          }));
      if (!preserveImportOutcome && !isCurrentCopySession(copySession)) {
        throw new RuntimeCopySupersededError(m.runtime_error_restarted());
      }
      return result;
    } catch (error) {
      if (!preserveImportOutcome && !isCurrentCopySession(copySession)) {
        throw new RuntimeCopySupersededError(m.runtime_error_restarted());
      }
      const operation = request.operation;
      if (
        request.type === "call" &&
        (operation === "create_project" || operation === "project_clone") &&
        (!(error && typeof error === "object" && "class" in error) ||
          error.class === "creation_outcome_unknown" ||
          error.class === "operation_outcome_unknown" ||
          error.class === "response_encoding")
      ) {
        const key =
          error && typeof error === "object" && "key" in error
            ? error.key
            : undefined;
        throw new RuntimeCreationNeedsCheck(
          () => checkProjectCreation(operation, key),
          error,
        );
      }
      if (error && typeof error === "object" && "class" in error) {
        switch (error.class) {
          case "operation":
            {
              const home = localHomeError(error, request);
              if (home) throw home;
            }
            if (
              "code" in error &&
              error.code === "project_startup_unverified" &&
              "evidence" in error &&
              error.evidence === null
            ) {
              throw new Error(m.runtime_error_project_not_ready(), {
                cause: error,
              });
            }
            // Some AppError variants carry only a private diagnostic string.
            // Keep the operation code for both initial and checked creation.
            if (
              request.operation === "create_space" &&
              "code" in error &&
              typeof error.code === "string" &&
              "evidence" in error &&
              typeof error.evidence === "string"
            ) {
              throw { kind: error.code, message: error.evidence };
            }
            if ("evidence" in error) throw error.evidence;
            break;
          case "runtime_unavailable":
            throw new Error(m.runtime_error_connection_unavailable(), {
              cause: error,
            });
          case "runtime_restarted":
            throw new Error(m.runtime_error_restarted(), { cause: error });
          case "operation_outcome_unknown":
            throw new RuntimeOutcomeUnknownError(
              m.runtime_error_outcome_unknown(),
              { cause: error },
            );
          case "creation_outcome_unknown":
            if (
              "key" in error &&
              request.operation === "terminal_spawn_session"
            ) {
              return Promise.reject(
                new RuntimeCreationNeedsCheck(
                  () =>
                    invokeRuntimeRequest(
                      {
                        type: "check_terminal_creation",
                        params: request.params,
                        key: error.key,
                      },
                      {},
                      getActiveCopySession(),
                    ),
                  error,
                  (error.key as { instanceId?: string }).instanceId,
                ),
              );
            }
            // Terminal creation recovery reads the host registry. No page or
            // collection creation checker can resolve a PTY, and spawn is never
            // retried automatically.
            if (
              [
                "terminal_spawn",
                "terminal_spawn_session",
                "agent_sessions_reenter",
              ].includes(String(request.operation))
            ) {
              throw new RuntimeOutcomeUnknownError(
                m.runtime_error_outcome_unknown(),
                { cause: error },
              );
            }
            if (
              "key" in error &&
              request.type === "managed_attachment_import"
            ) {
              const params = request.params as { projectPath: string };
              throw new RuntimeCreationNeedsCheck(
                () =>
                  invokeRuntimeRequest(
                    {
                      type: "check_attachment_import",
                      projectPath: params.projectPath,
                      key: error.key,
                    },
                    {},
                    undefined,
                  ),
                error,
              );
            }
            if ("key" in error && typeof request.operation === "string") {
              throw new RuntimeCreationNeedsCheck(
                () =>
                  invokeRuntimeRequest(
                    {
                      type:
                        request.operation === "create_page"
                          ? "check_page_creation"
                          : [
                                "create_space",
                                "git_clone_space",
                                "register_cloned_space",
                                "clone_missing_space",
                              ].includes(String(request.operation))
                            ? "check_space_creation"
                            : "check_collection_creation",
                      ...(request.operation === "create_page"
                        ? {}
                        : { operation: request.operation }),
                      params: request.params,
                      key: error.key,
                    },
                    {},
                    copySession,
                  ),
                error,
              );
            }
            break;
          case "incompatible_runtime":
            throw new RemoteRuntimeActionError(
              "update_host" in error && error.update_host
                ? m.runtime_connection_update_host()
                : m.runtime_connection_update_client(),
              { cause: error },
            );
          case "remote_connection_unavailable":
            throw new RemoteRuntimeActionError(
              m.page_save_reason_disconnected(),
              { cause: error },
            );
          case "remote_capability_unavailable":
            throw new RemoteRuntimeActionError(
              "update_host" in error && error.update_host
                ? m.runtime_error_remote_surface_update_host()
                : m.runtime_error_remote_surface_unavailable(),
              { cause: error },
            );
          case "capability_unavailable":
            throw new RuntimeCapabilityUnavailableError(
              m.runtime_error_capability_unavailable(),
              { cause: error },
            );
        }
      }
      if (
        request.type === "managed_attachment_import" &&
        !(error && typeof error === "object" && "class" in error)
      ) {
        const params = request.params as {
          projectPath: string;
          operationId: string;
        };
        throw new RuntimeCreationNeedsCheck(
          () =>
            invokeRuntimeRequest({
              type: "check_attachment_import",
              projectPath: params.projectPath,
              operationId: params.operationId,
            }),
          error,
        );
      }
      if (
        request.operation === "terminal_spawn_session" &&
        !(
          error &&
          typeof error === "object" &&
          ("class" in error || "kind" in error)
        )
      ) {
        throw new RuntimeOutcomeUnknownError(
          m.runtime_error_outcome_unknown(),
          {
            cause: error,
          },
        );
      }
      throw error;
    }
  }

  return {
    invokeRuntime,
    invokeRuntimeDeviceCommand,
    invokeHome,
    openHomeStream,
    invokeSavedNavigation,
    openRuntimeStream,
    removeRemoteProject,
    captureManagedImportCopy,
    invokeManagedAttachment,
    readLinkedSessionSource,
    invokeLinkedSession,
    openLinkedSessionStream,
    releaseLinkedSession,
    sendChatAttachments,
    checkChatAttachments,
    invokeGitCredentialRequest,
    invokeWebViewport,
    invokeSessionContent,
    retryLocalHomeRuntime,
    recheckLocalProjectConfiguration,
  };
}
