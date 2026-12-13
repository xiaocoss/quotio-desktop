import { describe, expect, it } from "vitest";
import { profileModelOptions, proxyFailure } from "./codexModels";
import { compatibleReasoning } from "./codexReasoning";

describe("Codex profile model selection", () => {
  it("offers only proxy routes, including new models and exact prefixed IDs after refresh", () => {
    expect(profileModelOptions({ status: "ready", ids: ["gpt-5.5"] })).toEqual(["gpt-5.5"]);
    const ids = ["gpt-6.3-astra", "vendor/next", "other", "other"];
    expect(profileModelOptions({ status: "ready", ids })).toEqual(ids.slice(0, 3));
  });

  it("does not invent models when offline, unauthorized, editing or empty", () => {
    expect(profileModelOptions(proxyFailure("unauthorized"))).toEqual([]);
    expect(profileModelOptions(proxyFailure("unavailable"))).toEqual([]);
    expect(profileModelOptions({ status: "changed" })).toEqual([]);
    expect(profileModelOptions({ status: "ready", ids: [] })).toEqual([]);
    expect(proxyFailure("private detail")).toEqual({ status: "unavailable" });
  });

  it("reconciles unsupported levels but keeps valid or unrecognized provider settings", () => {
    expect(compatibleReasoning(["low", "high"], "ultra")).toEqual({ options: ["low", "high"], value: "high" });
    expect(compatibleReasoning(["medium", "max"], "high").value).toBe("medium");
    expect(compatibleReasoning(["low", "persistent"], "persistent").value).toBe("persistent");
    expect(compatibleReasoning([], "custom").value).toBe("custom");
  });
});
