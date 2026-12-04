import { expect, test } from "bun:test";
import type { Page } from "@/features/page";
import { resolveGalleryCover } from "./resolve-gallery-cover";

test("Gallery consumes canonical colocated and inherited legacy cover paths in the same Space-relative format", () => {
  for (const spacePath of [
    "/project/notes",
    'svode-remote:["machine","project","space","notes"]',
  ]) {
    for (const path of ["Plans/Item/cover.png", "../.assets/old.png"]) {
      const item: Page = {
        path: "Plans/Item/README.md",
        body: "",
        meta: {
          title: "Item",
          created: "",
          updated: "",
          icon: null,
          extra: {},
          cover: { type: "image", path, position: 72 },
        },
      };
      expect(
        resolveGalleryCover({
          item,
          cardCover: ["cover", "title"],
          schema: { columns: [] },
          spacePath,
        }),
      ).toEqual({ kind: "image", src: path, position: 72 });
    }
  }
});
