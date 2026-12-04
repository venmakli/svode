/** A deterministic refusal before an incompatible version can be accepted. */
export function isGitVersionAuthorConflict(error: unknown): boolean {
  return Boolean(
    error &&
      typeof error === "object" &&
      "kind" in error &&
      error.kind === "git_version_author_conflict",
  );
}
