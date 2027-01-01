import { test, expect, type BrowserContext, type Page, type Request, type Route, type TestInfo } from '@playwright/test';

import * as utils from "../global-utils";
import { createAccount, logUser } from './setups/user';

// What the web vault does with an account that is logged in when the server refuses or can't be reached: whether it
// stays usable, or logs out and loses what it had. See docs/ha/IAM-01-authentication-state.md.
//
// The answers are made up in the browser, except where a test says that the server is stopped or ends the sessions.
// They have the form that the server gives them: see tools/standalone-baseline/expected/identity.*.json.

let users = utils.loadEnv();

const ITEM = 'Synthetic item';
const TOKEN = '**/identity/connect/token';
const API = '**/api/**';

const json = (status: number, body: object) => (route: Route) => route.fulfill({ status, json: body });
const unreachable = (route: Route) => route.abort('connectionrefused');
const unavailable = json(503, { error: { code: 503, reason: 'Service Unavailable', description: '' } });
const unauthorized = json(401, { error: { code: 401, reason: 'Unauthorized', description: '' } });
const invalidGrant = json(400, { error: 'invalid_grant' });

test.beforeAll('Setup', async ({ browser }, testInfo: TestInfo) => {
    await utils.startVault(browser, testInfo, {});
});

test.afterAll('Teardown', async ({}) => {
    utils.stopVault();
});

const loginPage = (page: Page) => page.getByRole('heading', { name: 'Log in', exact: true });
const lockPage = (page: Page) => page.getByRole('heading', { name: 'Your vault is locked' });
const item = (page: Page) => page.getByRole('button', { name: ITEM, exact: true });

// Every request to the server that needs or renews a session, with the status of its answer
function record(context: BrowserContext) {
    const requests: string[] = [];
    const add = (request, outcome) => {
        const { pathname } = new URL(request.url());
        if( /^\/(api|identity)\//.test(pathname) ) requests.push(`${request.method()} ${pathname} ${outcome}`);
    };
    context.on('requestfinished', async (request) => add(request, (await request.response())?.status()));
    context.on('requestfailed', (request) => add(request, 'failed'));
    return requests;
}

const count = (requests: string[], request: string) => requests.filter((r) => r === request).length;

// Locking loads the page again, which drops the items from memory
async function lockNow(page: Page) {
    await page.getByRole('button', { name: users.user1.name, exact: true }).click();
    await page.getByRole('menuitem', { name: 'Lock now' }).click();
}

const loads = (page: Page) => (request: Request) => request.isNavigationRequest() && request.frame() === page.mainFrame();

// Wait for the sync of a page that is loaded again. It happens while the vault is locked, and brings the items back.
async function synced(page: Page, load: () => Promise<unknown>) {
    const sync = page.waitForRequest(loads(page)).then(() =>
        page.waitForResponse((response) => new URL(response.url()).pathname === '/api/sync' && response.ok()));
    await Promise.all([sync.then((response) => response.finished()), load()]);
    await expect(lockPage(page)).toBeVisible();
}

const lock = (page: Page) => test.step('Lock', () => synced(page, () => lockNow(page)));

// Unlocking is local. It is followed by a sync, which starts with a refresh.
async function unlock(page: Page) {
    await test.step('Unlock', async () => {
        await page.getByLabel('Master password').fill(users.user1.password);
        await page.getByRole('button', { name: 'Unlock' }).click();
    });
}

test('Account with an item', async ({ page }) => {
    await createAccount(test, page, users.user1);
    await page.getByRole('button', { name: 'Add item', exact: true }).click();
    await page.getByRole('textbox', { name: 'Item name * (required)' }).fill(ITEM);
    await page.getByRole('button', { name: 'Save' }).click();
    await utils.checkNotification(page, 'Item added');
});

for( const { name, answer, outcome } of [
    { name: 'can\'t be reached', answer: unreachable, outcome: 'failed' },
    { name: 'answers 503', answer: unavailable, outcome: '503' },
]) {
    test(`Stays logged in when the server ${name}`, async ({ context, page }) => {
        await logUser(test, page, users.user1);
        await expect(item(page)).toBeVisible();
        await lock(page);

        const requests = record(context);
        await context.route(TOKEN, answer);
        await context.route(API, answer);
        await unlock(page);
        await expect.poll(() => count(requests, `POST /identity/connect/token ${outcome}`)).toBeGreaterThan(0);

        // The vault opens with what the client had
        await expect(item(page)).toBeVisible();
        await item(page).click();
        await expect(page.getByRole('dialog').getByText(ITEM).first()).toBeVisible();
        await expect(loginPage(page)).toHaveCount(0);

        await test.step('The session continues once the server is back', async () => {
            await context.unroute(TOKEN);
            await context.unroute(API);
            await page.keyboard.press('Escape');
            await lock(page);
            requests.length = 0;
            await unlock(page);
            await expect.poll(() => count(requests, 'GET /api/sync 200')).toBe(1);
            await expect(item(page)).toBeVisible();
        });
    });
}

test('Opens without the items when it could not sync since it was loaded', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();

    const requests = record(context);
    const refused = () => count(requests, 'POST /identity/connect/token 503');
    await context.route(TOKEN, unavailable);
    await context.route(API, unavailable);
    await lockNow(page);
    await expect(lockPage(page)).toBeVisible();
    await expect.poll(refused).toBeGreaterThan(0);

    requests.length = 0;
    await unlock(page);
    await expect.poll(refused).toBeGreaterThan(0);
    await expect(page.getByRole('heading', { name: 'All vaults' })).toBeVisible();
    await expect(page.getByRole('main').getByText('Loading', { exact: true })).toBeVisible();
    await expect(item(page)).toHaveCount(0);

    await test.step('The session continues once the server is back', async () => {
        await context.unroute(TOKEN);
        await context.unroute(API);
        await synced(page, () => page.reload());
        await unlock(page);
        await expect(item(page)).toBeVisible();
    });
});

test('Logs out when a refresh gets invalid_grant', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await lock(page);

    const requests = record(context);
    await context.route(TOKEN, invalidGrant);
    await unlock(page);
    await expect(loginPage(page)).toBeVisible();
    expect(count(requests, 'POST /identity/connect/token 400')).toBe(1);

    // For good: the server would still take the token
    await context.unroute(TOKEN);
    await page.goto('/');
    await expect(loginPage(page)).toBeVisible();
    await expect(lockPage(page)).toHaveCount(0);
});

test('Logs out when the API answers 401 twice', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await lock(page);

    const requests = record(context);
    await context.route('**/api/sync?*', unauthorized);
    await unlock(page);
    await expect(loginPage(page)).toBeVisible();
    // It repeats the request once, but doesn't get a new token for that
    expect(count(requests, 'GET /api/sync 401')).toBe(2);
    expect(count(requests, 'POST /identity/connect/token 200')).toBe(1);
});

test('Stays logged in when the API answers 401 once', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await lock(page);

    const requests = record(context);
    await context.route('**/api/sync?*', unauthorized, { times: 1 });
    await unlock(page);
    await expect.poll(() => count(requests, 'GET /api/sync 200')).toBe(1);
    expect(count(requests, 'GET /api/sync 401')).toBe(1);
    await expect(item(page)).toBeVisible();
});

test('Renews an access token that expired while it was locked', async ({ context, page }) => {
    await page.clock.install();
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();

    // Longer than the access token lasts. The vault locks itself on the way.
    const requests = record(context);
    await page.clock.fastForward('03:00:00');
    await expect(lockPage(page)).toBeVisible();
    await unlock(page);
    await expect.poll(() => count(requests, 'GET /api/sync 200')).toBeGreaterThan(0);
    await expect(item(page)).toBeVisible();
    expect(count(requests, 'POST /identity/connect/token 200')).toBeGreaterThan(0);
    expect(requests.filter((request) => request.endsWith(' 401'))).toEqual([]);
});

test('Is logged out by an admin who ends the sessions', async ({ page }) => {
    // The logout only reaches a hub that is connected, which it is once the handshake is answered
    const connected = new Promise((resolve) => page.on('websocket', (socket) => socket.once('framereceived', resolve)));
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await connected;

    await page.request.post('/admin', { form: { token: process.env.ADMIN_TOKEN } });
    const accounts = await (await page.request.get('/admin/users')).json();
    const { id } = accounts.find(({ email }) => email === users.user1.email);
    const headers = { 'Content-Type': 'application/json' };
    expect((await page.request.post(`/admin/users/${id}/deauth`, { headers })).status()).toBe(200);
    await expect(loginPage(page)).toBeVisible();
});

test('Outlives a server that is stopped and started again', async ({ context, page }, testInfo: TestInfo) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await lock(page);

    const requests = record(context);
    await utils.stopVault(true);
    await unlock(page);
    await expect.poll(() => count(requests, 'POST /identity/connect/token failed')).toBeGreaterThan(0);
    await expect(item(page)).toBeVisible();

    await utils.startVault(context.browser(), testInfo, {}, false);
    await lock(page);
    requests.length = 0;
    await unlock(page);
    await expect.poll(() => count(requests, 'GET /api/sync 200')).toBe(1);
    await expect(item(page)).toBeVisible();

    await test.step('It asks for the master password after a reload, not for a login', async () => {
        await page.reload();
        await expect(lockPage(page)).toBeVisible();
    });
});

test('Can\'t be opened while the server is stopped', async ({ context, page }, testInfo: TestInfo) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await utils.stopVault(true);

    // The page itself comes from the server, and locking loads it again
    const failed = page.waitForEvent('requestfailed', loads(page));
    await lockNow(page);
    await failed;
    await expect(page.reload()).rejects.toThrow();

    await utils.startVault(context.browser(), testInfo, {}, false);
    await page.goto('/');
    await expect(lockPage(page)).toBeVisible();
});
