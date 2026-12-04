import {
  createElement,
  createContext,
  useContext,
  type ReactNode,
} from "react";
import {
  useAssetSourceUrl,
  useAssetSource,
  mediaFailureTitle,
  mediaFailureDescription,
} from "@/features/media";

import {
  useActiveContentPath,
  useActiveContentSpaceId,
} from "@/features/artifact";
import { useSpace, selectActiveSpacePath } from "@/features/space";
import {
  resolveEditorAssetContext,
  resolveEditorDocumentContext,
  type EditorAssetResolveContext,
  type ResolvedEditorDocumentContext,
} from "../lib/editor-asset-context";

const EditorAssetResolveReactContext =
  createContext<EditorAssetResolveContext | null>(null);

export function EditorAssetResolveProvider({
  children,
  value,
}: {
  children: ReactNode;
  value: EditorAssetResolveContext;
}) {
  return createElement(
    EditorAssetResolveReactContext.Provider,
    { value },
    children,
  );
}

export function useEditorDocumentContext(): ResolvedEditorDocumentContext | null {
  return useResolvedEditorDocumentContext(
    useContext(EditorAssetResolveReactContext),
  );
}
export function useResolvedEditorDocumentContext(
  explicitContext: EditorAssetResolveContext | null,
): ResolvedEditorDocumentContext | null {
  const activeDocument = useActiveContentPath();
  const activeDocumentSpaceId = useActiveContentSpaceId();
  const { activeRootId, activeRootPath, rootSpaces, spaces } = useSpace(
    (state) => ({
      activeRootId: state.activeRootId,
      activeRootPath: state.activeRootPath,
      rootSpaces: state.rootSpaces,
      spaces: state.spaces,
    }),
  );

  const resolvedExplicitContext = resolveEditorAssetContext(
    explicitContext,
    activeRootId,
  );
  if (resolvedExplicitContext) return resolvedExplicitContext;

  return resolveEditorDocumentContext({
    activeRootId,
    documentPath: activeDocument,
    documentSpaceId: activeDocumentSpaceId,
    projectPath: activeRootPath,
    rootSpaces,
    spaces,
  });
}

/** Resolve portable media links through a mounted, revocable source. */
export function useResolvedAssetUrl(
  url: string | undefined,
): string | undefined {
  return useAssetSourceUrl(useEditorAssetInput(url));
}

export function useResolvedAssetPlayback(url: string | undefined) {
  const source = useAssetSource(useEditorAssetInput(url, true));
  const failure = source.failure;
  return {
    url: source.url,
    failure: failure
      ? failure.kind === "capability_unavailable"
        ? mediaFailureDescription(failure)
        : mediaFailureTitle(failure)
      : undefined,
    onError: source.onError,
  };
}

function useEditorAssetInput(url: string | undefined, allowPlayback = false) {
  const context = useEditorDocumentContext();
  const active = useSpace((state) => ({
    projectPath: state.activeRootPath,
    spacePath: selectActiveSpacePath(state),
    spaceId: state.activeSpaceId,
  }));
  return {
    assetPath: url,
    allowPlayback,
    projectPath: context?.projectPath ?? active.projectPath,
    spacePath: context?.spacePath ?? active.spacePath,
    spaceId: context?.sourceSpaceId ?? active.spaceId,
    documentPath: context?.documentPath,
  };
}
