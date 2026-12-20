import type { RemoteFileTransferStatus } from './ipc.js';

/** Most files one drop may carry (mirrors `remote_file_transfer::MAX_FILES_PER_REQUEST`). */
export const MAX_DROP_FILES = 100;

/** Viewer-side banner copy for a file-drop status. Counts only: the overlay
 * never shows or logs a dropped file's name or path. */
export function fileDropViewerMessage(status: RemoteFileTransferStatus): string | null {
  if (status.role !== 'viewer') return null;
  const n = status.fileCount;
  const files = n === 1 ? '1 file' : `${n} files`;
  switch (status.status) {
    case 'awaitingConsent':
      return `Asking to send ${files}…`;
    case 'sending':
      return `Sending ${files}…`;
    case 'sent':
      return `Sent ${files}.`;
    case 'partial':
      return `Only ${files} went through.`;
    case 'receiving':
      return `Receiving ${files}…`;
    case 'saved':
      return `Saved ${files} to Downloads/Petal.`;
    case 'pullDenied':
      return status.reason === 'consent-timed-out'
        ? 'The sharer did not answer the copy request.'
        : status.reason === 'consent-denied'
          ? 'The sharer declined to share the copied files.'
          : 'The copied files could not be shared.';
    case 'denied':
      return status.reason === 'consent-timed-out'
        ? 'The sharer did not answer the file request.'
        : status.reason === 'not-authorized'
          ? 'Files can be dropped only while you control this window.'
          : 'The sharer declined the files.';
    case 'failed':
      return 'The files could not be sent.';
    default:
      return null;
  }
}

/** Local reason a drop cannot even be offered (null = go ahead). */
export function fileDropBlockedMessage(active: boolean, grantToken: string | null, paths: string[]): string | null {
  if (!active || !grantToken) return 'Take control of this window to drop files on it.';
  if (paths.length === 0) return null;
  if (paths.length > MAX_DROP_FILES) return `Drop at most ${MAX_DROP_FILES} files at once.`;
  return null;
}

/** Human size for the consent list. */
export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ['KB', 'MB', 'GB'];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value < 10 ? value.toFixed(1) : Math.round(value)} ${units[unit]}`;
}

/** Free file transfer over our own shares, as one control shows it. */
export interface FreeTransferCount {
  shared: number;
  enabled: number;
}

/** What a click asks for. While any share is on, the click is the way out. */
export function freeTransferNextEnabled(summary: FreeTransferCount): boolean {
  return summary.enabled === 0;
}

export function freeTransferLabel({ shared, enabled }: FreeTransferCount): string {
  if (enabled === 0) return 'Free file transfer is off: you approve every file. Click to turn on.';
  const where = shared > 1 ? ` for ${enabled} of ${shared} shares` : '';
  return `Free file transfer is on${where}: files move without asking you. Click to turn off.`;
}
