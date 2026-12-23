import AxeBuilder from '@axe-core/playwright';
import { type Page } from '@playwright/test';
import { authFile, expect, openRun, test } from './fixtures';

/** axe on the current page, failing on serious or critical violations. */
async function expectNoSeriousViolations(page: Page, label: string): Promise<void> {
  const results = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa']).analyze();
  const serious = results.violations
    .filter((violation) => violation.impact === 'serious' || violation.impact === 'critical')
    .map((violation) => `${violation.id} (${violation.impact}): ${violation.help} at ${violation.nodes.map((node) => node.target.join(' ')).join(', ')}`);
  expect(serious, `axe on ${label}`).toEqual([]);
}

/** Whether focus is inside the element the locator names. */
async function focusInside(page: Page, selector: string): Promise<boolean> {
  return page.evaluate((selector) => {
    const container = document.querySelector(selector);
    return !!container && !!document.activeElement && container.contains(document.activeElement);
  }, selector);
}

test.describe('axe', () => {
  test('the sign-in page', async ({ page, guard }) => {
    guard.allow(401, /\/session$/);
    await page.goto('sign-in');
    await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
    await expectNoSeriousViolations(page, 'sign-in');
  });

  test.describe('signed in', () => {
    test.use({ storageState: authFile('operator') });

    const pages: Array<[string, string, string]> = [
      ['dashboard', 'dashboard', 'Dashboard'],
      ['workers and queues', 'workers', 'Workers and queues'],
      ['run list', 'workflows', 'All runs'],
      ['failed runs', 'failed', 'Failed runs'],
      ['schedules', 'schedules', 'Schedules'],
      ['schedule detail', 'schedules/e2e-weekly-cleanup', 'e2e-weekly-cleanup'],
    ];
    for (const [label, path, heading] of pages) {
      test(`the ${label} page`, async ({ page }) => {
        await page.goto(path);
        await expect(page.getByRole('heading', { level: 1, name: heading })).toBeVisible();
        await expect(page.getByRole('status').filter({ hasText: /^Loading/ })).toHaveCount(0);
        await expectNoSeriousViolations(page, label);
      });
    }

    test('the run detail page, its tabs and a dialog', async ({ page }) => {
      await openRun(page, 'py-payment-declined');
      await expectNoSeriousViolations(page, 'run');
      for (const tab of ['History', 'Activities', 'Diagnostics']) {
        await page.getByRole('tab', { name: new RegExp(`^${tab}`) }).click();
        await expect(page.getByRole('status').filter({ hasText: /^Loading/ })).toHaveCount(0);
        await expectNoSeriousViolations(page, `run ${tab.toLowerCase()} tab`);
      }
      await page.getByRole('button', { name: 'Redrive', exact: true }).click();
      await expect(page.getByRole('dialog', { name: 'Redrive run?' })).toBeVisible();
      await expectNoSeriousViolations(page, 'redrive dialog');
      await page.keyboard.press('Escape');
    });

    test('the dark theme', async ({ page }) => {
      await page.goto('dashboard');
      // The first visit follows the system, which is light in these tests.
      const toggle = page.getByRole('button', { name: 'Dark theme' });
      await expect(toggle).toHaveAttribute('aria-pressed', 'false');
      await toggle.click();
      await expect(toggle).toHaveAttribute('aria-pressed', 'true');
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
      await expectNoSeriousViolations(page, 'dashboard, dark');
      await openRun(page, 'py-payment-declined');
      await expectNoSeriousViolations(page, 'run, dark');
      await toggle.click();
    });
  });
});

test.describe('phone', () => {
  test.use({ storageState: authFile('viewer'), viewport: { width: 390, height: 844 } });

  test('the menu opens from its button and the steps fit the screen', async ({ page }) => {
    await openRun(page, 'py-payment-declined');
    const nav = page.getByRole('navigation', { name: 'Waterline' });
    await expect(nav).toBeHidden();
    await expect(page.getByRole('list', { name: 'Steps of this run' })).toBeInViewport();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    await page.getByRole('button', { name: 'Menu' }).click();
    await expect(nav).toBeVisible();
    await expectNoSeriousViolations(page, 'phone menu');
    await nav.getByRole('link', { name: 'All runs' }).click();
    await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();
    await expect(nav).toBeHidden();
  });
});

test.describe('keyboard', () => {
  test.use({ storageState: authFile('operator') });

  test('the skip link and the navigation are reachable with Tab', async ({ page }) => {
    await page.goto('dashboard');
    await expect(page.getByRole('heading', { level: 1, name: 'Dashboard' })).toBeVisible();
    await page.keyboard.press('Tab');
    await expect(page.getByRole('link', { name: 'Skip to main content' })).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(page.locator('#main-content')).toBeFocused();

    // Tab from the top reaches every navigation link, in order.
    await page.goto('dashboard');
    await expect(page.getByRole('heading', { level: 1, name: 'Dashboard' })).toBeVisible();
    const links = await page.getByRole('navigation', { name: 'Waterline' }).getByRole('link').allTextContents();
    expect(links.length).toBeGreaterThan(5);
    const reached: string[] = [];
    for (let presses = 0; presses < 40 && reached.length < links.length; presses += 1) {
      await page.keyboard.press('Tab');
      const focused = await page.evaluate(() => {
        const element = document.activeElement as HTMLElement | null;
        return element?.closest('nav[aria-label="Waterline"]') ? element.textContent?.trim() ?? '' : null;
      });
      if (focused !== null && !reached.includes(focused)) reached.push(focused);
    }
    expect(reached).toEqual(links.map((link) => link.trim()));

    // Enter on a focused link navigates, and focus moves to the new page.
    await page.getByRole('navigation', { name: 'Waterline' }).getByRole('link', { name: 'Workers and queues' }).focus();
    await page.keyboard.press('Enter');
    await expect(page.getByRole('heading', { level: 1, name: 'Workers and queues' })).toBeVisible();
    await expect(page.locator('#main-content')).toBeFocused();
  });

  test('run tabs move with the arrow keys', async ({ page }) => {
    await openRun(page, 'py-long-history');
    const details = page.getByRole('tab', { name: 'Details' });
    await details.click();
    await expect(details).toHaveAttribute('aria-selected', 'true');
    await page.keyboard.press('ArrowRight');
    const history = page.getByRole('tab', { name: /^History/ });
    await expect(history).toBeFocused();
    await expect(history).toHaveAttribute('aria-selected', 'true');
    await expect(page.getByRole('tabpanel')).toContainText('events loaded');
  });

  test('a confirmation dialog keeps focus inside, closes on Escape and restores focus', async ({ page }) => {
    await openRun(page, 'py-approval-keyboard');
    const opener = page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Cancel', exact: true });
    await opener.focus();
    await page.keyboard.press('Enter');
    const dialog = page.getByRole('dialog', { name: 'Cancel run?' });
    await expect(dialog).toBeVisible();
    await expect(dialog.getByLabel(/Reason/)).toBeFocused();

    for (let presses = 0; presses < 8; presses += 1) {
      await page.keyboard.press('Tab');
      expect(await focusInside(page, 'dialog[open]'), `focus after Tab ${presses + 1}`).toBe(true);
    }
    for (let presses = 0; presses < 8; presses += 1) {
      await page.keyboard.press('Shift+Tab');
      expect(await focusInside(page, 'dialog[open]'), `focus after Shift+Tab ${presses + 1}`).toBe(true);
    }

    await page.keyboard.press('Escape');
    await expect(dialog).toBeHidden();
    await expect(opener).toBeFocused();
    // Escape changed nothing.
    await expect(page.locator('.page__header .badge').first()).toHaveText(/Waiting|Running/);
  });

  test('the command dialog keeps focus inside and closes on Escape', async ({ page }) => {
    await openRun(page, 'py-approval-keyboard');
    const opener = page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Signal', exact: true });
    await opener.click();
    const dialog = page.getByRole('dialog', { name: 'Signal run' });
    await expect(dialog.getByLabel('Signal name')).toBeFocused();
    for (let presses = 0; presses < 10; presses += 1) {
      await page.keyboard.press('Tab');
      expect(await focusInside(page, 'dialog[open]'), `focus after Tab ${presses + 1}`).toBe(true);
    }
    await page.keyboard.press('Escape');
    await expect(dialog).toBeHidden();
    await expect(opener).toBeFocused();
  });
});
