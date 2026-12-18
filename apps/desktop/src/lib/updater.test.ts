import type { Channel } from "@tauri-apps/api/core";
import type { DownloadEvent } from "@tauri-apps/plugin-updater";
import { afterEach, describe, expect, it, vi } from "vitest";
import { checkForUpdate, closeUpdate, downloadUpdate, installUpdate } from "./updater";

// Exercise the actual JS plugin against a fake native IPC boundary.
async function mockUpdate() {
  const download = vi.fn<(rid: number, channel: Channel<DownloadEvent>) => Promise<number>>();
  const install = vi.fn();
  const restart = vi.fn();
  const close = vi.fn();
  const invoke = async (command: string, args: Record<string, unknown>) => {
    switch (command) {
      case "check_app_update":
        return {
          currentVersion: "0.7.14", version: "0.7.15", rawJson: {},
          sources: [{ host: "ghfast.top", rid: 1 }, { host: "github.com", rid: 2 }, { host: "gh.ddlc.top", rid: 3 }],
        };
      case "plugin:updater|download": return download(args.rid as number, args.onEvent as Channel<DownloadEvent>);
      case "plugin:updater|install": return install(args);
      case "plugin:process|restart": return restart();
      case "plugin:resources|close": return close(args.rid);
      default: throw new Error(command);
    }
  };
  vi.stubGlobal("window", { __TAURI_INTERNALS__: { invoke, transformCallback: () => 1 } });
  const update = await checkForUpdate();
  if (!update) throw new Error("Expected a pending update");
  return { update, download, install, restart, close };
}

afterEach(() => vi.unstubAllGlobals());

describe("updater failover", () => {
  it("resets partial progress and installs only the successful download", async () => {
    const { update, download, install, restart, close } = await mockUpdate();
    download.mockImplementationOnce(async (_, channel) => {
      channel.onmessage({ event: "Started", data: { contentLength: 80 } });
      channel.onmessage({ event: "Progress", data: { chunkLength: 40 } });
      throw new Error("connection reset");
    }).mockResolvedValueOnce(42);

    const progress = vi.fn();
    const verified = await downloadUpdate(update, progress);
    expect(download.mock.calls.map(([rid]) => rid)).toEqual([1, 2]);
    // A late chunk from the failed source must not overwrite the new progress.
    download.mock.calls[0][1].onmessage({ event: "Progress", data: { chunkLength: 10 } });
    expect(progress.mock.calls.map(([value]) => value)).toEqual([
      { host: "ghfast.top", percent: 0 }, { host: "ghfast.top", percent: 50 },
      { host: "github.com", percent: 0 }, { host: "github.com", percent: 100 },
    ]);
    await installUpdate(verified);
    expect(install).toHaveBeenCalledExactlyOnceWith({ updateRid: 2, bytesRid: 42 });
    expect(restart).toHaveBeenCalledTimes(1);
    await closeUpdate(update);
    expect(close.mock.calls.flat()).toEqual([1, 2, 3]);
  });

  it("stops after all sources fail and never installs unverified bytes", async () => {
    const { update, download, install, restart } = await mockUpdate();
    download.mockRejectedValueOnce("TLS handshake failed (https://ghfast.top/https://github.com/x.msi)")
      .mockRejectedValueOnce("429 Too Many Requests")
      .mockImplementationOnce(async (_, channel) => {
        channel.onmessage({ event: "Finished" });
        throw new Error("Invalid signature");
      });
    const progress = vi.fn();
    await expect(downloadUpdate(update, progress)).rejects.toThrow(
      "ghfast.top · TLS handshake failed\ngithub.com · 429 Too Many Requests\ngh.ddlc.top · Invalid signature",
    );
    expect(progress).not.toHaveBeenCalledWith(expect.objectContaining({ percent: 100 }));
    expect(install).not.toHaveBeenCalled();
    expect(restart).not.toHaveBeenCalled();
  });

  it("does not switch sources or restart if installation fails", async () => {
    const { update, download, install, restart } = await mockUpdate();
    download.mockResolvedValueOnce(42);
    install.mockRejectedValueOnce(new Error("Permission denied"));
    const verified = await downloadUpdate(update, vi.fn());
    await expect(installUpdate(verified)).rejects.toThrow("Permission denied");
    expect(download).toHaveBeenCalledTimes(1);
    expect(install).toHaveBeenCalledTimes(1);
    expect(restart).not.toHaveBeenCalled();
  });
});
