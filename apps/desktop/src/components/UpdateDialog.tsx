import { useT } from "../i18n";
import type { UpdaterStatus } from "../state/useUpdater";

type UpdateDialogProps = {
  status: UpdaterStatus;
  version: string | null;
  notes: string | null;
  percent: number;
  host: string;
  error: string | null;
  onInstall: () => void;
  onRetry: () => void;
  onManualDownload: () => void;
  onDismiss: () => void;
};

// Modal shown by the auto-updater. Reuses the close-dialog styling for a
// consistent centered card. Nothing renders for idle/checking (the startup
// check is silent until it finds something).
export function UpdateDialog({
  status, version, notes, percent, host, error, onInstall, onRetry, onManualDownload, onDismiss,
}: UpdateDialogProps) {
  const t = useT();
  if (status === "idle" || status === "checking") return null;

  const busy = status === "downloading" || status === "installing";
  const failed = status === "error" || status === "downloadError" || status === "installError";

  return (
    <div className="modal-overlay" onClick={busy ? undefined : onDismiss}>
      <div className="close-dialog" onClick={(event) => event.stopPropagation()}>
        {status === "available" ? (
          <>
            <strong className="close-dialog-title">
              {t("update.available", "发现新版本")} v{version}
            </strong>
            {notes ? (
              <p className="close-dialog-desc update-notes">{notes}</p>
            ) : (
              <p className="close-dialog-desc">{t("update.availableDesc", "建议更新到最新版本。")}</p>
            )}
            <div className="close-dialog-actions">
              <button type="button" className="ghost-action" onClick={onDismiss}>
                {t("update.later", "稍后")}
              </button>
              <button type="button" className="secondary-action" onClick={onInstall}>
                {t("update.installNow", "立即更新")}
              </button>
            </div>
          </>
        ) : null}

        {busy ? (
          <>
            <strong className="close-dialog-title">
              {status === "installing" ? t("update.installing") : t("update.downloading")}
            </strong>
            <div className="update-progress" aria-hidden="true">
              <span style={{ width: `${percent}%` }} />
            </div>
            <p className="close-dialog-desc">{host}{percent > 0 ? ` · ${percent}%` : ""}</p>
          </>
        ) : null}

        {status === "uptodate" ? (
          <>
            <strong className="close-dialog-title">{t("update.upToDate", "已是最新版本")}</strong>
            <div className="close-dialog-actions">
              <button type="button" className="secondary-action" onClick={onDismiss}>
                {t("common.close", "关闭")}
              </button>
            </div>
          </>
        ) : null}

        {failed ? (
          <>
            <strong className="close-dialog-title">
              {status === "downloadError" ? t("update.downloadFailed")
                : status === "installError" ? t("update.installFailed") : t("update.failed")}
            </strong>
            {status === "downloadError" ? <p className="close-dialog-desc">{t("update.downloadHint")}</p> : null}
            <p className="close-dialog-desc update-notes">{error}</p>
            <div className="close-dialog-actions">
              <button type="button" className="ghost-action" onClick={onDismiss}>
                {t("common.close", "关闭")}
              </button>
              <button type="button" className="ghost-action" onClick={onManualDownload}>
                {t("update.manualDownload")}
              </button>
              <button type="button" className="secondary-action" onClick={onRetry}>
                {t("common.retry", "重试")}
              </button>
            </div>
          </>
        ) : null}
      </div>
    </div>
  );
}
