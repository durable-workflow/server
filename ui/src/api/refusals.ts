import type { ApiError } from './client';

/** Seconds as a short wait, such as "2 minutes" or "45 seconds". */
export function waitText(seconds: number): string {
  if (seconds >= 90) {
    const minutes = Math.ceil(seconds / 60);
    return `${minutes} minutes`;
  }
  return seconds === 1 ? '1 second' : `${seconds} seconds`;
}

/**
 * The text for a refusal the session layer gives on any request, or null.
 * These come from `{base}/session` and the `{base}/api/*` mount before any
 * handler runs.
 */
export function sessionRefusalText(error: ApiError): string | null {
  switch (error.reason) {
    case 'multiple_session_cookies':
      return 'This browser sent more than one Waterline session cookie. Clear the cookies for this site, then sign in again.';
    case 'authorization_header_not_accepted':
      return 'The request carried an Authorization header, which Waterline does not accept. A browser extension or proxy may be adding it.';
    case 'cross_site_request':
      return 'The Server refused a request that did not come from a Waterline page. Reload Waterline and try again.';
    case 'storage_unavailable':
      return 'Waterline sessions are temporarily unavailable. Try again in a moment.';
    default:
      break;
  }
  if (error.status === 429) {
    const wait = error.retryAfterSeconds !== null ? ` Try again in ${waitText(error.retryAfterSeconds)}.` : ' Wait, then try again.';
    if (error.reason === 'too_many_sign_in_attempts') return `Too many failed sign-in attempts from this address.${wait}`;
    if (error.reason === 'too_many_sign_ins') return `Too many sign-ins from this address.${wait}`;
    return `The Server is limiting requests.${wait}`;
  }
  return null;
}
