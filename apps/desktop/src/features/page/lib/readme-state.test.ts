import { expect, test } from "bun:test";
import { humanizeOwnerPath, isReadmeMissingError } from "./readme-state";

test("README owner state uses the directory name as fallback identity", () => {
  expect(humanizeOwnerPath("projects/design-system")).toBe("design system");
  expect(humanizeOwnerPath(".")).toBe("README");
});

test("README owner state classifies only path-specific missing errors", () => {
  expect(
    isReadmeMissingError(
      "File not found: projects/design/README.md",
      "projects/design/README.md",
    ),
  ).toBe(true);
  expect(
    isReadmeMissingError(
      "File not found: projects/other/README.md",
      "projects/design/README.md",
    ),
  ).toBe(false);
  expect(
    isReadmeMissingError(
      "Parser dependency not found for projects/design/README.md",
      "projects/design/README.md",
    ),
  ).toBe(false);
});

test("only a missing file of this Space and owner can offer README creation", () => {
  const missing = (path: string) =>
    isReadmeMissingError("File not found: " + path, "README.md", "/docs");
  expect(missing("README.md")).toBe(true);
  expect(missing("/docs/README.md")).toBe(true);
  expect(missing("/docs/Other/README.md")).toBe(false);
  expect(missing("Other/README.md")).toBe(false);
  expect(missing("/docs/README.md.old")).toBe(false);
  expect(missing("/other/README.md")).toBe(false);
  expect(
    isReadmeMissingError(
      new Error("File not found: \\\\?\\C:\\Doc\\Sub\\README.md"),
      "Sub/README.md",
      "C:\\Doc",
    ),
  ).toBe(true);
  expect(
    isReadmeMissingError(
      "File not found: C:\\Doc\\Sub\\Note.md",
      "Sub/Note.md",
    ),
  ).toBe(true);
  expect(
    isReadmeMissingError(
      "File not found: /server/Doc/README.md",
      "README.md",
      "svode-remote:project",
    ),
  ).toBe(true);
  expect(
    isReadmeMissingError(
      "Runtime unavailable. File not found: README.md",
      "README.md",
      "/docs",
    ),
  ).toBe(false);
  expect(
    isReadmeMissingError(
      { message: "File not found: README.md" },
      "README.md",
      "/docs",
    ),
  ).toBe(false);
});
