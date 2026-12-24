import { spawn } from 'node:child_process';

// What spawnSync gives, without holding up the tests that run beside the one that asks.
export function run(file, args, options = {}) {
  return new Promise((resolve) => {
    const child = spawn(file, args, { ...options, stdio: ['ignore', 'pipe', 'pipe'] });
    const result = { status: null, signal: null, error: undefined, stdout: '', stderr: '' };
    for (const name of ['stdout', 'stderr']) {
      child[name].setEncoding('utf8').on('data', (text) => {
        result[name] += text;
      });
    }
    child.on('error', (error) => {
      result.error = error;
    });
    child.on('close', (status, signal) => resolve({ ...result, status, signal }));
  });
}
