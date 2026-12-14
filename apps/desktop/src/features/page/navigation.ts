export {
  followContentRelocation,
  openPage,
  publishPageTitleOutcome,
  retargetPage,
  type PageTitleOutcome,
  type OpenPageOptions,
} from "./hooks/page-navigation-actions";
export {
  usePageTitleOutcome,
  usePageTitleOutcomeEffect,
  useOpenPage,
  useRetargetPage,
} from "./hooks/use-page-navigation";
export { followReportedContentRelocation } from "./model/own-path-change";
export {
  capturePageTitlePath,
  pendingPageTitlePath,
} from "./hooks/page-title-outcome-store";
