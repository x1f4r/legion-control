import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createMusicController } from '../music-controller.js';

const caps = { known: true, hasContentUrl: true };
const song = (name) => ({ name, path: `/music/${name}`, kind: 'file' });
const songs = [song('one.mp3'), song('two.mp3')];
const settled = () => new Promise((resolve) => setTimeout(resolve, 0));

/** An `<audio>` that has a song as soon as `arrive` says so. */
function fakeAudio() {
  const attrs = new Map();
  return {
    currentTime: 0, duration: NaN, readyState: 0, paused: true, ended: false, error: null, playbackRate: 1, volume: 1, muted: false,
    getAttribute: (name) => attrs.get(name) ?? null,
    hasAttribute: (name) => attrs.has(name),
    setAttribute: (name, value) => attrs.set(name, value),
    removeAttribute: (name) => attrs.delete(name),
    load() { this.readyState = 0; this.paused = true; this.currentTime = 0; },
    pause() { this.paused = true; },
    play() { this.paused = false; return Promise.resolve(); },
  };
}

function player(contentUrl) {
  const audio = fakeAudio();
  const clock = { now: () => 0, setTimeout: () => 1, clearTimeout: () => {} };
  const storage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  const music = createMusicController({ link: { contentUrl }, storage, getClock: () => clock });
  music.bindAudioElement(audio);
  const arrive = () => {
    Object.assign(audio, { readyState: 4, duration: 100 });
    music.audioHandlers.onLoadedMetadata({ currentTarget: audio });
  };
  return { music, audio, arrive };
}

test('play tries a song again that could not be had, and next goes on playing', async () => {
  let fails = true;
  const { music, audio, arrive } = player(async ({ path }) => {
    if (fails) throw { code: 'failed', message: 'The disk reported an error.' };
    return { url: `http://node${path}` };
  });
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps, autoPlay: true });
  await settled();
  assert.equal(music.getState().mediaError.code, 'failed', 'a machine that answered is not out of reach');
  assert.equal(music.getState().playing, false);

  music.next();
  assert.equal(music.getState().playing, true);
  await settled();

  fails = false;
  music.togglePlay();
  await settled();
  arrive();
  assert.equal(music.getState().mediaError, null);
  assert.equal(audio.paused, false);
});

test('a song that is renamed while it plays goes on where it was', async () => {
  const { music, audio, arrive } = player(async ({ path }) => ({ url: `http://node${path}` }));
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps, autoPlay: true });
  await settled();
  arrive();
  audio.currentTime = 42;
  music.applyPathChange('tower', songs[0].path, '/music/renamed.mp3');
  audio.currentTime = 0;
  await settled();
  arrive();
  assert.equal(audio.currentTime, 42);
  assert.equal(audio.paused, false);
});

test('a place chosen before the song has arrived is where it starts', async () => {
  const { music, audio, arrive } = player(async ({ path }) => ({ url: `http://node${path}` }));
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps });
  await settled();
  music.seek(30);
  music.togglePlay();
  arrive();
  assert.equal(audio.currentTime, 30);
  assert.equal(audio.paused, false);
  assert.equal(music.getState().pendingSeekTime, null);
});
