// Legacy agent configuration only. Launch profiles use the live proxy list.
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

export function profileModelOptions(proxy: ProxyModelState) {
  // Codex's catalog describes capabilities, not routes for this API key.
  // Keep the saved/manual value in the form, not among selectable routes.
  return proxy.status === "ready" ? [...new Set(proxy.ids)] : [];
}
