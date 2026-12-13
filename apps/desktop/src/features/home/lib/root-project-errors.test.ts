import { expect, test } from "bun:test";
import * as m from "@/paraglide/messages.js";
import { getRootProjectErrorDescription } from "./root-project-errors";

test("folder refusals suggest the action for that specific source", () => {
  expect(m.home_project_routine_history_missing()).toContain(
    m.home_clone_project(),
  );
  expect(m.home_project_folder_uninitialized()).toContain(
    m.home_create_project(),
  );
  expect(
    getRootProjectErrorDescription({
      kind: "project_routine_history_missing",
      message: "server fallback",
    }),
  ).toBe(m.home_project_routine_history_missing());
  expect(
    getRootProjectErrorDescription({ kind: "project_folder_uninitialized" }),
  ).toBe(m.home_project_folder_uninitialized());
  expect(
    getRootProjectErrorDescription({ kind: "io", message: "Access denied" }),
  ).toBe("Access denied");
  expect(getRootProjectErrorDescription("File not found")).toBe(
    "File not found",
  );
});
