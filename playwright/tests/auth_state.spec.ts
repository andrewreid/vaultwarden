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

type Seen = { what: string, bearer?: string, outcome: string };

const REFRESH = 'POST /identity/connect/token';
const SYNC = 'GET /api/sync';

// What the browser asks the server for, in the order in which it asks: each page that it loads, and the requests that can
// need or renew a session, with the access token that they carry. The outcome belongs to that one request.
function record(context: BrowserContext) {
    const seen: Seen[] = [];
    const entries = new Map<Request, Seen>();
    context.on('request', (request) => {
        const { pathname } = new URL(request.url());
        const isPage = request.isNavigationRequest();
        if( !isPage && !/^\/(api|identity)\//.test(pathname) ) return;
        const entry = {
            what: isPage ? 'page' : `${request.method()} ${pathname}`,
            bearer: request.headers().authorization?.replace('Bearer ', ''),
            outcome: 'none yet',
        };
        entries.set(request, entry);
        seen.push(entry);
    });
    const end = (request: Request, outcome: string) => {
        const entry = entries.get(request);
        if( entry ) entry.outcome = outcome;
    };
    context.on('response', (response) => end(response.request(), String(response.status())));
    context.on('requestfailed', (request) => end(request, 'failed'));
    return seen;
}

const outcomes = (seen: Seen[], what: string) => seen.filter((entry) => entry.what === what).map(({ outcome }) => outcome);
const answered = (seen: Seen[]) => seen.filter(({ outcome }) => outcome === '200').map(({ what }) => what);
// The requests of a session: those that carry an access token, and those that ask for one
const ofSession = (seen: Seen[]) => seen.filter(({ what, bearer }) => bearer || what === REFRESH);
// What is asked for since a page was loaded for the last time
const sinceLoad = (seen: Seen[]) => seen.slice(seen.findLastIndex(({ what }) => what === 'page') + 1);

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

        const seen = record(context);
        await context.route(TOKEN, answer);
        await context.route(API, answer);
        await unlock(page);
        await expect.poll(() => outcomes(seen, REFRESH)).toContain(outcome);

        // The vault opens with what the client had
        await expect(item(page)).toBeVisible();
        await item(page).click();
        await expect(page.getByRole('dialog').getByText(ITEM).first()).toBeVisible();
        await expect(loginPage(page)).toHaveCount(0);
        // It asked for a new access token before anything else, got nothing, and didn't load the page again
        expect(ofSession(seen)[0].what).toBe(REFRESH);
        expect(answered(seen)).toEqual([]);
        expect(outcomes(seen, 'page')).toEqual([]);

        await test.step('The session continues once the server is back', async () => {
            await context.unroute(TOKEN);
            await context.unroute(API);
            await page.keyboard.press('Escape');
            await lock(page);
            seen.length = 0;
            await unlock(page);
            await expect.poll(() => outcomes(seen, SYNC)).toContain('200');
            await expect(item(page)).toBeVisible();
        });
    });
}

test('Opens without the items when it could not sync since it was loaded', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();

    const seen = record(context);
    await context.route(TOKEN, unavailable);
    await context.route(API, unavailable);
    await lockNow(page);
    await expect.poll(() => outcomes(seen, 'page')).toEqual(['200']);
    await expect.poll(() => outcomes(sinceLoad(seen), REFRESH)).toContain('503');
    await expect(lockPage(page)).toBeVisible();

    const beforeUnlock = seen.length;
    await unlock(page);
    await expect.poll(() => outcomes(seen.slice(beforeUnlock), REFRESH)).toContain('503');
    await expect(page.getByRole('heading', { name: 'All vaults' })).toBeVisible();
    await expect(page.getByRole('main').getByText('Loading', { exact: true })).toBeVisible();
    await expect(item(page)).toHaveCount(0);
    expect(answered(sinceLoad(seen))).toEqual([]);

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

    const seen = record(context);
    await context.route(TOKEN, invalidGrant);
    await unlock(page);
    await expect(loginPage(page)).toBeVisible();
    expect(ofSession(seen)[0].what).toBe(REFRESH);
    expect(outcomes(seen, REFRESH)).toEqual(['400']);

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

    const seen = record(context);
    await context.route('**/api/sync?*', unauthorized);
    await unlock(page);
    await expect(loginPage(page)).toBeVisible();
    // It repeats the request once, but doesn't get a new token for that
    const calls = ofSession(seen).filter(({ what }) => [REFRESH, SYNC].includes(what));
    expect(calls.map(({ what, outcome }) => `${what} ${outcome}`)).toEqual([`${REFRESH} 200`, `${SYNC} 401`, `${SYNC} 401`]);
    expect(calls[1].bearer).toBeTruthy();
    expect(calls[2].bearer).toBe(calls[1].bearer);
});

test('Stays logged in when the API answers 401 once', async ({ context, page }) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await lock(page);

    const seen = record(context);
    await context.route('**/api/sync?*', unauthorized, { times: 1 });
    await unlock(page);
    await expect.poll(() => outcomes(seen, SYNC)).toEqual(['401', '200']);
    await expect(item(page)).toBeVisible();
});

test('Renews an access token that expired while it was locked', async ({ context, page }) => {
    await page.clock.install();
    const loggedIn = page.waitForResponse((response) => response.url().endsWith('/identity/connect/token') && response.ok());
    await logUser(test, page, users.user1);
    const { access_token: expired } = await (await loggedIn).json();
    await expect(item(page)).toBeVisible();

    // Longer than the access token lasts. The vault locks itself on the way. This is the clock of the browser: the server
    // would still take the token, and a new one looks expired to the browser as well.
    const seen = record(context);
    await page.clock.fastForward('03:00:00');
    await expect(lockPage(page)).toBeVisible();
    await unlock(page);
    await expect.poll(() => outcomes(seen, SYNC)).toContain('200');
    await expect(item(page)).toBeVisible();

    const calls = ofSession(seen);
    expect(calls[0].what).toBe(REFRESH);
    expect(calls.filter(({ bearer }) => bearer).length).toBeGreaterThan(0);
    expect(calls.filter(({ bearer }) => bearer === expired)).toEqual([]);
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

    const seen = record(context);
    await utils.stopVault(true);
    await unlock(page);
    await expect.poll(() => outcomes(seen, REFRESH)).toContain('failed');
    await expect(item(page)).toBeVisible();
    expect(answered(seen)).toEqual([]);

    await utils.startVault(context.browser(), testInfo, {}, false);
    await lock(page);
    seen.length = 0;
    await unlock(page);
    await expect.poll(() => outcomes(seen, SYNC)).toContain('200');
    await expect(item(page)).toBeVisible();

    await test.step('It asks for the master password after a reload, not for a login', async () => {
        await page.reload();
        await expect(lockPage(page)).toBeVisible();
    });
});

test('Can\'t log in while the server can\'t be reached', async ({ context, page }) => {
    await utils.cleanLanding(page);
    const seen = record(context);
    await context.route('**/identity/**', unreachable);
    await context.route(API, unreachable);

    await page.getByLabel(/Email address/).fill(users.user1.email);
    await page.getByRole('button', { name: 'Continue' }).click();
    const password = page.getByRole('textbox', { name: 'Master password * (required)', exact: true });
    await password.fill(users.user1.password);
    const logIn = page.getByRole('button', { name: 'Log in', exact: true });
    await logIn.click();
    // It fails before the password is sent, as the client needs the KDF settings first
    await expect.poll(() => seen.filter(({ what }) => what.includes('/prelogin')).map(({ outcome }) => outcome)).toContain('failed');
    await expect(password).toBeVisible();
    await expect(logIn).toBeEnabled();
    expect(answered(seen)).toEqual([]);
    expect(outcomes(seen, REFRESH)).toEqual([]);

    await test.step('It works once the server is back', async () => {
        await context.unroute('**/identity/**');
        await context.unroute(API);
        await logIn.click();
        await expect(item(page)).toBeVisible();
    });
});

test('Can\'t be opened while the server is stopped', async ({ browser, context, page }, testInfo: TestInfo) => {
    await logUser(test, page, users.user1);
    await expect(item(page)).toBeVisible();
    await utils.stopVault(true);

    // The page itself comes from the server, and locking loads it again
    const failed = page.waitForEvent('requestfailed', loads(page));
    await lockNow(page);
    await failed;
    await expect(page.reload()).rejects.toThrow();
    await test.step('Nor by who is signed out', async () => {
        const signedOut = await browser.newContext();
        await expect((await signedOut.newPage()).goto('/')).rejects.toThrow();
        await signedOut.close();
    });

    await utils.startVault(context.browser(), testInfo, {}, false);
    await page.goto('/');
    await expect(lockPage(page)).toBeVisible();
});
