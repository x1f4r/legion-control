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

function player(contentUrl, more = {}) {
  const audio = fakeAudio();
  const clock = { now: () => 0, setTimeout: () => 1, clearTimeout: () => {} };
  const storage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  const music = createMusicController({ link: { contentUrl, ...more }, storage, getClock: () => clock });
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

test('a place chosen while a song cannot be played is where it goes on', async () => {
  let fails = false;
  const { music, audio, arrive } = player(async ({ path }) => {
    if (fails) throw { code: 'failed' };
    return { url: `http://node${path}` };
  });
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: { ...songs[0], duration_s: 100 }, siblings: songs, caps });
  fails = true;
  music.applyPathChange('tower', songs[0].path, '/music/renamed.mp3');
  await settled();
  assert.ok(music.getState().mediaError);
  music.seek(30);
  fails = false;
  music.togglePlay();
  await settled();
  arrive();
  assert.equal(audio.currentTime, 30);
  assert.equal(audio.paused, false);
});

test('a song whose stream breaks is waited for, and Pause holds until Play', async () => {
  let minted = 0;
  let answer;
  const { music, audio, arrive } = player(() => {
    minted += 1;
    if (minted === 1) return Promise.resolve({ url: 'http://node/1' });
    return new Promise((resolve) => { answer = () => resolve({ url: `http://node/${minted}` }); });
  }, { contentStatus: async () => ({ status: 503 }) });
  const broken = async () => {
    music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps, autoPlay: true });
    await settled();
    arrive();
    music.audioHandlers.onPlaying({ currentTarget: audio });
    audio.currentTime = 42;
    audio.error = { code: 2 };
    music.audioHandlers.onError({ currentTarget: audio });
    await settled();
  };
  await broken();
  assert.equal(music.getState().playing, true, 'the button still says Pause');
  assert.equal(music.getState().mediaLoading, true, 'the wait is shown');

  music.togglePlay();
  assert.equal(music.getState().playing, false);
  music.audioHandlers.onPause({ currentTarget: audio });
  music.seek(60);
  answer();
  await settled();
  audio.error = null;
  audio.load();
  arrive();
  assert.equal(audio.paused, true);
  assert.equal(audio.currentTime, 60);
  assert.equal(music.getState().playing, false);
  assert.equal(music.getState().mediaLoading, false);
});

test('a song that the system does not let play again shows as paused', async () => {
  const { music, audio, arrive } = player(async ({ path }) => ({ url: `http://node${path}` }));
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps });
  await settled();
  music.seek(30);
  music.togglePlay();
  audio.play = () => Promise.reject(Object.assign(new Error(), { name: 'NotAllowedError' }));
  arrive();
  await settled();
  assert.equal(music.getState().playing, false);
});

test('a place chosen after the window was hidden is where a broken song goes on', async () => {
  let hide;
  const { music, audio, arrive } = player(async ({ path }) => ({ url: `http://node${path}?${Math.random()}` }), {
    onWindowHidden: (fn) => { hide = fn; return () => {}; },
  });
  music.openTrack({ machine: 'tower', path: songs[0].path, entry: songs[0], siblings: songs, caps, autoPlay: true });
  await settled();
  arrive();
  audio.currentTime = 42;
  hide();
  audio.error = { code: 2 };
  music.audioHandlers.onError({ currentTarget: audio });
  music.seek(60);
  music.togglePlay();
  await settled();
  audio.error = null;
  audio.load();
  arrive();
  assert.equal(audio.currentTime, 60);
  assert.equal(audio.paused, false);
});
