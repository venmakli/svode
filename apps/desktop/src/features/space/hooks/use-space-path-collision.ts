import { useEffect, useState } from "react";
import { spacePathExists } from "../api/space-actions";

interface SpacePathCollisionState {
  checking: boolean;
  collision: boolean;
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
      } catch {
        if (!cancelled) {
          setResult({
            projectPath,
            spacePath,
            checking: false,
            collision: false,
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
  };
}
