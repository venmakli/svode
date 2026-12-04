const URL_REGEX =
  /^(https?:\/\/|ssh:\/\/|git:\/\/|file:\/\/)\S+|^[\w.-]+@[\w.-]+:\S+$/;

export function isProjectCloneUrlValid(url: string): boolean {
  if (!URL_REGEX.test(url) || /\s|%0[ad]|%00/i.test(url) || url.includes("\0"))
    return false;
  if (/^https?:\/\//i.test(url)) {
    try {
      const parsed = new URL(url);
      return (
        !parsed.username &&
        !parsed.password &&
        !parsed.search &&
        !parsed.hash &&
        !url.split("://")[1]?.split("/")[0]?.includes("@")
      );
    } catch {
      return false;
    }
  }
  if (url.includes("://")) {
    if (/[?#]/.test(url)) return false;
    try {
      return !new URL(url).password;
    } catch {
      return false;
    }
  }
  return true;
}

export function projectNameFromCloneUrl(url: string, fallback = "project") {
  return (
    url
      .split("/")
      .pop()
      ?.replace(/\.git$/, "") || fallback
  );
}

export function projectCloneTargetPath(
  targetFolder: string,
  url: string,
): string {
  const repoName = projectNameFromCloneUrl(url, "");
  return targetFolder && repoName ? `${targetFolder}/${repoName}` : "";
}
