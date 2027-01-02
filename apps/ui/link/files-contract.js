/**
 * Optional file and device-transfer methods on a Legion `link`.
 *
 * The core link surface (`kind`, `state`, `tools`, `call`) is always present. The methods below
 * are optional capabilities that each host implements when available so the UI can feature-detect
 * them cleanly without breaking against older nodes or hosts that have not implemented them yet.
 *
 * Every transfer method returns control immediately (non-blocking) with a transfer id; progress
 * runs in the background (native foreground service on Android, background queue on desktop, or
 * browser download in HTTP mode) and appears in Activity.
 *
 * @typedef {Object} ContentUrlRequest
 * @property {string} machine - Fleet machine holding the file.
 * @property {string} path - Full path on that machine.
 * @property {boolean} [download=false] - When true, forces `Content-Disposition: attachment`.
 * @property {AbortSignal} [signal] - Optional abort signal so closing a viewer stops loading.
 *
 * @typedef {Object} ContentUrlResult
 * @property {string} url - Ticketed content address for `<img>`, `<video>`, `<audio>`, or download.
 * @property {number | null} [expires_in] - Ticket lifetime in seconds.
 *
 * @typedef {'queued' | 'running' | 'paused' | 'cancelling' | 'done' | 'failed' | 'cancelled'} DeviceTransferState
 *
 * @typedef {Object} DeviceTransfer
 * @property {string} id - Stable transfer identifier.
 * @property {'download' | 'upload'} direction - Whether bytes move to or from this device.
 * @property {string} machine - Peer machine name.
 * @property {string} path - Remote path on `machine`.
 * @property {string} name - Display file name.
 * @property {string | null} [localPath] - Device destination/source path (shown in technical mode).
 * @property {string | null} [mime] - File MIME type when known.
 * @property {DeviceTransferState} state - Current queue state.
 * @property {number} bytes_done - Bytes transferred so far.
 * @property {number} bytes_total - Total file size in bytes.
 * @property {number | null} [rate] - Current transfer speed in bytes/second.
 * @property {{ code?: string, message: string, hint?: string, reason?: string, details?: object } | string | null} [error] - Reason when failed.
 * @property {string} created - ISO-8601 creation timestamp.
 * @property {string | null} [finished] - ISO-8601 completion timestamp when terminal.
 * @property {string | null} [hash] - Verified BLAKE3 hash (shown in technical mode).
 * @property {boolean} [canOpen] - Whether tapping the finished row opens the local file.
 * @property {{ code?: string, message: string, hint?: string, reason?: string, details?: object } | null} [openError] - Error if opening externally failed after finishing.
 * @property {boolean} [openExternally] - True when started by "Open in another app" into the cache.
 * @property {'user' | 'wifi_only' | 'background' | 'fgs_timeout' | 'stalled'} [pausedReason] - Why a paused transfer waits.
 * @property {string} [batch] - Batch of uploads started together (a share, or several picked files):
 *   its members post one notification between them when the last one ends.
 * @property {{ names: string[], count: number, total: number } | null} [unsent] - Of a folder that
 *   ended with only some of its files there: how many are not, and the names of those refused.
 * @property {boolean} [unsure] - True when it ended without an answer to its last step, so that more
 *   may have arrived than is known.
 * @property {'preparing' | 'sending'} [phase] - While an upload runs: `preparing` is the check of the
 *   file before any byte is sent (`bytes_done` stays 0), then `sending`.
 * @property {number} [phase_bytes] - Bytes of the file checked so far while `phase` is `preparing`.
 *
 * @typedef {Object} ContentUrlStatus
 * @property {number} request_count - Number of requests served for this ticket URL.
 * @property {number | null} [status] - Most recent HTTP status code.
 * @property {string | null} [content_type] - Most recent response Content-Type header.
 * @property {boolean} stream_failed - True if any streaming body aborted mid-stream.
 * @property {string | null} [error_code] - Structured Legion error code from an error body.
 * @property {string | null} [error_message] - Error message from an error body.
 * @property {boolean} ticket_live - True while the ticket is live in the table.
 *
 * @typedef {Object} OptionalFileLinkMethods
 *
 * @property {(req: ContentUrlRequest) => Promise<ContentUrlResult>} [contentUrl]
 *   Mint a short-lived read-only ticketed content address for viewing or browser download.
 *   In the HTTP door this calls `POST /v1/content`; in the native app it calls `content_url`.
 *
 * @property {(url: string) => Promise<ContentUrlStatus | null>} [contentStatus]
 *   Inspect the local content server's observed HTTP status and stream health for `url`.
 *
 * @property {(url: string) => Promise<boolean>} [revokeContentUrl]
 *   Immediately revoke a previously minted content URL when the viewer closes, switches files,
 *   or tears down a media element.
 *
 * @property {(req: { machine: string, path: string, name?: string, size?: number, mime?: string }) => Promise<{ id: string }>} [download]
 *   Enqueue a non-blocking download to this device's Downloads folder and return `{ id }` at once.
 *   In the browser HTTP link, opens/triggers a download link to `contentUrl({ ..., download: true })`.
 *   Hidden in the UI when absent.
 *
 * @property {(req: { machine: string, dir: string, files?: Array<{ name: string, size?: number, path?: string }> }) => Promise<{ id: string, ids?: string[], count?: number } | null>} [upload]
 *   Open the device's file picker (or accept pre-selected files in tests), enqueue upload(s) to
 *   `machine:dir` via the bulk pipe, and return `{ id }` at once. Returns `null` if cancelled.
 *   Hidden in the UI when absent.
 *
 * @property {(req: { machine: string, path: string, name?: string, size?: number, mime?: string }) => Promise<{ id?: string, ok?: boolean, openedImmediately?: boolean }>} [openExternally]
 *   Hand a remote file to the device's system chooser (downloading to cache on native or reusing
 *   an unchanged cached copy immediately). Hidden in the UI when absent.
 *
 * @property {() => Promise<DeviceTransfer[]>} [transfers]
 *   List queued, running, paused, finished, and failed device-side transfers for Activity.
 *
 * @property {(id: string, action: 'pause' | 'resume' | 'cancel') => Promise<DeviceTransfer>} [transferControl]
 *   Pause, resume (from partial file), or cancel a device-side transfer.
 *
 * @property {(id: string) => Promise<{ ok?: boolean, viewer?: { machine: string, path: string } } | void>} [openTransfer]
 *   Open a finished download on this device (native viewer/chooser, or returns viewer route in mock).
 *
 * @property {(listener: (transfers: DeviceTransfer[]) => void) => () => void} [onTransferEvent]
 *   Subscribe to live device transfer queue progress and state updates. Returns an unsubscribe fn.
 *
 * @property {{
 *   pending: () => Promise<object | null>,
 *   send: (req: { id: string, machine: string, dir: string }) => Promise<{ batch: string, ids: string[], count: number, notifications: boolean }>,
 *   discard: (id: string) => Promise<void>,
 *   watch: (listener: () => void) => () => void,
 *   leave: () => void,
 * }} [share]
 *   Android and iOS: what another app shared with Legion. `pending` returns the held share's summary
 *   (names, sizes, and where it was last sent; never a device path), `send` queues its items as
 *   one batch to `machine:dir` and returns their transfer ids in item order, `discard` cancels
 *   what is unfinished and lets the share go, `watch` calls back when a new share arrives, and
 *   `leave` returns to the app the person shared from.
 *
 * @property {(on: boolean, options?: { orientation?: 'landscape' | 'portrait' | 'none', element?: Element | null, video?: HTMLVideoElement | null }) => Promise<{ active: boolean, mode?: string, fullscreen?: boolean } | boolean | void>} [immersive]
 *   Enter or leave full-screen / hidden-system-bars mode for the viewer.
 *
 * @property {(options?: { element?: Element | null, video?: HTMLVideoElement | null }) => boolean} [canImmersive]
 *   Reports whether this platform or browser can enter immersive full screen. When false, the
 *   full-screen button is omitted rather than disabled.
 *
 * @property {(listener: (active: boolean) => void) => () => void} [onImmersiveChange]
 *   Subscribe to platform-initiated full-screen exits (such as browser Esc or window controls).
 *
 * @property {(on: boolean) => Promise<boolean | void> | void} [keepScreenOn]
 *   Keep the display awake while a video plays and release the hold on pause, end, or close.
 *
 * @property {(kind: 'tick' | 'tap') => void} [haptic]
 *   Trigger light native tactile feedback (`'tick'` for state transitions, `'tap'` reserved).
 *   Present only on Android and iOS/iPadOS; absent on desktop and browser.
 */
