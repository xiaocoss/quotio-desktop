import type { CodexLaunchProfile } from "../types";

type LoginSettings = Pick<CodexLaunchProfile, "bound_account" | "keep_codex_login">;
export type LoginDraft = { keep: boolean; account: string };
export type ActiveCodexLaunch = { id: string; keeps_login: boolean };

export function profileLogin(profile: LoginSettings): LoginDraft {
  return { keep: !!profile.keep_codex_login, account: profile.bound_account };
}

export function loginSettings({ keep, account }: LoginDraft): LoginSettings | null {
  if (!keep && !account.trim()) return null;
  return { keep_codex_login: keep, bound_account: keep ? "" : account };
}

export function effectiveLogin(
  profile: Pick<CodexLaunchProfile, "id" | "keep_codex_login">,
  active: ActiveCodexLaunch | null,
) {
  return active?.id === profile.id ? active.keeps_login : !!profile.keep_codex_login;
}
