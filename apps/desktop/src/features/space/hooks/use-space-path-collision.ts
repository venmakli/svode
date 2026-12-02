import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useEffect, useState } from "react";
import { spacePathExists } from "../api/space-actions";

interface SpacePathCollisionState {
  checking: boolean;
  collision: boolean;
  error?: string;
}

export function useSpacePathCollision(
  projectPath: string | null,
  spacePath: string | null,
): SpacePathCollisionState {
  const [result, setResult] = useState<{
    projectPath: string;
    spacePath: string;
    checking: boolean;
    collision: boolean;
    error?: string;
  } | null>(null);

  useEffect(() => {
    if (!projectPath || !spacePath) return;

    let cancelled = false;
    const timer = window.setTimeout(async () => {
      try {
        const exists = await spacePathExists(projectPath, spacePath);
        if (!cancelled) {
          setResult({
            projectPath,
            spacePath,
            checking: false,
            collision: exists,
          });
        }
      } catch (error) {
        if (!cancelled) {
          setResult({
            projectPath,
            spacePath,
            checking: false,
            collision: false,
            ...(isRemoteCopyKey(projectPath)
              ? {
                  error: error instanceof Error ? error.message : String(error),
                }
              : {}),
          });
        }
      }
    }, 200);

    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [projectPath, spacePath]);

  const current =
    result?.projectPath === projectPath && result.spacePath === spacePath
      ? result
      : null;
  return {
    checking: Boolean(spacePath && (!current || current.checking)),
    collision: Boolean(spacePath && current?.collision),
    error: current?.error,
  };
}
