import { describe, expect, it } from "vitest";
import { mockAppState, mockInvoke } from "../dev/mockBackend";
import { effectiveLogin, loginSettings, profileLogin } from "./codexLogin";

describe("Codex launch login", () => {
  it("keeps the account of an existing profile and rejects an empty choice", () => {
    expect(profileLogin({ bound_account: "codex-a" })).toEqual({ keep: false, account: "codex-a" });
    expect(loginSettings({ keep: false, account: " " })).toBeNull();
    expect(loginSettings({ keep: false, account: "" })).toBeNull();
  });

  it("round-trips the Codex login without retaining a stale account key", () => {
    const selection = profileLogin({ keep_codex_login: true, bound_account: "codex-a" });
    expect(selection.keep).toBe(true);
    const saved = loginSettings(selection);
    expect(saved).toEqual({ keep_codex_login: true, bound_account: "" });
    expect(profileLogin(saved!)).toEqual({ keep: true, account: "" });
  });

  it("can switch back to a bound account", () => {
    const draft = profileLogin({ keep_codex_login: true, bound_account: "codex-b" });
    expect(loginSettings({ ...draft, keep: false })).toEqual({ keep_codex_login: false, bound_account: "codex-b" });
  });

  it("shows the running login only on the active profile, including after a restart", () => {
    const profile = { id: "main", keep_codex_login: false };
    const active = { id: profile.id, keeps_login: true };
    expect(effectiveLogin(profile, active)).toBe(true);
    expect(effectiveLogin({ id: "other" }, active)).toBe(false);
    expect(effectiveLogin(profile, null)).toBe(false);
  });

  it("keeps the original login for just one launch in the desktop preview", async () => {
    const profile = mockAppState.settings.codex_profiles[0];
    const profileId = profile.id;
    const saved = { ...profile };
    await mockInvoke("codex_start", { profileId, keepLoginOnce: true });
    expect(await mockInvoke("codex_active_profile")).toEqual({ id: profileId, keeps_login: true });
    await mockInvoke("codex_stop");
    expect(await mockInvoke("codex_active_profile")).toBeNull();
    await mockInvoke("codex_start", { profileId });
    expect(await mockInvoke("codex_active_profile")).toEqual({ id: profileId, keeps_login: false });
    await mockInvoke("codex_stop");
    expect(profile).toEqual(saved);
  });
});
