// Bounded LRU thumbnail cache in memory, keyed by machine, path, mtime, and size.

export function thumbCacheKey(machine, path, mtime = '', size = 128) {
  return `${machine}\0${path}\0${mtime || ''}\0${size}`;
}

export function createThumbCache({ maxEntries = 180, maxBytes = 4 * 1024 * 1024 } = {}) {
  const entries = new Map();
  let totalBytes = 0;

  function estimateBytes(item) {
    if (!item) return 0;
    return (item.url?.length || 0) * 2 + 64;
  }

  function evictIfNeeded() {
    while (entries.size > maxEntries || totalBytes > maxBytes) {
      const oldestKey = entries.keys().next().value;
      if (oldestKey === undefined) break;
      const old = entries.get(oldestKey);
      entries.delete(oldestKey);
      totalBytes = Math.max(0, totalBytes - estimateBytes(old));
    }
  }

  return {
    get(key) {
      if (entries.has(key)) {
        const val = entries.get(key);
        // Refresh LRU order.
        entries.delete(key);
        entries.set(key, val);
        return val;
      }
      return null;
    },

    set(key, value) {
      if (entries.has(key)) {
        const old = entries.get(key);
        totalBytes = Math.max(0, totalBytes - estimateBytes(old));
        entries.delete(key);
      }
      entries.set(key, value);
      totalBytes += estimateBytes(value);
      evictIfNeeded();
    },

    has(key) {
      return entries.has(key);
    },

    size() {
      return entries.size;
    },

    bytes() {
      return totalBytes;
    },

    clear() {
      entries.clear();
      totalBytes = 0;
    },

    renameMachine(fromName, toName) {
      if (!fromName || !toName || fromName === toName) return false;
      const fromPrefix = `${fromName}\0`;
      const toPrefix = `${toName}\0`;
      let moved = false;
      const snapshot = Array.from(entries.entries());
      for (const [key, val] of snapshot) {
        if (!key.startsWith(fromPrefix)) continue;
        const nextKey = toPrefix + key.slice(fromPrefix.length);
        entries.delete(key);
        totalBytes = Math.max(0, totalBytes - estimateBytes(val));
        if (!entries.has(nextKey)) {
          entries.set(nextKey, val);
          totalBytes += estimateBytes(val);
        }
        moved = true;
      }
      return moved;
    },
  };
}
