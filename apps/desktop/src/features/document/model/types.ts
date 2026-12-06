import type { SessionSourceIntent } from "@/platform/content-source/content-source-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { PDFDocumentProxy } from "pdfjs-dist";
import type { ExternalOpenTarget } from "@/features/external-open";
import type { DocxDocument } from "@silurus/ooxml/docx";
import type { PptxPresentation } from "@silurus/ooxml/pptx";
import type { XlsxSelectionState, XlsxWorkbook } from "@silurus/ooxml/xlsx";

export type DocumentFormat =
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

/** A file of a Space, by its path inside it. */
export interface SpaceDocumentTarget {
  kind?: undefined;
  projectPath: string;
  spaceId: string | null;
  spacePath: string;
  path: string;
}

/**
 * A file outside the Space, only to view it: no Changes and no full page.
 * Its owner resolves it inside its own boundary: it inspects and reads the
 * file and validates the external open.
 */
export interface LocalDocumentFile {
  /**
   * The file's path, for its name and format; absolute for an HTML file,
   * which is served from its directory.
   */
  sourceScope?: { projectPath: string; spacePath: string };
  sessionSourceKey?: string;
  sessionNativeOpen?: boolean;
  sessionHtmlSource?: { intent: SessionSourceIntent; openingEpoch: number };
  skillHtmlSource?: {
    projectPath: string;
    spaceId: string | null;
    itemId: string;
    targetPath: string;
  };
  path: string;
  inspect(): Promise<DocumentSourceDescriptor>;
  read(expectedGeneration: string): Promise<Uint8Array>;
  externalOpen: ExternalOpenTarget;
}

export type DocumentTarget =
  | SpaceDocumentTarget
  | ({ kind: "local" } & LocalDocumentFile);

export interface DocumentSourceDescriptor {
  format: DocumentFormat;
  sizeBytes: number;
  generation: string;
  /** RFC 3339 UTC modification time of the file. */
  modifiedAt: string;
  /** The encoding of an HTML file's text, as its page is served. */
  encoding?: string;
  capabilityToken?: string;
  contentProjectPath?: string;
  sessionSource?: boolean;
  nativeOpen?: boolean;
}

export type DocumentFailureKind =
  | "resource_limit"
  | "malformed"
  | "renderer_error"
  | "source_changed"
  | "source_missing"
  | "external_only";

export interface DocumentFailure {
  kind: DocumentFailureKind;
  detail?: string;
  limitBytes?: number;
  actualBytes?: number;
}

export interface PdfTextPage {
  pageNumber: number;
  text: string;
}

export interface PdfTextIndex {
  pages: readonly PdfTextPage[];
  complete: boolean;
  truncated: boolean;
}

export interface DocxTextIndex {
  text: string;
  complete: boolean;
  truncated: boolean;
}

export interface XlsxTextCell {
  sheetIndex: number;
  sheetName: string;
  cellRef: string;
  displayValue: string;
  formula?: string;
}

export interface XlsxTextIndex {
  sheetNames: readonly string[];
  cells: readonly XlsxTextCell[];
  complete: boolean;
  truncated: boolean;
}

export interface PptxTextSlide {
  slideIndex: number;
  text: string;
  notes?: string;
}

export interface PptxTextIndex {
  slides: readonly PptxTextSlide[];
  complete: boolean;
  truncated: boolean;
}

export type DocumentZoomMode = "custom" | "page" | "width";
export type PdfZoomMode = DocumentZoomMode;

export interface DocumentViewState {
  pageNumber: number;
  slideNumber: number;
  sheetIndex: number;
  spreadsheetSelection: XlsxSelectionState | null;
  zoom: number;
  zoomMode: DocumentZoomMode;
  rotation: 0 | 90 | 180 | 270;
  thumbnailsOpen: boolean;
  findQuery: string;
  activeFindIndex: number;
}

export const DEFAULT_DOCUMENT_VIEW_STATE: DocumentViewState = {
  activeFindIndex: 0,
  findQuery: "",
  pageNumber: 1,
  slideNumber: 1,
  sheetIndex: 0,
  spreadsheetSelection: null,
  rotation: 0,
  thumbnailsOpen: true,
  zoom: 1,
  zoomMode: "width",
};

export function createDocumentViewState(
  format: DocumentFormat | null = null,
): DocumentViewState {
  return {
    ...DEFAULT_DOCUMENT_VIEW_STATE,
    zoomMode:
      format === "xlsx" ? "custom" : format === "pptx" ? "page" : "width",
  };
}

export type DocumentSessionState =
  | { phase: "loading"; progress: number }
  | {
      phase: "password";
      format: "pdf" | "docx" | "xlsx" | "pptx";
      incorrect: boolean;
    }
  | {
      phase: "ready";
      format: "pdf";
      pdf: PDFDocumentProxy;
      textIndex: PdfTextIndex;
    }
  | {
      phase: "ready";
      format: "docx";
      docx: DocxDocument;
      textIndex: DocxTextIndex;
    }
  | {
      phase: "ready";
      format: "xlsx";
      workbook: XlsxWorkbook;
      textIndex: XlsxTextIndex;
    }
  | {
      phase: "ready";
      format: "pptx";
      presentation: PptxPresentation;
      textIndex: PptxTextIndex;
    }
  | { phase: "failed"; failure: DocumentFailure };

/** Pages, sheets or slides of a loaded document, as its viewer counts them. */
export interface DocumentPartCount {
  kind: "pages" | "sheets" | "slides";
  count: number;
}

export function documentPartCount(
  state: DocumentSessionState,
): DocumentPartCount | null {
  if (state.phase !== "ready") return null;
  switch (state.format) {
    case "pdf":
      return { kind: "pages", count: state.pdf.numPages };
    case "docx":
      return { kind: "pages", count: state.docx.pageCount };
    case "xlsx":
      return { kind: "sheets", count: state.workbook.sheetNames.length };
    case "pptx":
      return { kind: "slides", count: state.presentation.slideCount };
  }
}

export function documentTargetKey(target: DocumentTarget) {
  if (target.kind === "local" && target.sessionSourceKey)
    return `session\0${target.sessionSourceKey}`;
  return target.kind === "local"
    ? `local\0${target.sourceScope?.projectPath ?? ""}\0${target.sourceScope?.spacePath ?? ""}\0${target.skillHtmlSource?.itemId ?? ""}\0${normalizeRuntimePath(target.path)}`
    : `${normalizeRuntimePath(target.projectPath)}\0${target.spaceId ?? ""}\0${normalizeRuntimePath(target.spacePath)}\0${target.path}`;
}

export function documentFormatFromPath(path: string): DocumentFormat | null {
  const extension = path.split(".").at(-1)?.toLowerCase();
  switch (extension) {
    case "pdf":
    case "docx":
    case "xlsx":
    case "pptx":
    case "doc":
    case "xls":
    case "ppt":
    case "docm":
    case "xlsm":
    case "pptm":
    case "odt":
    case "ods":
    case "odp":
      return extension;
    case "html":
    case "htm":
      return "html";
    default:
      return null;
  }
}

/** Whether `path` names an HTML file: `.html` or `.htm` in any case. */
export function isHtmlDocumentPath(path: string) {
  return documentFormatFromPath(path) === "html";
}

export function documentHasInlinePreview(format: DocumentFormat) {
  return (
    format === "pdf" ||
    format === "docx" ||
    format === "xlsx" ||
    format === "pptx"
  );
}

export function normalizeRuntimePath(value: string) {
  if (isRemoteCopyKey(value)) return value;
  const normalized = value.replaceAll("\\", "/").replace(/\/+$/u, "");
  return /^[A-Za-z]:\//u.test(normalized)
    ? normalized.toLowerCase()
    : normalized;
}
