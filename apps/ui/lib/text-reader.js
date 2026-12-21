// fs.read works in bytes. The node can shorten a read to avoid splitting a UTF-8 character.
export const TEXT_CHUNK_BYTES = 128 * 1024;
const READER_KEY = 'legion.files.reader.v1';
const MAX_POSITIONS = 40;

export function textPage(res, offset, length = TEXT_CHUNK_BYTES, previousSize = 0) {
  if (res?.encoding === 'base64') throw new Error('This part of the file is not plain text.');
  const content = res?.content;
  const count = res?.length ?? new TextEncoder().encode(content).length;
  const end = offset + count;
  if (typeof content !== 'string' || (res.offset ?? offset) !== offset ||
      !Number.isSafeInteger(count) || count < content.length || count > length ||
      (!count && !res.eof) || (!content && count)) {
    throw new Error('Could not read this part of the file.');
  }
  // fs.read stats the file before reading. An append can outpace that stat and
  // virtual files can report zero bytes. A non-EOF read guarantees one more byte.
  const size = res.eof ? end : Math.max(res.size || previousSize, end + 1);
  if (!Number.isSafeInteger(res.size) || res.size < 0 || !Number.isSafeInteger(size) ||
      size < previousSize || (offset > 0 && !count)) {
    throw new Error('The file changed. Close it and open it again.');
  }
  return { offset, end, size, content };
}

// Only arbitrary seeks and reads going backwards can begin mid-character. For such a read
// the node returns base64. Retry once on the next UTF-8 boundary, never rendering binary data.
export async function readTextRange(read, offset, end, size, alignStart) {
  let res = await read(offset, end - offset);
  if (alignStart && offset > 0 && res.encoding === 'base64') {
    let prefix;
    try {
      prefix = atob(res.content.slice(0, 4));
    } catch {
      throw new Error('Could not read this part of the file.');
    }
    let skip = 0;
    while ((prefix.charCodeAt(skip) & 0xc0) === 0x80) skip++;
    if (skip && offset + skip < end) {
      offset += skip;
      res = await read(offset, end - offset);
    }
  }
  return textPage(res, offset, end - offset, size);
}

export function readReaderSettings(storage) {
  try {
    const { fontSize, positions } = JSON.parse(storage?.getItem(READER_KEY) || '{}');
    return {
      fontSize: Number.isInteger(fontSize) && fontSize % 2 === 0 && fontSize >= 12 && fontSize <= 28 ? fontSize : 16,
      positions: Array.isArray(positions) ? positions.slice(0, MAX_POSITIONS) : [],
    };
  } catch {
    return { fontSize: 16, positions: [] };
  }
}

export function saveReaderSettings(storage, key, fontSize, progress) {
  const positions = readReaderSettings(storage).positions.filter((item) => item?.key !== key);
  if (progress > 0 && progress <= 1) positions.unshift({ key, progress });
  try {
    storage?.setItem(READER_KEY, JSON.stringify({ fontSize, positions: positions.slice(0, MAX_POSITIONS) }));
  } catch {
    // Reading still works with storage disabled or full.
  }
}
