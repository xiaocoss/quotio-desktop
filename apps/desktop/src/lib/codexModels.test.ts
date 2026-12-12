import { describe, expect, it } from "vitest";
import { profileModelOptions, proxyFailure } from "./codexModels";
import { compatibleReasoning } from "./codexReasoning";

describe("Codex profile model selection", () => {
  it("keeps live models first, deduplicates and preserves custom IDs", () => {
    const live = { status: "ready" as const, ids: ["vendor/next", "other", "other"] };
    expect(profileModelOptions(live, ["gpt-next", "other"], " old ")).toEqual([
      { id: "vendor/next", listed: true }, { id: "other", listed: true },
      { id: "gpt-next", listed: false }, { id: "old", listed: false },
    ]);
  });

  it("prefers the local catalog offline and never labels suggestions as live", () => {
    expect(profileModelOptions(proxyFailure("unauthorized"), ["gpt-future"], ""))
      .toEqual([{ id: "gpt-future", listed: false }]);
    const empty = profileModelOptions({ status: "ready", ids: [] }, [], "");
    expect(empty).toContainEqual({ id: "gpt-6.3-astra", listed: false });
    expect(proxyFailure("private detail")).toEqual({ status: "unavailable" });
  });

  it("reconciles unsupported levels but keeps valid or unrecognized provider settings", () => {
    expect(compatibleReasoning(["low", "high"], "ultra")).toEqual({ options: ["low", "high"], value: "high" });
    expect(compatibleReasoning(["medium", "max"], "high").value).toBe("medium");
    expect(compatibleReasoning(["low", "persistent"], "persistent").value).toBe("persistent");
    expect(compatibleReasoning([], "custom").value).toBe("custom");
  });
});
