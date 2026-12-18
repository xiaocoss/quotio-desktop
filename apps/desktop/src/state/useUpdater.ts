import { useCallback, useEffect, useRef, useState } from "react";
import {
  checkForUpdate, closeUpdate, downloadUpdate, installUpdate,
  type AvailableUpdate, type DownloadProgress,
} from "../lib/updater";

export type UpdaterStatus =
  | "idle"
  | "checking"
  | "available"
  | "downloading"
  | "installing"
  | "uptodate"
  | "error"
  | "downloadError"
  | "installError";

// Startup checks are silent. A manual check also reports failures and "up to date".
export function useUpdater() {
  const [status, setStatus] = useState<UpdaterStatus>("idle");
  const [update, setUpdate] = useState<AvailableUpdate | null>(null);
  const [progress, setProgress] = useState<DownloadProgress>({ host: "", percent: 0 });
  const [error, setError] = useState<string | null>(null);
  const requestId = useRef(0);

  useEffect(() => () => {
    if (update) void closeUpdate(update);
  }, [update]);

  const check = useCallback(async (manual = false) => {
    const id = ++requestId.current;
    setStatus("checking");
    setUpdate(null);
    setError(null);
    try {
      const result = await checkForUpdate();
      if (id !== requestId.current) {
        if (result) void closeUpdate(result);
        return;
      }
      setUpdate(result);
      setStatus(result ? "available" : manual ? "uptodate" : "idle");
    } catch (cause) {
      if (id !== requestId.current) return;
      setError(cause instanceof Error ? cause.message : String(cause));
      setStatus(manual ? "error" : "idle");
    }
  }, []);

  const install = useCallback(async () => {
    if (!update) return;
    setStatus("downloading");
    setError(null);
    let verified;
    try {
      verified = await downloadUpdate(update, setProgress);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      setStatus("downloadError");
      return;
    }
    setStatus("installing");
    try {
      await installUpdate(verified);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      setStatus("installError");
    }
  }, [update]);

  const retry = useCallback(() => {
    if (status === "downloadError") void install();
    else void check(true);
  }, [status, install, check]);

  const dismiss = useCallback(() => {
    setStatus("idle");
    setUpdate(null);
  }, []);

  useEffect(() => {
    void check(false);
    return () => { requestId.current++; };
  }, [check]);

  return {
    status, version: update?.version ?? null, notes: update?.body ?? null,
    ...progress, error, check, install, retry, dismiss,
  };
}
