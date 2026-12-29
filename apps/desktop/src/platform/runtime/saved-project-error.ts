/** A refused address invalidates previously readable content. A transient
 * loss of transport alone does not revoke the registration. */
export function savedProjectAccessDenied(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  if (
    "class" in error &&
    (error.class === "address_denied" || error.class === "projection_denied")
  )
    return true;
  return "kind" in error && error.kind === "repository_access_denied";
}
