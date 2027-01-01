// Chooses the active link implementation: mock (?mock), native app (__TAURI__), or HTTP.

import { createAppLink } from './app.js';
import { createHttpLink } from './http.js';

const params = new URLSearchParams(typeof window === 'undefined' ? '' : window.location.search);

// The mock and its sample files are as large as half the interface, so only ?mock fetches them.
const mock = params.has('mock') ? await import('./mock.js') : null;

export function createLink() {
  if (mock) return mock.createMockLink(params.get('mock') || '');
  if (typeof window !== 'undefined' && window.__TAURI__) return createAppLink();
  const link = createHttpLink();
  if (typeof window !== 'undefined') link.attachToPage();
  return link;
}
