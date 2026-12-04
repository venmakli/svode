import {
  issueContentSource,
  readContentSource,
  validateContentSource,
  type ContentSourceHandle,
} from "@/platform/content-source/content-source-api";
import { invokeCommand } from "@/platform/native/invoke";
import { type UnlistenFn } from "@/platform/native/events";
import { invokeRuntime } from "@/platform/runtime/client";
import {
  openWebViewport,
  revokeWebViewport,
  setWebViewportTheme,
  listenWebSourceChanged,
  type WebSource,
  type WebViewport,
  type WebTheme,
} from "@/platform/content-source/web-source-api";
import type { ExternalAppDto } from "@/platform/project-openers";

export type DocumentFormatDto =
  | "pdf"
  | "docx"
  | "xlsx"
  | "pptx"
  | "doc"
  | "xls"
  | "ppt"
  | "docm"
  | "xlsm"
  | "pptm"
  | "odt"
  | "ods"
  | "odp"
  | "html";

export interface DocumentSourceDescriptorDto {
  format: DocumentFormatDto;
  sizeBytes: number;
  generation: string;
  /** RFC 3339 UTC modification time of the file. */
  modifiedAt: string;
  /** The encoding of an HTML file's text, as its page is served. */
  encoding?: string;
  capabilityToken?: string;
  contentProjectPath?: string;
}

export interface DocumentSourceInputDto {
  projectPath: string;
  spaceId: string | null;
  targetPath: string;
}

export function inspectDocumentSource(
  input: DocumentSourceInputDto,
): Promise<DocumentSourceDescriptorDto> {
  return issueContentSource<DocumentSourceDescriptorDto>(input, "document");
}
export function readDocumentSource(
  handle: ContentSourceHandle,
  signal?: AbortSignal,
): Promise<Uint8Array> {
  return readContentSource(handle, signal);
}
export function validateDocumentSource(
  handle: ContentSourceHandle,
): Promise<void> {
  return validateContentSource(handle);
}

export function listDocumentExternalApps(
  input: DocumentSourceInputDto,
): Promise<ExternalAppDto[]> {
  return invokeCommand<ExternalAppDto[]>("document_list_external_apps", {
    ...input,
  });
}

/** Opens the file in `appId`, or in the OS default application for `null`. */
export function openDocumentExternal(
  input: DocumentSourceInputDto,
  appId: string | null,
): Promise<void> {
  return invokeCommand("document_open_external", { ...input, appId });
}

export function revealDocumentExternal(
  input: DocumentSourceInputDto,
): Promise<void> {
  return invokeCommand("document_reveal_external", { ...input });
}

export type HtmlThemeDto = WebTheme;
export type HtmlDocumentSourceDto = WebSource;
export type HtmlDocumentServingDto = WebViewport;

/** Why an HTML Document is not served. */
export type HtmlDocumentFailureKindDto =
  | "source_missing"
  | "symlink"
  | "unsupported_format"
  | "path_unresolved"
  | "source_inaccessible"
  | "resource_limit"
  | "capability_unavailable"
  | "runtime_unavailable";

export interface HtmlDocumentFailureDto {
  kind: HtmlDocumentFailureKindDto;
  message: string;
  limitBytes?: number;
  actualBytes?: number;
}

/** Serves the file on its own loopback origin until it is revoked. */
export function serveHtmlDocument(
  source: HtmlDocumentSourceDto,
  theme: HtmlThemeDto,
): Promise<HtmlDocumentServingDto> {
  return openWebViewport(source, theme);
}

/** The theme the next load of the entry file gets. */
export function setHtmlDocumentTheme(
  capabilityToken: string,
  theme: HtmlThemeDto,
): Promise<void> {
  return setWebViewportTheme(capabilityToken, theme);
}

export function revokeHtmlDocument(capabilityToken: string): Promise<void> {
  return revokeWebViewport(capabilityToken);
}

/** A file of the served root behind `capabilityToken` changed. */
export function listenHtmlDocumentChanges(
  capabilityToken: string,
  onChange: (invalid: boolean) => void,
): Promise<UnlistenFn> {
  return listenWebSourceChanged(capabilityToken, onChange);
}

/** The App directory, relative to its Space, whose files include the HTML file; null outside Apps. */
export function findHtmlDocumentApp(
  input: DocumentSourceInputDto,
): Promise<string | null> {
  return invokeRuntime<string | null>("content_source_html_app_directory", {
    ...input,
  });
}

/** The facts of a local HTML file outside the project. */
export function inspectLocalHtmlDocument(
  path: string,
): Promise<DocumentSourceDescriptorDto> {
  return invokeCommand<DocumentSourceDescriptorDto>(
    "html_document_local_inspect",
    { path },
  );
}

export async function readLocalHtmlDocument(
  path: string,
  expectedGeneration: string,
): Promise<Uint8Array> {
  const response = await invokeCommand<ArrayBuffer | Uint8Array>(
    "html_document_local_read",
    { path, expectedGeneration },
  );
  return response instanceof Uint8Array ? response : new Uint8Array(response);
}

export function listLocalHtmlDocumentExternalApps(
  path: string,
): Promise<ExternalAppDto[]> {
  return invokeCommand<ExternalAppDto[]>(
    "html_document_local_list_external_apps",
    { path },
  );
}

/** Opens a local HTML file in `appId`, or in the OS default application for `null`. */
export function openLocalHtmlDocumentExternal(
  path: string,
  appId: string | null,
): Promise<void> {
  return invokeCommand("html_document_local_open_external", { path, appId });
}

export function revealLocalHtmlDocumentExternal(path: string): Promise<void> {
  return invokeCommand("html_document_local_reveal_external", { path });
}
