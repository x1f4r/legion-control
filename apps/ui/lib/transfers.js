// This device's own transfers, as they are now.

/**
 * Reads the transfers of `link` once and follows them, each time for `apply(list)`. An answer that
 * was asked for before the latest change is older than that change and never replaces it.
 * `read` asks once more, `stop` ends it.
 */
export function followTransfers(link, apply) {
  let alive = true;
  let asked = 0;
  let newest = 0;
  let latest = null;
  const take = (list, turn) => {
    if (!alive || !Array.isArray(list)) return;
    if (turn > newest) {
      newest = turn;
      latest = list;
    }
    apply(latest);
  };
  const read = () => {
    if (typeof link?.transfers !== 'function') return;
    const turn = (asked += 1);
    Promise.resolve(link.transfers())
      .then((list) => take(list, turn))
      .catch(() => {});
  };
  const off = typeof link?.onTransferEvent === 'function' ? link.onTransferEvent((list) => take(list, (asked += 1))) : null;
  read();
  return {
    read,
    stop() {
      alive = false;
      off?.();
    },
  };
}
