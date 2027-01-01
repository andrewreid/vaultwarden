import { test, expect, type BrowserContext, type Page, type TestInfo } from '@playwright/test';

import { keycloak, landing, logNewUser, logUser } from './setups/sso';
import * as utils from "../global-utils";

// What an SSO login and session depend on between their steps, and what happens when the provider is gone or ends the
// session. See docs/ha/IAM-01-authentication-state.md.

let users = utils.loadEnv();

const TOKEN = '/identity/connect/token';
const CALLBACK = '/identity/connect/oidc-signin';
const config = { SSO_ENABLED: true, SSO_ONLY: false };

test.beforeAll('Setup', async ({ browser }, testInfo: TestInfo) => {
    await utils.startVault(browser, testInfo, config);
});

test.afterAll('Teardown', async ({}) => {
    utils.stopVault();
});

const claims = (jwt: string) => JSON.parse(Buffer.from(jwt.split('.')[1], 'base64url').toString());

// The clients' request for the tokens of an authorization code
const isExchange = (request) => request.url().includes(TOKEN) && request.postData()?.includes('authorization_code');

async function repeat(page: Page, request) {
    const { 'bitwarden-client-version': version, 'device-type': type } = await request.allHeaders();
    return page.request.post(TOKEN, {
        headers: {
            'Content-Type': 'application/x-www-form-urlencoded',
            'Bitwarden-Client-Version': version,
            'Device-Type': type,
        },
        data: request.postData(),
    });
}

const refresh = (page: Page, refresh_token: string) =>
    page.request.post(TOKEN, { form: { grant_type: 'refresh_token', client_id: 'web', refresh_token } });

const message = async (answer) => (await answer.json()).message;

// Logs in, and returns the request for the tokens and its answer
async function login(page: Page, action = logUser) {
    const exchanged = page.waitForResponse((response) => isExchange(response.request()));
    await action(test, page, users.user1);
    const response = await exchanged;
    expect(response.status()).toBe(200);
    return { request: response.request(), tokens: await response.json() };
}

// Logs in at the provider without letting the browser go back to the server, and returns the address it was to go to.
// Playwright doesn't intercept redirects, so this answers the request before it.
async function loginAtProvider(context: BrowserContext, page: Page) {
    const form = '**/login-actions/authenticate?*';
    const redirect = new Promise<string>((resolve) => context.route(form, async (route) => {
        const response = await route.fetch({ maxRedirects: 0 });
        resolve(response.headers().location);
        await route.abort();
    }));
    await landing(test, page, users.user1);
    await keycloak(test, page, users.user1);
    const callback = await redirect;
    await context.unroute(form);
    return callback;
}

// Logs in until the client asks for its tokens, and returns that request without letting it through
async function loginUntilExchange(context: BrowserContext, page: Page) {
    const url = `**${TOKEN}`;
    const request = new Promise<any>((resolve) => context.route(url, (route) => {
        resolve(route.request());
        return route.abort();
    }));
    await landing(test, page, users.user1);
    await keycloak(test, page, users.user1);
    const exchange = await request;
    await context.unroute(url);
    return exchange;
}

test('The state of a login can be used once', async ({ page }) => {
    const callback = page.waitForRequest((request) => request.url().includes(CALLBACK));
    const { request } = await login(page, logNewUser);

    const again = await repeat(page, request);
    expect(again.status()).toBe(400);
    expect(await message(again)).toBe('Invalid code cannot retrieve sso auth');

    const returned = await page.request.get((await callback).url(), { maxRedirects: 0 });
    expect(returned.status()).toBe(400);
    expect(await message(returned)).toContain('Cannot retrieve sso_auth');
});

test('A login belongs to its browser, and outlives a restart of the server', async ({ browser, context, page }, testInfo: TestInfo) => {
    const callback = await loginAtProvider(context, page);
    expect(callback).toContain(CALLBACK);

    await test.step('Another browser can\'t finish it', async () => {
        const other = await browser.newContext();
        const answer = await other.request.get(callback, { maxRedirects: 0 });
        expect(answer.status()).toBe(400);
        expect(await message(answer)).toContain('SSO session binding mismatch');
        await other.close();
    });

    await utils.restartVault(page, testInfo, config, false);

    await test.step('The first one still can', async () => {
        await page.goto(callback);
        await expect(page.getByRole('heading', { name: 'Your vault is locked' })).toBeVisible();
    });
});

test('The session is renewed with the provider', async ({ context, page }) => {
    const { tokens } = await login(page);
    // The provider's own token is in the refresh token that the client keeps
    const { sub, token } = claims(tokens.refresh_token);
    expect(sub).toBe('sso');
    expect(Object.keys(token)).toEqual(['Refresh']);

    const renewed = await refresh(page, tokens.refresh_token);
    expect(renewed.status()).toBe(200);
    const current = (await renewed.json()).refresh_token;
    let latest: string;

    // A second login that only lacks its tokens
    const other = await context.newPage();
    const exchange = await loginUntilExchange(context, other);

    try {
        await test.step('The provider is stopped', async () => {
            await utils.stopComposeService('Keycloak');

            const refused = await refresh(page, current);
            expect(refused.status()).toBe(503);
            expect(await message(refused)).toBe('Unable to refresh login credentials, try again later');

            const unfinished = await repeat(page, exchange);
            expect(unfinished.status()).toBe(503);

            const params = new URLSearchParams({
                client_id: 'web',
                redirect_uri: `${process.env.DOMAIN}/sso-connector.html`,
                response_type: 'code',
                scope: 'api offline_access',
                state: 'synthetic',
                code_challenge: 'synthetic',
                code_challenge_method: 'S256',
            });
            const started = await page.request.get(`/identity/connect/authorize?${params}`, { maxRedirects: 0 });
            expect(started.status()).toBe(503);
        });
    } finally {
        // The tests that follow need it
        utils.startComposeService('Keycloak');
        await utils.waitFor(process.env.SSO_AUTHORITY, context.browser());
    }

    await test.step('The provider is back', async () => {
        const answer = await refresh(page, current);
        expect(answer.status()).toBe(200);
        latest = (await answer.json()).refresh_token;
    });

    await test.step('The provider ends the session', async () => {
        const server = `http://${process.env.KC_HTTP_HOST}:${process.env.KC_HTTP_PORT}`;
        const { access_token } = await (await page.request.post(`${server}/realms/master/protocol/openid-connect/token`, {
            form: {
                grant_type: 'password',
                client_id: 'admin-cli',
                username: process.env.KC_BOOTSTRAP_ADMIN_USERNAME,
                password: process.env.KC_BOOTSTRAP_ADMIN_PASSWORD,
            },
        })).json();
        const headers = { Authorization: `Bearer ${access_token}` };
        const accounts = `${server}/admin/realms/${process.env.TEST_REALM}/users`;
        const [{ id }] = await (await page.request.get(`${accounts}?username=${users.user1.name}&exact=true`, { headers })).json();
        expect((await page.request.post(`${accounts}/${id}/logout`, { headers })).status()).toBe(204);

        // The process keeps what the provider answered for a token for 30 seconds, and doesn't ask again
        expect((await refresh(page, current)).status()).toBe(200);

        const ended = await refresh(page, latest);
        expect(ended.status()).toBe(400);
        expect(await ended.json()).toEqual({ error: 'invalid_grant' });
    });
});
