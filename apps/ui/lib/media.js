// Why a picture, video or song cannot be had, in the few kinds that its card tells apart.

const PROBE_LIMIT_MS = 15_000;

export function isLocalMediaUrl(url) {
  return typeof url === 'string' && (url.startsWith('data:') || url.startsWith('blob:'));
}

/** Why a machine gave no address for a file. */
export function classifyMintError(err) {
  const { code, status, details = null, machine = null } = err || {};
  const said = { message: err?.message || '', hint: err?.hint || '', details, machine };
  if (details?.reason === 'too_large_for_inline' || status === 413) {
    return { ...said, code: 'too_large', status: status || 413 };
  }
  return { ...said, code: code || 'unreachable' };
}

function isOfKind(kind, contentType) {
  const base = String(contentType || '').split(';')[0].trim().toLowerCase();
  return base.startsWith(`${kind}/`) || (kind !== 'image' && base === 'application/ogg');
}

function withinLimit(promise) {
  let timer = null;
  const limit = new Promise((_, reject) => {
    timer = setTimeout(reject, PROBE_LIMIT_MS);
  });
  return Promise.race([promise, limit]).finally(() => clearTimeout(timer));
}

/** Why `el` could not show what is at `url`: `{code, ...}`, or null once `signal` says nobody asks any more. */
export async function inspectFailedMedia(link, kind, url, el, signal) {
  const asksLink = typeof link?.contentStatus === 'function';
  if (!asksLink && isLocalMediaUrl(url)) return { code: 'decode' };
  let st;
  try {
    if (asksLink) st = (await withinLimit(link.contentStatus(url))) || {};
    else {
      const res = await withinLimit(fetch(url, { method: 'HEAD', signal }));
      st = { status: res.status, content_type: res.headers.get('content-type') };
    }
  } catch {
    st = { error_code: 'network_error' };
  }
  if (signal?.aborted) return null;
  const { status = null, error_code: errorCode = null } = st;
  const said = { status, errorCode, message: st.error_message || '' };
  if (status === 413 || errorCode === 'too_large_for_inline') return { ...said, code: 'too_large', status: status || 413 };
  if (status === 403) return { ...said, code: 'denied' };
  if (status === 404 || status === 410 || st.ticket_live === false) return { ...said, code: 'not_found' };
  if (st.stream_failed) return { ...said, code: 'unreachable', errorCode: 'stream_failed' };
  if (st.request_count !== 0 && (status === 200 || status === 206) && isOfKind(kind, st.content_type)) {
    if (kind === 'image' || el?.error?.code !== 2) return { ...said, code: 'decode' };
    return { ...said, code: 'unreachable', errorCode: 'media_err_network' };
  }
  return { ...said, code: 'unreachable' };
}
