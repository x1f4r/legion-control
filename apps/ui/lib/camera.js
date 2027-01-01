// The camera as a pairing screen needs it: whether there is one, and what it sees as small grey
// pictures. Reading the code out of them is the native app's work.

/** Most pixels along one side of what is read. */
const FRAME_SIDE = 1080;
const PICKED_KEY = 'legion.camera.v1';

/** True when this page can ask for a camera and the computer has one. */
export async function hasCamera(nav = navigator) {
  const media = nav?.mediaDevices;
  if (typeof media?.getUserMedia !== 'function' || typeof media.enumerateDevices !== 'function') return false;
  try {
    return (await media.enumerateDevices()).some((device) => device.kind === 'videoinput');
  } catch {
    return false;
  }
}

/**
 * The part of a camera picture to read: the square in its middle, where the frame on screen is, and
 * the side to draw it at. An invite is a dense code, so its pixels are only given up when there are
 * more than a camera's usual ones.
 */
export function readSquare(width, height, most = FRAME_SIDE) {
  const side = Math.min(width, height);
  return { x: (width - side) >> 1, y: (height - side) >> 1, side, size: Math.min(side, most) };
}

/** One brightness byte for each pixel of an RGBA picture, in base64. */
export function lumaBase64(rgba) {
  const grey = new Uint8Array(rgba.length >> 2);
  for (let i = 0, at = 0; i < grey.length; i += 1, at += 4) {
    grey[i] = (rgba[at] * 77 + rgba[at + 1] * 150 + rgba[at + 2] * 29) >> 8;
  }
  let text = '';
  for (let at = 0; at < grey.length; at += 0x8000) {
    text += String.fromCharCode.apply(null, grey.subarray(at, at + 0x8000));
  }
  return btoa(text);
}

/** What to tell the person when the camera does not start. */
export function cameraProblem(error, platform = '') {
  const name = String(error?.name || '');
  if (name === 'NotAllowedError' || name === 'SecurityError') {
    if (platform.startsWith('Mac')) {
      return 'Allow Legion to use the camera in System Settings, Privacy & Security.';
    }
    if (platform.startsWith('Win')) {
      return 'Allow desktop apps to use the camera in Settings, Privacy & security.';
    }
    return 'This computer does not let Legion use the camera.';
  }
  if (name === 'NotFoundError' || name === 'OverconstrainedError') return 'No camera is connected.';
  if (name === 'NotReadableError' || name === 'AbortError') return 'Another app is using the camera.';
  return 'The camera did not start.';
}

export function readPickedCamera(storage) {
  try {
    return storage?.getItem(PICKED_KEY) || '';
  } catch {
    return '';
  }
}

export function writePickedCamera(storage, id) {
  try {
    storage?.setItem(PICKED_KEY, id);
  } catch {
    // The choice then lasts only as long as the sheet.
  }
}

/** Starts the chosen camera, or any when it is gone or none was chosen. */
export async function openCamera(id, media = navigator.mediaDevices) {
  const video = { width: { ideal: 1920 }, height: { ideal: 1080 }, facingMode: 'environment' };
  if (id) {
    try {
      return await media.getUserMedia({ audio: false, video: { ...video, deviceId: { exact: id } } });
    } catch (error) {
      if (error?.name !== 'OverconstrainedError' && error?.name !== 'NotFoundError') throw error;
    }
  }
  return media.getUserMedia({ audio: false, video });
}
