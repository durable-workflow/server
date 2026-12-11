import { TOKENS, type Role, authFile, signIn, test } from './fixtures';

// One session per role for the other tests. The Server limits each client
// address to 20 sign-ins in five minutes, and every test reaches it through
// the same proxy, so tests reuse these sessions instead of signing in.
for (const role of ['admin', 'operator', 'viewer'] as Role[]) {
  test(`sign in as ${role}`, async ({ page, guard }) => {
    guard.allow(401, /\/session$/);
    await signIn(page, TOKENS[role]);
    await page.context().storageState({ path: authFile(role) });
  });
}
