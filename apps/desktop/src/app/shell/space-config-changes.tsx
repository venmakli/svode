import { useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import { ChangesWindow, fileChangesTarget } from "@/features/changes";
import {
  getRootOpeningEpoch,
  useSpace,
  type SpaceInfo,
} from "@/features/space";
import {
  registerSpaceConfigResolver,
  SPACE_CONFIG_PATH,
} from "@/features/space/app-shell";
import {
  activateConfigRepair,
  beginConfigRepair,
  endConfigRepair,
  type ConfigRepairOpening,
} from "@/platform/runtime/config-repair";
import * as m from "@/paraglide/messages.js";

/**
 * The same Changes window opened by Resolve of a configuration conflict.
 * An unreadable prepared root has no operational route: the selected conflict
 * obtains a one-file repair lease before mounting Changes.
 */
export function SpaceConfigChanges() {
  const [space, setSpace] = useState<SpaceInfo | null>(null);
  const [open, setOpen] = useState(false);
  const [repairOnly, setRepairOnly] = useState(false);
  const repair = useRef<ConfigRepairOpening | null>(null);
  const request = useRef(0);
  const activeRootPath = useSpace((state) => state.activeRootPath);
  const activeRootId = useSpace((state) => state.activeRootId);
  const degraded = useSpace((state) => state.activeRootDegradedRoute);

  useEffect(() => {
    function release() {
      request.current++;
      if (repair.current) endConfigRepair(repair.current);
      repair.current = null;
    }
    const unregister = registerSpaceConfigResolver((next) => {
      release();
      if (
        !degraded ||
        next.id !== activeRootId ||
        next.path !== activeRootPath
      ) {
        setRepairOnly(false);
        setSpace(next);
        setOpen(true);
        return;
      }
      const opening = getRootOpeningEpoch();
      const attempt = request.current;
      void beginConfigRepair(next.path, next.id).then(
        (lease) => {
          if (
            request.current !== attempt ||
            getRootOpeningEpoch() !== opening
          ) {
            endConfigRepair(lease);
            return;
          }
          repair.current = lease;
          activateConfigRepair(lease);
          setRepairOnly(true);
          setSpace(next);
          setOpen(true);
        },
        () => {
          if (request.current === attempt) toast.error(m.changes_load_failed());
        },
      );
    });
    return () => {
      unregister();
      if (repair.current) setOpen(false);
      release();
    };
  }, [degraded, activeRootId, activeRootPath]);

  if (!space) return null;
  return (
    <ChangesWindow
      target={fileChangesTarget({
        spacePath: space.path,
        projectPath: activeRootPath ?? space.path,
        path: SPACE_CONFIG_PATH,
      })}
      repairOnly={repairOnly}
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (!next) {
          request.current++;
          if (repair.current) endConfigRepair(repair.current);
          repair.current = null;
        }
      }}
    />
  );
}
