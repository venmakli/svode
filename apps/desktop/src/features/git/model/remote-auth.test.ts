import { expect, test } from "bun:test";
import {
  gitAuthChallengeFromRemoteUrl,
  isGitAuthRequiredError,
} from "./remote-auth";

test("gitAuthChallengeFromRemoteUrl redacts credentials and keeps scope", () => {
  const challenge = gitAuthChallengeFromRemoteUrl({
    remoteUrl: "https://user:secret@example.com/org/repo.git",
    operation: "clone",
    detail:
      "fatal: Authentication failed for https://user:secret@example.com/org/repo.git",
  });

  expect(challenge.operation).toBe("clone");
  expect(challenge.authMethod).toBe("https");
  expect(challenge.remoteUrl).toBe("https://***@example.com/org/repo.git");
  expect(challenge.host).toBe("example.com");
  expect(challenge.repository).toBe("org/repo");
  expect(challenge.detail?.includes("secret")).toBe(false);
});

test("isGitAuthRequiredError recognizes Tauri git auth errors", () => {
  expect(
    isGitAuthRequiredError("Git auth required: terminal prompts disabled"),
  ).toBe(true);
  expect(isGitAuthRequiredError("ordinary clone failure")).toBe(false);
});

test("unsafe remote query is never projected, while credential-free SSH login identifies the original target", () => {
  const blocked = gitAuthChallengeFromRemoteUrl({
    remoteUrl: "https://fixture.invalid/repo.git?credential=synthetic-secret",
    operation: "sync",
    detail: "synthetic-secret",
  });
  expect(blocked.remoteUrl).toBeNull();
  expect(JSON.stringify(blocked).includes("synthetic-secret")).toBe(false);
  expect(
    gitAuthChallengeFromRemoteUrl({
      remoteUrl: "ssh://git@fixture.invalid/repo.git",
      operation: "clone",
    }).remoteUrl,
  ).toBe("ssh://git@fixture.invalid/repo.git");
});
