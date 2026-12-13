import { describe, expect, it } from "vitest";
import { profileAppearance, skinSettings } from "./codexAppearance";

describe("Codex launch appearance", () => {
  it("preserves old profiles with or without the Dream Skin switch", () => {
    expect(profileAppearance({ launch_mode: "app" })).toBe("native");
    expect(profileAppearance({ launch_mode: "app", dream_skin_enabled: true })).toBe("full");
  });

  it.each(["native", "enhanced", "full"] as const)("round-trips %s and disables skins in CLI", (mode) => {
    const saved = skinSettings("app", mode);
    expect(profileAppearance({ launch_mode: "app", ...saved })).toBe(mode);
    expect(profileAppearance({ launch_mode: "cli", ...saved })).toBe("native");
    expect(skinSettings("cli", mode).dream_skin_enabled).toBe(false);
  });
});
