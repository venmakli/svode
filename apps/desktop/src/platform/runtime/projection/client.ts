import * as m from "@/paraglide/messages.js";
import { localHomeError } from "../local-home-error";
import type { CopyAddress } from "./copy-address";
import type { Delivery, DeviceCommands, RuntimeClient } from "./transport";

export class RuntimeCapabilityUnavailableError extends Error {}
export class RemoteRuntimeActionError extends Error {}
export class RuntimeOutcomeUnknownError extends Error {
  constructor(
    message?: string,
    options?: ErrorOptions,
    readonly check?: () => Promise<unknown>,
  ) {
    super(message, options);
  }
}
export class RuntimeCreationRunning extends Error {}

type WriteOutcome =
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

// Only routing fields and the opaque attempt belong to a readback.
// Capture scalar values before dispatch, independently of mutable UI input.
function checkAddress(params: Record<string, unknown>) {
  const address: Record<string, string> = {};
  for (const field of [
    "projectPath",
    "parentPath",
    "space",
    "spacePath",
    "attemptId",
  ]) {
    const value = params[field];
    if (typeof value === "string") address[field] = value;
  }
  return address;
}

type ImportAttempt = { projectPath: string; operationId: string };

interface Recipient<T> {
  copySession?: number;
  selected?: () => boolean;
  send?: () => Promise<T>;
  importAttempt?: ImportAttempt;
  owner?: "source" | "handle" | "provisioning" | "body";
}

export function createCalls(
  client: RuntimeClient,
  device: DeviceCommands,
  copy: CopyAddress,
) {
  const { getActiveCopySession, isCurrentCopySession, isRemoteCopyKey } = copy;
  async function checkOutcome(
    request: Record<string, unknown>,
    key: unknown,
    copySession?: number,
    selected?: () => boolean,
  ) {
    // A refused read is not a recorded failure of the original action.
    const outcome = await invokeRuntimeRequest<WriteOutcome>(
      {
        type: "check_outcome",
        operation: request.operation,
        ...(request.params === undefined ? {} : { params: request.params }),
        key: key ?? null,
      },
      {},
      { copySession, selected },
    ).catch((cause) => {
      if (cause instanceof RuntimeCopySupersededError) throw cause;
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
    connection?: number | { owner: "handle" | "body" },
    interestRevision?: number,
  ): Promise<T> {
    return invokeRuntimeCall(
      operation,
      params,
      {
        connectionId: typeof connection === "number" ? connection : undefined,
        interestRevision,
      },
      typeof connection === "object" ? connection.owner : undefined,
    );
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
      { send: () => device.invoke<T>(command, params) },
    );
  }

  /** Installation commands have no dependency on the active window route. */
  function invokeHome<T>(
    operation: string,
    params: Record<string, unknown> = {},
    recipient?: "provisioning",
  ): Promise<T> {
    return invokeRuntimeRequest<T>(
      { type: "call", operation, params },
      {},
      { owner: recipient },
    );
  }

  function openHomeStream<TResult, TMessage>(
    operation: string,
    params: Record<string, unknown>,
    onMessage: (message: TMessage) => void,
    recipient?: "provisioning",
  ): Promise<TResult> {
    return invokeRuntimeRequest<TResult, TMessage>(
      { type: "call", operation, params },
      { onMessage },
      { owner: recipient },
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
    recipient?: "handle" | "body",
  ): Promise<T> {
    const repair = device.repairRequest?.<T>(operation, params);
    if (repair)
      return invokeRuntimeRequest<T>(
        { type: "device_command" },
        {},
        { send: repair },
      );
    const copySession = getActiveCopySession();
    const selected = copy.captureSelection();
    const { onMessage } = transport;
    if (onMessage) {
      transport.onMessage = (message) => {
        if (selected()) onMessage(message);
      };
    }
    return invokeRuntimeRequest<T, Message>(
      { type: "call", operation, params },
      transport,
      { copySession, selected, owner: recipient },
    );
  }

  /** The source is a device file path or bounded virtual File bytes, never
   * a parameter of a host runtime mutation. */
  function captureManagedImportCopy(projectPath: string): number | undefined {
    return isRemoteCopyKey(projectPath) ? getActiveCopySession() : undefined;
  }

  function invokeManagedAttachment<T>(
    params: Record<string, unknown> & { projectPath: string },
    virtualBytes: Uint8Array | undefined,
    copySession: number | undefined,
    signal?: AbortSignal,
  ): Promise<T> {
    const operationId = crypto.randomUUID();
    const projectPath = params.projectPath;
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
        projectPath,
        operationId,
      }).catch(() => undefined);
    };
    signal?.addEventListener("abort", cancel, { once: true });
    return invokeRuntimeRequest<T>(
      request,
      {},
      {
        copySession,
        send,
        owner: "source",
        importAttempt: { projectPath, operationId },
      },
    ).finally(() => signal?.removeEventListener("abort", cancel));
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

    const { projectPath, attempt } = request;
    const cancel = () =>
      void invokeRuntimeRequest({
        type: "cancel_chat_attachments",
        projectPath,
        attempt,
      }).catch(() => undefined);
    signal.addEventListener("abort", cancel, { once: true });
    return invokeRuntimeRequest<T, TProgress>(
      { type: "send_chat_attachments", ...request },
      { onMessage: onProgress },
      { copySession: request.lease ? undefined : copySession, owner: "source" },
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
    const session =
      request.type === "open_web_viewport" &&
      (request.source as { kind?: string } | undefined)?.kind === "session";
    return invokeRuntimeRequest<T>(
      request,
      {},
      {
        copySession:
          isRemoteCopyKey(projectPath) || session
            ? getActiveCopySession()
            : undefined,
        owner: session ? "source" : undefined,
      },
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
      {
        copySession: [
          "session_content_issue",
          "session_content_html_preview",
          "session_content_native_open",
        ].includes(String(request.type))
          ? getActiveCopySession()
          : undefined,
        owner: request.type === "session_content_issue" ? "source" : undefined,
      },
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

  // The pending check retains only the original copy and attempt, never
  // a mutable request, device file, or the active recipient's address.
  function importCheck(attempt: ImportAttempt, error: unknown, key?: unknown) {
    return new RuntimeCreationNeedsCheck(
      () =>
        invokeRuntimeRequest({
          type: "check_attachment_import",
          projectPath: attempt.projectPath,
          ...(key === undefined
            ? { operationId: attempt.operationId }
            : { key }),
        }),
      error,
    );
  }

  async function invokeRuntimeRequest<T, Message = unknown>(
    request: Record<string, unknown>,
    transport: Delivery<Message> = {},
    {
      copySession,
      selected,
      send,
      owner: recipient,
      importAttempt,
    }: Recipient<T> = {},
  ): Promise<T> {
    const admitted = () =>
      isCurrentCopySession(copySession) && (selected?.() ?? true);
    if (!admitted()) {
      throw new RuntimeCopySupersededError(m.runtime_error_restarted());
    }
    const body =
      recipient === "body"
        ? { ...(request.params as Record<string, unknown>) }
        : undefined;
    const address =
      request.type === "call" && recipient !== "provisioning"
        ? checkAddress(request.params as Record<string, unknown>)
        : undefined;
    // Only the initiating promise can receive a detached handle or source.
    // The original admission still fences every subsequent read.
    const original =
      recipient === "source" || recipient === "handle" ? recipient : undefined;
    const current = () => original !== undefined || admitted();
    try {
      const result = await (send
        ? send()
        : client.request<T, Message>(request, {
            ...transport,
            ...(original ? { recipient: original } : {}),
            ...(copySession === undefined ? {} : { copySession }),
          }));
      if (!current()) {
        throw new RuntimeCopySupersededError(m.runtime_error_restarted());
      }
      return result;
    } catch (error) {
      if (!current()) {
        throw new RuntimeCopySupersededError(m.runtime_error_restarted());
      }
      const operation = request.operation;
      if (
        recipient === "provisioning" &&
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
          () => checkOutcome({ operation }, key),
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
              body
                ? () =>
                    checkOutcome(
                      { operation, params: body },
                      null,
                      copySession,
                      selected,
                    )
                : undefined,
            );
          case "creation_outcome_unknown":
            if ("key" in error && importAttempt)
              throw importCheck(importAttempt, error, error.key);
            if ("key" in error && request.type === "call") {
              throw new RuntimeCreationNeedsCheck(
                () =>
                  checkOutcome(
                    { operation, params: address },
                    error.key,
                    copySession,
                    selected,
                  ),
                error,
                (error.key as { instanceId?: string })?.instanceId,
              );
            }
            throw new RuntimeOutcomeUnknownError(
              m.runtime_error_outcome_unknown(),
              { cause: error },
            );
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
        importAttempt &&
        !(error && typeof error === "object" && "class" in error)
      )
        throw importCheck(importAttempt, error);
      if (
        recipient === "handle" &&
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
