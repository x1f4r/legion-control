// Scanning an invite with the camera of a computer. Phones have a scanner of their own.

import { cameraProblem, readSquare, lumaBase64, openCamera, readPickedCamera, writePickedCamera } from '../lib/camera.js';
import { shortName } from '../lib/format.js';
import { inviteTargetNode } from '../lib/pairing.js';
import { html, render, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Sheet } from './common.js';

/** Time between two looks at the picture. */
const LOOK_EVERY = 150;

function storage() {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function ScanSheet({ readFrame, openImage, onDone }) {
  const videoRef = useRef(null);
  const [camera, setCamera] = useState(() => readPickedCamera(storage()));
  const [cameras, setCameras] = useState([]);
  const [live, setLive] = useState(false);
  const [note, setNote] = useState('');
  const [problem, setProblem] = useState('');
  // Kept apart from what the camera sees, which changes with every look.
  const [imageProblem, setImageProblem] = useState('');
  const [fromImage, setFromImage] = useState('');
  const [picking, setPicking] = useState(false);
  const doneRef = useRef(onDone);
  doneRef.current = onDone;

  useEffect(() => {
    if (fromImage) return undefined;
    let over = false;
    let stream = null;
    let timer = 0;
    const canvas = document.createElement('canvas');
    const pen = canvas.getContext('2d', { willReadFrequently: true });

    const look = async () => {
      const video = videoRef.current;
      if (over || !video) return;
      if (video.videoWidth && !document.hidden) {
        const { x, y, side, size } = readSquare(video.videoWidth, video.videoHeight);
        canvas.width = size;
        canvas.height = size;
        pen.drawImage(video, x, y, side, side, 0, 0, size, size);
        try {
          const seen = await readFrame({ width: size, height: size, luma: lumaBase64(pen.getImageData(0, 0, size, size).data) });
          if (over) return;
          if (seen?.invite) {
            doneRef.current(seen.invite);
            return;
          }
          setNote(seen?.other ? 'This code is not a Legion invite.' : '');
        } catch {
          // The next picture may be better.
        }
      }
      if (!over) timer = setTimeout(look, LOOK_EVERY);
    };

    setLive(false);
    setProblem('');
    openCamera(camera)
      .then(async (opened) => {
        stream = opened;
        const video = videoRef.current;
        if (over || !video) {
          for (const track of opened.getTracks()) track.stop();
          return;
        }
        opened.getVideoTracks()[0]?.addEventListener('ended', () => {
          if (!over) setProblem('The camera was disconnected.');
        });
        video.srcObject = opened;
        await video.play();
        if (over) return;
        setLive(true);
        // Names of cameras are only told once one may be used.
        const found = await navigator.mediaDevices.enumerateDevices().catch(() => []);
        if (!over) setCameras(found.filter((device) => device.kind === 'videoinput' && device.deviceId));
        look();
      })
      .catch((error) => {
        if (!over) setProblem(cameraProblem(error, String(navigator.platform || '')));
      });
    return () => {
      over = true;
      clearTimeout(timer);
      for (const track of stream?.getTracks() || []) track.stop();
    };
  }, [camera, fromImage, readFrame]);

  async function pickImage() {
    setPicking(true);
    setImageProblem('');
    try {
      const invite = await openImage();
      if (invite) setFromImage(invite);
    } catch (error) {
      if (error?.code !== 'cancelled') setImageProblem(error?.message || 'Could not read the image.');
    } finally {
      setPicking(false);
    }
  }

  // A picture can come from anyone, so its target is named before it is used.
  if (fromImage) {
    return html`
      <${Sheet} title=${`Pair with ${shortName(inviteTargetNode(fromImage)) || 'this machine'}?`} step="image" onBack=${() => setFromImage('')}
        onClose=${() => onDone('')}>
        <div class="actions">
          <button type="button" class="btn" onClick=${() => setFromImage('')}>Cancel</button>
          <button type="button" class="btn primary" onClick=${() => onDone(fromImage)}>Pair</button>
        </div>
      <//>
    `;
  }

  const active = videoRef.current?.srcObject?.getVideoTracks?.()[0]?.getSettings?.().deviceId || camera;
  return html`
    <${Sheet} title="Scan the invite" className="scan" onClose=${() => onDone('')}>
      <div class=${live && !problem ? 'scan-view live' : 'scan-view'}>
        <video ref=${videoRef} muted playsinline aria-label="Camera"></video>
        ${problem ? html`<p role="alert">${problem}</p>` : html`<i class="scan-frame" aria-hidden="true"></i>`}
        <span class="scan-note" role="status">${imageProblem || note}</span>
      </div>
      ${cameras.length > 1
        ? html`
            <div class="field">
              <select
                aria-label="Camera"
                value=${active}
                onChange=${(e) => {
                  writePickedCamera(storage(), e.target.value);
                  setCamera(e.target.value);
                }}
              >
                ${cameras.map((c, i) => html`<option key=${c.deviceId} value=${c.deviceId}>${c.label || `Camera ${i + 1}`}</option>`)}
              </select>
            </div>
          `
        : null}
      <div class="actions">
        <button type="button" class="btn" onClick=${() => onDone('')}>Cancel</button>
        <button type="button" class=${problem ? 'btn primary' : 'btn'} data-step="image" disabled=${picking} onClick=${pickImage}>Open an image</button>
      </div>
    <//>
  `;
}

/**
 * Opens the scanner and resolves with the invite, or '' when the person closes it. `readFrame`
 * reads one grey picture; `openImage` lets the person pick a picture file instead.
 */
export function scanWithCamera({ readFrame, openImage }) {
  return new Promise((resolve) => {
    const host = document.createElement('div');
    (document.querySelector('.shell') || document.body).append(host);
    const onDone = (invite) => {
      render(null, host);
      host.remove();
      resolve(invite);
    };
    render(html`<${ScanSheet} readFrame=${readFrame} openImage=${openImage} onDone=${onDone} />`, host);
  });
}
