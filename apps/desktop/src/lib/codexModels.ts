// Only used when neither the proxy nor a local Codex catalog can supply IDs.
export const CODEX_OFFLINE_MODELS = ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.2-astra"];

export type ProxyModelState =
  | { status: "loading" | "changed" | "invalid_url" | "unauthorized" | "unavailable" | "invalid_response" }
  | { status: "ready"; ids: string[] };

export function proxyFailure(error: unknown): ProxyModelState {
  switch (error) {
    case "unauthorized":
    case "invalid_response":
    case "invalid_url":
      return { status: error };
    default:
      return { status: "unavailable" };
  }
}

export function profileModelOptions(proxy: ProxyModelState, catalog: string[], selected: string) {
  const live = new Set(proxy.status === "ready" ? proxy.ids : []);
  const suggestions = live.size || catalog.length ? catalog : CODEX_OFFLINE_MODELS;
  // Preserve aliases, prefixed IDs and saved models even when their upstream disappears.
  const ids = new Set([...live, ...suggestions, selected.trim()]);
  ids.delete("");
  return Array.from(ids, (id) => ({ id, listed: live.has(id) }));
}
