import { invoke } from "@tauri-apps/api/core";
import type { Update } from "@tauri-apps/plugin-updater";

type UpdateMetadata = Omit<ConstructorParameters<typeof Update>[0], "rid">;
type NativeUpdate = UpdateMetadata & { sources: { host: string; rid: number }[] };
export type AvailableUpdate = Pick<UpdateMetadata, "version" | "body"> & {
  sources: { host: string; handle: Update }[];
};
export type DownloadProgress = { host: string; percent: number };

export async function checkForUpdate(): Promise<AvailableUpdate | null> {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return null;
  const { Update } = await import("@tauri-apps/plugin-updater");
  const result = await invoke<NativeUpdate | null>("check_app_update");
  if (!result) return null;
  const { sources, ...metadata } = result;
  return {
    version: metadata.version,
    body: metadata.body,
    sources: sources.map(({ host, rid }) => ({ host, handle: new Update({ ...metadata, rid }) })),
  };
}

export function closeUpdate(update: AvailableUpdate) {
  return Promise.allSettled(update.sources.map(({ handle }) => handle.close()));
}

// download() resolves only after the native plugin has verified the signature.
// Keep installation outside this loop so it can never run twice on failover.
export async function downloadUpdate(
  update: AvailableUpdate,
  onProgress: (progress: DownloadProgress) => void,
): Promise<Update> {
  const errors: string[] = [];
  for (const { host, handle } of update.sources) {
    let downloaded = 0;
    let total = 0;
    let percent = 0;
    let active = true;
    onProgress({ host, percent });
    try {
      await handle.download((event) => {
        if (!active) return;
        if (event.event === "Started") total = event.data.contentLength ?? 0;
        if (event.event !== "Progress" || !total) return;
        downloaded += event.data.chunkLength;
        const next = Math.min(99, Math.floor((downloaded / total) * 100));
        if (next !== percent) {
          percent = next;
          onProgress({ host, percent });
        }
      });
      onProgress({ host, percent: 100 });
      return handle;
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause);
      errors.push(`${host} · ${message.replace(/\s*\(https?:\/\/\S+\)$/, "")}`);
    } finally {
      // Late channel messages from a previous source must not reset progress.
      active = false;
    }
  }
  throw new Error(errors.join("\n"));
}

export async function installUpdate(verified: Update): Promise<void> {
  await verified.install();
  const { relaunch } = await import("@tauri-apps/plugin-process");
  await relaunch();
}
