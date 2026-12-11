/**
 * The UI's base path, read at runtime from the page the Server serves.
 *
 * The CSP sets `base-uri 'none'`, so a `<base href>` element is ignored by the
 * browser. The Server instead writes the configured path (for example
 * `/waterline/`) into `<meta name="dw-waterline-base">`. A relative value such
 * as the build default `./` resolves against the document URL, which is only
 * correct when `index.html` is served at the base itself.
 */
export const BASE_META_NAME = 'dw-waterline-base';

export function resolveBasePath(doc: Document = document): string {
  const content = doc.querySelector(`meta[name="${BASE_META_NAME}"]`)?.getAttribute('content')?.trim() || './';

  let url: URL;
  try {
    url = new URL(content, doc.baseURI);
  } catch {
    return '/';
  }

  // Only a same-origin base is accepted: the API client sends cookies to it.
  if (url.origin !== new URL(doc.baseURI).origin) {
    return '/';
  }

  return url.pathname.endsWith('/') ? url.pathname : `${url.pathname}/`;
}

/** The base without its trailing slash, for joining `/session` and `/api/*`. */
export function apiRoot(basePath: string): string {
  let end = basePath.length;
  while (end > 0 && basePath[end - 1] === '/') end -= 1;
  return basePath.slice(0, end);
}
