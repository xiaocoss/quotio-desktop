import type { CodexLaunchProfile } from "../types";

export type CodexAppearance = "native" | "enhanced" | "full";

export function profileAppearance(
  profile: Pick<CodexLaunchProfile, "launch_mode" | "dream_skin_enabled" | "dream_skin_mode">,
): CodexAppearance {
  if (profile.launch_mode === "cli" || !profile.dream_skin_enabled) return "native";
  return profile.dream_skin_mode ?? "full";
}

export function skinSettings(launchMode: string, appearance: CodexAppearance) {
  const enabled = launchMode === "app" && appearance !== "native";
  return {
    dream_skin_enabled: enabled,
    dream_skin_mode: enabled && appearance === "enhanced" ? "enhanced" : "full",
  } as const;
}
