import { desktopRuntime } from "./desktop";
import type { RuntimeProjection } from "./projection";
export {
  LocalHomeConnectionError,
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
  RuntimeCreationNeedsCheck,
  RuntimeCreationRunning,
  RuntimeOutcomeUnknownError,
  remoteActionFailureMessage,
} from "./projection";

export const invokeRuntime: RuntimeProjection["invokeRuntime"] = (...args) =>
  desktopRuntime().invokeRuntime(...args);
export const invokeRuntimeDeviceCommand: RuntimeProjection["invokeRuntimeDeviceCommand"] =
  (...args) => desktopRuntime().invokeRuntimeDeviceCommand(...args);
export const invokeHome: RuntimeProjection["invokeHome"] = (...args) =>
  desktopRuntime().invokeHome(...args);
export const openHomeStream: RuntimeProjection["openHomeStream"] = (...args) =>
  desktopRuntime().openHomeStream(...args);
export const invokeSavedNavigation: RuntimeProjection["invokeSavedNavigation"] =
  (...args) => desktopRuntime().invokeSavedNavigation(...args);
export const openRuntimeStream: RuntimeProjection["openRuntimeStream"] = (
  ...args
) => desktopRuntime().openRuntimeStream(...args);
export const removeRemoteProject: RuntimeProjection["removeRemoteProject"] = (
  ...args
) => desktopRuntime().removeRemoteProject(...args);
export const captureManagedImportCopy: RuntimeProjection["captureManagedImportCopy"] =
  (...args) => desktopRuntime().captureManagedImportCopy(...args);
export const invokeManagedAttachment: RuntimeProjection["invokeManagedAttachment"] =
  (...args) => desktopRuntime().invokeManagedAttachment(...args);
export const readLinkedSessionSource: RuntimeProjection["readLinkedSessionSource"] =
  (...args) => desktopRuntime().readLinkedSessionSource(...args);
export const invokeLinkedSession: RuntimeProjection["invokeLinkedSession"] = (
  ...args
) => desktopRuntime().invokeLinkedSession(...args);
export const openLinkedSessionStream: RuntimeProjection["openLinkedSessionStream"] =
  (...args) => desktopRuntime().openLinkedSessionStream(...args);
export const releaseLinkedSession: RuntimeProjection["releaseLinkedSession"] = (
  ...args
) => desktopRuntime().releaseLinkedSession(...args);
export const sendChatAttachments: RuntimeProjection["sendChatAttachments"] = (
  ...args
) => desktopRuntime().sendChatAttachments(...args);
export const checkChatAttachments: RuntimeProjection["checkChatAttachments"] = (
  ...args
) => desktopRuntime().checkChatAttachments(...args);
export const invokeGitCredentialRequest: RuntimeProjection["invokeGitCredentialRequest"] =
  (...args) => desktopRuntime().invokeGitCredentialRequest(...args);
export const invokeWebViewport: RuntimeProjection["invokeWebViewport"] = (
  ...args
) => desktopRuntime().invokeWebViewport(...args);
export const invokeSessionContent: RuntimeProjection["invokeSessionContent"] = (
  ...args
) => desktopRuntime().invokeSessionContent(...args);
export const retryLocalHomeRuntime: RuntimeProjection["retryLocalHomeRuntime"] =
  (...args) => desktopRuntime().retryLocalHomeRuntime(...args);
export const recheckLocalProjectConfiguration: RuntimeProjection["recheckLocalProjectConfiguration"] =
  (...args) => desktopRuntime().recheckLocalProjectConfiguration(...args);
