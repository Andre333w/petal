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
    case 'partial': {
      const why = fileTransferReasonText(status.reason);
      return status.totalCount
        ? `The sharer saved ${n} of ${status.totalCount} files${why ? `: ${why}` : '.'}`
        : `Only ${files} went through${why ? `: ${why}` : '.'}`;
    }
    case 'receiving':
      return `Receiving ${files}…`;
    case 'saved':
      return `The sharer saved ${files}.`;
    case 'pullDenied': {
      if (status.reason === 'consent-timed-out') return 'The sharer did not answer the copy request.';
      if (status.reason === 'consent-denied') return 'The sharer declined to share the copied files.';
      const why = fileTransferReasonText(status.reason);
      return why ? `The copied files could not be shared: ${why}.` : 'The copied files could not be shared.';
    }
    case 'denied':
      return status.reason === 'consent-timed-out'
        ? 'The sharer did not answer the file request.'
        : status.reason === 'not-authorized'
          ? 'Files can be dropped only while you control this window.'
          : status.reason === 'consent-denied' || !fileTransferReasonText(status.reason)
            ? 'The sharer declined the files.'
            : `The files were refused: ${fileTransferReasonText(status.reason)}.`;
    case 'failed': {
      const why = fileTransferReasonText(status.reason);
      return why ? `The files could not be sent: ${why}.` : 'The files could not be sent.';
    }
    default:
      return null;
  }
}

/** Plain words for a closed reason code (host result, refusal or local error). */
export function fileTransferReasonText(reason: string | undefined | null): string | null {
  switch (reason) {
    case 'size-mismatch':
      return 'the transfer broke off or the file changed';
    case 'write-failed':
      return "the sharer's disk did not accept the file";
    case 'no-free-name':
      return 'no free file name in the target folder';
    case 'not-authorized':
      return 'remote control ended';
    case 'unknown-file':
    case 'offer-expired':
      return 'the sharer no longer expected the file';
    case 'timed-out':
      return 'the transfer stalled';
    case 'no-destination':
      return 'the target folder is gone';
    case 'file-too-large':
      return 'a file is larger than 512 MB';
    case 'request-too-large':
      return 'more than 2 GB at once';
    case 'too-many-files':
      return `more than ${MAX_DROP_FILES} files at once`;
    case 'duplicate-name':
      return 'two files have the same name';
    case 'bad-name':
      return 'a file name is not allowed on Windows';
    case 'not-a-file':
      return 'folders cannot be sent yet';
    case 'unreadable':
      return 'a file could not be read';
    case 'busy':
      return 'the same file is already being copied';
    case 'too-many-pending':
      return 'too many requests are waiting for the sharer';
    default:
      return null;
  }
}

/** Banner text for a drop the viewer could not even send (`remote_file_drop_send` error). */
export function fileDropSendErrorMessage(error: unknown): string {
  const code = String(error);
  const local = code.startsWith('name-') ? 'bad-name' : code;
  const why = fileTransferReasonText(local);
  return why ? `The files were not sent: ${why}.` : 'The files could not be sent.';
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
