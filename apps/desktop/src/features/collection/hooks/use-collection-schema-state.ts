import {
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type Dispatch,
  type SetStateAction,
} from "react";
import { normalizeSchema, type CollectionSchema } from "@/features/properties";
import { getCollectionSchema } from "../api";

export function useCollectionSchemaState({
  spacePath,
  collectionPath,
  previousCollectionPath = null,
}: {
  spacePath: string;
  collectionPath: string;
  previousCollectionPath?: string | null;
}) {
  const targetKey = `${spacePath}\u0000${collectionPath}`;
  const previousTargetKey = previousCollectionPath
    ? `${spacePath}\u0000${previousCollectionPath}`
    : null;
  const activeTargetRef = useRef(targetKey);
  const loadGenerationRef = useRef(0);
  const [state, setState] = useState<{
    targetKey: string;
    schema: CollectionSchema | null;
    loading: boolean;
    schemaError: string | null;
    runtimeUnavailable: boolean;
  }>({
    targetKey,
    schema: null,
    loading: true,
    schemaError: null,
    runtimeUnavailable: false,
  });
  if (activeTargetRef.current !== targetKey) {
    activeTargetRef.current = targetKey;
    loadGenerationRef.current += 1;
  }

  // A conversion or rename may publish the next handoff while the Peek
  // still shows this owner. Only a change of target starts a new load.
  let visibleState = state;
  if (state.targetKey !== targetKey) {
    const adopting = previousTargetKey === state.targetKey;
    visibleState = {
      targetKey,
      schema: adopting ? state.schema : null,
      loading: !adopting || state.loading,
      schemaError: null,
      runtimeUnavailable: false,
    };
    setState(visibleState);
  }

  const setSchema = useCallback<
    Dispatch<SetStateAction<CollectionSchema | null>>
  >(
    (nextValue) => {
      const requestTarget = targetKey;
      setState((current) => {
        if (activeTargetRef.current !== requestTarget) return current;
        if (current.targetKey !== requestTarget) return current;
        const schema =
          typeof nextValue === "function"
            ? nextValue(current.schema)
            : nextValue;
        return {
          targetKey: requestTarget,
          schema,
          loading: false,
          schemaError: null,
          runtimeUnavailable: false,
        };
      });
    },
    [targetKey],
  );

  const reload = useCallback(async () => {
    const requestTarget = targetKey;
    if (activeTargetRef.current !== requestTarget) return;
    const requestGeneration = ++loadGenerationRef.current;
    try {
      const nextSchema = await getCollectionSchema({
        spacePath,
        collectionPath,
      });
      if (
        activeTargetRef.current === requestTarget &&
        loadGenerationRef.current === requestGeneration
      ) {
        setState({
          targetKey: requestTarget,
          schema: normalizeSchema(nextSchema),
          loading: false,
          schemaError: null,
          runtimeUnavailable: false,
        });
      }
    } catch (error) {
      console.error("Failed to load collection:", error);
      if (
        activeTargetRef.current === requestTarget &&
        loadGenerationRef.current === requestGeneration
      ) {
        setState((current) => ({
          targetKey: requestTarget,
          schema: current.targetKey === requestTarget ? current.schema : null,
          loading: false,
          schemaError:
            error instanceof RemoteRuntimeActionError ||
            error instanceof RuntimeCapabilityUnavailableError
              ? error.message
              : String(error),
          runtimeUnavailable:
            error instanceof RemoteRuntimeActionError ||
            error instanceof RuntimeCapabilityUnavailableError,
        }));
      }
    }
  }, [collectionPath, spacePath, targetKey]);

  useEffect(() => {
    void reload();
  }, [reload]);

  return {
    schema: visibleState.schema,
    setSchema,
    loading: visibleState.loading,
    schemaError: visibleState.schemaError,
    runtimeUnavailable: visibleState.runtimeUnavailable,
    refreshSchema: reload,
  };
}
