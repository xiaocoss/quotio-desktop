export function normalizeCodexReasoningLevels(payload: unknown): string[] | null {
  if (!Array.isArray(payload)) return null;

  const levels: string[] = [];
  const seen = new Set<string>();
  for (const value of payload) {
    if (typeof value !== "string") return null;
    const level = value.trim();
    if (!level) return null;
    if (!seen.has(level)) {
      seen.add(level);
      levels.push(level);
    }
  }
  return levels;
}

export function compatibleReasoning(levels: string[], requested: string) {
  const current = requested.trim() || "high";
  // No catalog match: keep a custom provider's saved effort. Never offer a
  // stale, unsupported effort when the model has provided a definitive list.
  if (!levels.length) {
    const options = [...new Set(["low", "medium", "high", "xhigh", current])];
    return { options, value: current };
  }
  const value = levels.includes(current) ? current : levels.includes("high") ? "high" : levels[0];
  return { options: levels, value };
}
