import { afterEach } from 'vitest';

// jsdom has no canvas. axe probes it for icon fonts; answering "no context"
// keeps the test output quiet without changing results.
HTMLCanvasElement.prototype.getContext = (() => null) as typeof HTMLCanvasElement.prototype.getContext;

// jsdom does not scroll; the router calls scrollTo after each navigation.
window.scrollTo = (() => undefined) as typeof window.scrollTo;

afterEach(() => {
  window.localStorage.clear();
  window.sessionStorage.clear();
  document.body.replaceChildren();
});
