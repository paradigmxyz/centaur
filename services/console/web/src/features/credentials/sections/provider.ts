/** Capitalizes provider names ("google" -> "Google"). */
export function providerLabel(provider: string): string {
  return provider.charAt(0).toUpperCase() + provider.slice(1).toLowerCase();
}

export function grantLabel(grant: string): string {
  if (grant === "github_app") return "GitHub App";
  if (grant === "gcp_workload_identity") return "GCP Workload Identity";
  return grant
    .split("_")
    .map((word) => word.charAt(0).toUpperCase() + word.slice(1))
    .join(" ");
}
