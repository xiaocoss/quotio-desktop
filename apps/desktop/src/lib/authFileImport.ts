import { open } from "@tauri-apps/plugin-dialog";
import { readTextFile } from "@tauri-apps/plugin-fs";
import { invoke } from "./tauri";

type AuthFileSource = Pick<File, "name" | "text">;

async function selectAuthFiles(): Promise<AuthFileSource[]> {
  const selected = await open({
    title: "选择账号 JSON 文件",
    directory: false,
    multiple: true,
    filters: [{ name: "JSON", extensions: ["json"] }],
  });
  // The dialog grants read access to the selected paths. Only send basenames
  // to the existing import command and read one file at a time.
  return (selected ?? []).map((path) => ({
    // Backslashes are valid filename characters on macOS and Linux.
    name: path.split(path.startsWith("/") ? "/" : /[\\/]/).pop() ?? "",
    text: () => readTextFile(path),
  }));
}

/** Browser preview supplies File objects. Desktop opens a parented native dialog. */
export async function importAuthFiles(browserFiles?: readonly AuthFileSource[]) {
  const files = browserFiles ?? await selectAuthFiles();
  if (!files.length) return null;

  let imported = 0;
  let firstError = "";
  for (const file of files) {
    if (!/\.json$/i.test(file.name)) {
      firstError ||= "仅支持 JSON 文件";
      continue;
    }
    let content: string;
    try {
      content = (await file.text()).replace(/^\uFEFF/, "");
    } catch {
      firstError ||= "无法读取文件，请检查文件权限";
      continue;
    }
    try {
      await invoke("import_auth_file", { filename: file.name, content });
      imported += 1;
    } catch {
      // Error details can include local paths or credential data.
      firstError ||= "请检查 JSON 内容和账号目录的写入权限";
    }
  }
  return { imported, failed: files.length - imported, firstError };
}
