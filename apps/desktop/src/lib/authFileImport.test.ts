import { beforeEach, describe, expect, it, vi } from "vitest";
import { open } from "@tauri-apps/plugin-dialog";
import { readTextFile } from "@tauri-apps/plugin-fs";
import { invoke } from "./tauri";
import { importAuthFiles } from "./authFileImport";

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-fs", () => ({ readTextFile: vi.fn() }));
vi.mock("./tauri", () => ({ invoke: vi.fn() }));

describe("account JSON file selection", () => {
  beforeEach(() => vi.resetAllMocks());

  it("uses a native multi-file dialog, strips the BOM and sends only basenames", async () => {
    const paths = [String.raw`C:\测试\账号 1.JSON`, "/tmp/account.json"];
    vi.mocked(open).mockResolvedValue(paths);
    vi.mocked(readTextFile).mockResolvedValueOnce("\uFEFF{}").mockResolvedValueOnce("[]");
    const result = await importAuthFiles();
    expect(open).toHaveBeenCalledWith(expect.objectContaining({
      directory: false, multiple: true, filters: [{ name: "JSON", extensions: ["json"] }],
    }));
    expect(readTextFile).toHaveBeenNthCalledWith(1, paths[0]);
    expect(invoke).toHaveBeenNthCalledWith(1, "import_auth_file", { filename: "账号 1.JSON", content: "{}" });
    expect(invoke).toHaveBeenNthCalledWith(2, "import_auth_file", { filename: "account.json", content: "[]" });
    expect(result).toMatchObject({ imported: 2, failed: 0 });
  });

  it.each([
    ["macOS", "/Users/测试用户/Downloads/账号 备份/Cafe\u0301.JSON", "Cafe\u0301.JSON"],
    ["Linux", "/home/test/下载/资料\\账号.json", "资料\\账号.json"],
    ["Windows", String.raw`\\server\shared folder\账号.json`, "账号.json"],
  ])("can reopen after cancellation on %s and read the exact selected path", async (_, path, filename) => {
    vi.mocked(open).mockResolvedValueOnce(null).mockResolvedValueOnce([]).mockResolvedValueOnce([path]);
    expect(await importAuthFiles()).toBeNull();
    expect(await importAuthFiles()).toBeNull();
    expect(open).toHaveBeenCalledTimes(2);
    expect(readTextFile).not.toHaveBeenCalled();
    expect(invoke).not.toHaveBeenCalled();
    vi.mocked(readTextFile).mockResolvedValue("{}");
    expect(await importAuthFiles()).toMatchObject({ imported: 1, failed: 0 });
    expect(readTextFile).toHaveBeenCalledWith(path);
    expect(invoke).toHaveBeenCalledWith("import_auth_file", { filename, content: "{}" });
  });

  it("distinguishes a dialog failure from cancellation", async () => {
    vi.mocked(open).mockRejectedValue(new Error("dialog failed"));
    await expect(importAuthFiles()).rejects.toThrow("dialog failed");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("continues after read and write errors and never leaks raw errors", async () => {
    vi.mocked(open).mockResolvedValue(["file.txt", "unreadable.json", "bad.json", "ok.json"]);
    vi.mocked(readTextFile).mockRejectedValueOnce(new Error("private path")).mockResolvedValue("{}");
    vi.mocked(invoke).mockRejectedValueOnce(new Error("private content"));
    const result = await importAuthFiles();
    expect(result).toMatchObject({ imported: 1, failed: 3 });
    expect(result?.firstError).not.toContain("private");
    expect(readTextFile).toHaveBeenCalledTimes(3);
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it("awaits the backend result for browser-selected files without opening a desktop dialog", async () => {
    vi.mocked(invoke).mockRejectedValue(new Error("private content"));
    const result = await importAuthFiles([{ name: "a.json", text: async () => "{}" }]);
    expect(result).toMatchObject({ imported: 0, failed: 1 });
    expect(result?.firstError).not.toContain("private");
    expect(open).not.toHaveBeenCalled();
  });
});
