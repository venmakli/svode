import { SVG_SOURCE_LIMIT } from "../model/image-limits";
import type { HeldMedia } from "../model/types";

let sequence = 0;

/** For a sanitized, self-contained reader image only. Match Media's SVG byte limit. */
export function heldSvgSnapshot(
  name: string,
  {
    xml,
    width,
    height,
  }: {
    xml: string;
    width: number;
    height: number;
  },
): HeldMedia {
  return {
    key: `svg-snapshot:${++sequence}`,
    name,
    family: "image",
    async load() {
      if (![width, height].every((n) => Number.isSafeInteger(n) && n > 0)) {
        throw { kind: "malformed" };
      }
      const blob = new Blob([xml], { type: "image/svg+xml" });
      if (blob.size > SVG_SOURCE_LIMIT) throw { kind: "resource_limit" };
      const url = URL.createObjectURL(blob);
      return {
        url,
        snapshot: { width, height },
        mimeType: blob.type,
        sizeBytes: blob.size,
        release: () => URL.revokeObjectURL(url),
      };
    },
  };
}
