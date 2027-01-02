# IAM-01 Authentication state and client behaviour

What each login, second factor, approval, refresh and logout reads and writes today, which of it a second process could
pick up, and what a client does with each answer. Work package
[IAM-01](https://github.com/andrewreid/vaultwarden/wiki/HA-Identity-and-Sessions#iam-01-map-authentication-state-and-client-behavior).
Nothing here changes the server. Where the behaviour looks wrong it is pinned and listed under [Findings](#findings).

| | |
|---|---|
| Server source | `8c567d959512e6bd6aa7a90a06a1bba93afd5e40`. Up to `1b54d2de`, `main` only adds unit tests and a check of the configuration at startup to `src/`, in files that aren't cited here. Line numbers refer to it |
| Web vault | `v2026.11.5`, as `docker/DockerSettings.yaml` pins, in the Firefox of the Playwright image |
| Identity provider | Keycloak 26.8.2, from the Playwright setup |
| Recorded | 2027-01-01 |

Evidence is marked **[F]** when a fixture in `tools/standalone-baseline/` runs it, **[P]** when a Playwright test does,
and **[S]** when it is only traced from source.

## Running it

```bash
tools/standalone-baseline/run.sh sqlite                                  # also mariadb, mysql, postgresql
tools/standalone-baseline/run.sh sqlite --test-name-pattern="passkey"    # some of it
cd playwright
docker compose --profile playwright --env-file test.env run Playwright test --project=sqlite auth_state
docker compose --profile playwright --env-file test.env run Playwright test --project=sso-sqlite sso_state
```

- `identity.test.mjs` has the HTTP and WebSocket fixtures, `authenticators.mjs` what they need of a client: TOTP codes, a
  software WebAuthn authenticator, a loopback mailbox, and a signing key to issue expired tokens. Nothing is installed.
- `expected/identity.*.json` list steps. **They are an exception to what [FND-03](FND-03-standalone-baseline.md#what-is-recorded)
  says about answers**: a refusal has its status and complete body. A success has its status, the names of its fields, and
  only the values that the fixture is about. `Content-Type` and `Cache-Control` aren't compared, and Rocket's own HTML
  error pages are only recorded as such. `api.*.json` has the complete answers of a login, a refresh and a prelogin.
- The tokens of every login that succeeds are checked: it has to have a refresh token, and the API has to take its access
  token.
- The expectations are the same on all four databases. Three fixtures need SQLite, as they interfere with its statements.
- The effects of a key rotation on tokens, and a refresh that can't store its device, are fixtures of
  [DB-01](DB-01-consistency-boundaries.md) (`consistency.test.mjs`, PostgreSQL). They are marked **[F, DB-01]**.
- What the hubs and the push relay get for a logout or an approval, byte for byte, is in
  [BUS-01](BUS-01-notification-behavior.md), and only referred to here, as **[F, BUS-01]**.
- Playwright: `auth_state.spec.ts` for the web vault, `sso_state.spec.ts` for the provider.

## Classes of state

| Class | Meaning here | What HA has to do with it |
|---|---|---|
| **Authoritative** | Losing or reverting it changes who can log in, or brings back what was revoked | One writer, checked against current state |
| **Transient** | Belongs to one attempt and expires. Losing it costs a retry. *Consuming* it can still be replay-sensitive | Shared between processes, consumed once |
| **Operational** | Limits, caches, activity dates, delivery. Losing it changes load or convenience | May be local if the effect is accepted |
| **Audit** | A record of what happened. Never read to decide | Keep, but never block or replay a login for it |

In the tables, *Restart* is whether the next step still works after a restart, and *Other process* whether it works on
another process that shares **the database, the RSA key, `DOMAIN` and the configuration**. Nothing else is shared.

State that is only in the memory of a process:

| State | Class | What a second process, or a restart, does to it |
|---|---|---|
| `LIMITER_LOGIN`, `LIMITER_UNAUTHENTICATED`, `LIMITER_ADMIN` (`ratelimit.rs:14-35`), by IP or IPv6 /64. They cover the token endpoint, requests without a login such as prelogin and approvals, and the admin's login | Operational | A separate budget each. Full again after a restart [F for the first, S for the others] |
| `WS_USERS`, `WS_ANONYMOUS_SUBSCRIPTIONS` (`notifications.rs:31-37`) | Operational | Connections only hear of changes that their own process handled [F; F, BUS-01] |
| `REFRESH_CACHE`, `CLIENT_CACHE` (`sso_client.rs:30-36`) | Operational, see [SSO](#sso) | Not shared [S] |
| The access token for the push relay (`push.rs:37`) | Operational: a credential that can be requested again | Each process requests its own [F, BUS-01]. That the relay accepts several for one installation is assumed [S] |
| `WEBAUTHN` (`webauthn.rs:41`) and the passkey login's verifiers | Configuration only. Challenges are in SQL or in a signed token | The same everywhere, with the same `DOMAIN` [F] |

## Password login

`POST /identity/connect/token`, `grant_type=password` (`identity.rs:404-520`), after a prelogin for the KDF settings.

| # | Step | Reads | Writes | Class and why | Restart / other process |
|---|---|---|---|---|---|
| 1 | Prelogin (`accounts.rs:2343`) | `users` by email. Unknown: settings picked by a hash keyed from the RSA key (`auth.rs:119`) | `LIMITER_UNAUTHENTICATED` | Operational: per-IP budget | Yes / yes, with the same RSA key |
| 2 | Rate limit (`ratelimit.rs:52`) | `LIMITER_LOGIN`, by IP | The same, in memory | Operational | **Reset / separate budget** [F] |
| 3 | Find the account, check the password (`identity.rs:420`, `:459`) | `users` | None | | |
| 4 | Disabled, client version (`:470`, `:480`) | `users.enabled`, key version | None. The disabled check comes after the password [F] | | |
| 5 | Upgrade the server-side hash (`:484`, `user.rs:481`) | `users.password_iterations` | `users.password_hash`, `password_iterations`. Conditional on the old values | Authoritative: the credential itself | Yes / yes |
| 6 | Unverified email, only with `SIGNUPS_VERIFY` (`:487`) | `users.verified_at` | `users.last_verifying_at`, `login_verify_count` | Operational: limits resending. A failed save is only logged | Yes / yes |
| 7 | Find or create the device (`:500`, `:915`) | `devices` | New `devices` row, **before the second factor** | Authoritative: holds the refresh token | Yes / yes |
| 8 | [Second factor](#second-factors) (`:502`) | | | | |
| 9 | New-device mail (`:706-767`) | `devices.created_at` = `updated_at` | Mail | Operational. Blocks the login only with `REQUIRE_DEVICE_EMAIL` | |
| 10 | Register for push, only with push and a push token (`:725`, `push.rs:87-133`) | Relay token | The relay's registration, then `devices`, **the whole row**, with `push_uuid` | Operational. Errors are only logged. Saving the row isn't: see the next step | The relay has it / yes [S] |
| 11 | Save the device (`:731`) | | `devices`, **the whole row**: `updated_at`, `twofactor_remember` and all the rest | Authoritative, as it includes the refresh token and trust keys | Yes / yes, see [finding 2](#findings) |
| 12 | Issue the tokens (`auth.rs`, `AuthTokens::new`) | `users.security_stamp`, `devices.refresh_token` | None. Access tokens aren't stored | | Yes / yes, with the same RSA key [F] |
| 13 | Event, only with `ORG_EVENTS_ENABLED` (`events.rs:299`) | `users_organizations` | `event` | Audit. Errors are ignored. An unknown account leaves none | |

A password has no replay protection of its own. A client that gets a push token later sends it with
`PUT /devices/identifier/<id>/token` (`accounts.rs:2550`), which registers and saves the device in the same way.

### Who issues what

| Login | Function (`identity.rs`) | Second factor | Device row | Refresh token, its `sub` | Access token's `scope` |
|---|---|---|---|---|---|
| Password | `password_login`, then `authenticated_response` (`:706`) | Asked for | Written | Yes, `password` [S] | `api offline_access` |
| Approval by a device | The same. The access code takes the place of the password | Asked for | Written | Yes, **also `password`** (`:517`) [S] | The same |
| Passkey | Then `authenticated_response` | **Skipped** | Written | Yes, `webauthn` [S] | The same |
| SSO | Then `authenticated_response` | Asked for, if the account exists | Written | Yes, `sso`, with the provider's token [P], unless [sessions are native](#refresh) [S] | The same |
| Personal API key | `user_api_key_login` (`:794`), **with an answer of its own** | **Skipped** | Written (`:855`) | **None** [F] | `api` |
| Organization API key | `organization_api_key_login` (`:886`), **a token of another type** | Not applicable | **None. This login writes nothing** [S] | None | `api.organization` |

So how somebody logged in is only told by `sub` in the *refresh* token, and not for approvals [S]. The access token always
has `amr: ["Application"]` (`auth.rs:293`), and its `scope` only sets the personal API key apart [S]. The organization's token
lasts one hour [S]. **The personal API key stays valid after all sessions are ended**, while the token that it gave
before doesn't [F]. It is `users.api_key`, authoritative.

## Second factors

`twofactor_auth` (`identity.rs:933-1067`). It is reached by password, approval and SSO logins. A passkey login skips it.

1. Read the factors. A failing read panics and answers 500 (`two_factor.rs:135`), so **no factor is skipped** [F].
2. Without factors, apply the organization policy (`two_factor/mod.rs:139`), which can revoke memberships: authoritative.
3. Record the attempt in `twofactor_incomplete`, only with mail and `INCOMPLETE_2FA_TIME_LIMIT` above 0
   (`two_factor_incomplete.rs:32`). Operational: it lets a job warn about it. For mobile SSO logins it also proves the
   first step when a code is requested by email (`email.rs`), which makes it transient authentication state.
4. Without a code, answer 400 `invalid_grant` with `TwoFactorProviders2`. Preparing it starts the WebAuthn and Duo steps.
5. Check the code as below, delete the `twofactor_incomplete` row, and issue a remember token if asked for.

| Factor | State and class | Consumed once by | Lifetime | Restart / other process |
|---|---|---|---|---|
| **TOTP** (`authenticator.rs:106`) | `twofactor.data` secret, authoritative. `twofactor.last_used`, authoritative: global replay state | Time step must be above `last_used`. **Read, compare, save: not atomic** [S] | One step of drift either way | Yes / yes [F] |
| **Email** (`email.rs:148`, `:282`) | `twofactor.data`: address authoritative, `last_token`, `token_sent` and `attempts` transient, in one JSON value | Token cleared on success or after 3 wrong codes. A new code replaces the last one [F]. **Read, compare, save: not atomic** [S] | 600 s, `EMAIL_EXPIRATION_TIME` | Yes [F] / yes [S] |
| **WebAuthn** (`webauthn.rs:431-540`) | `twofactor` type 7 keys with counter, authoritative. Type 1004 challenge, transient | Challenge deleted before the answer is checked, so **a wrong answer uses it up as well** [F]. **Find, then delete: not atomic** [S]. One challenge per *account*: a second login replaces the first [F] | None on the server | Yes [F] / yes [S] |
| **Duo** (`duo_oidc.rs:375`, `:412`) | `twofactor_duo_ctx` state and nonce, transient. Keys authoritative | Two controls. Here: the context is deleted after it is found, and a failed delete is ignored (`:323`, `:336`). At Duo: its code is redeemed once, by exchanging it | 300 s, purged by a job | Yes / yes [S] |
| **YubiKey OTP** (`yubikey.rs:223`) | `twofactor.data` key ids, authoritative. Nothing is written | Only the counter at Yubico, or the configured server | Decided there | Yes / yes [S] |
| **Recovery code** (`identity.rs:1020`) | Deletes all `twofactor` rows and every `devices.twofactor_remember`, then clears `users.totp_recover`. Authoritative, **in separate statements** | The code is cleared last. By then there is no factor left to ask for | None | Yes / yes |
| **Remember token** (`identity.rs:997`) | `devices.twofactor_remember`, authoritative: it stands in for a factor | Reusable by design. Must equal the stored one *and* name this device and account | 30 days, `TWO_FACTOR_REMEMBER_DAYS` | Yes / yes [F] |

- A wrong remember token **deletes the right one**, also when another account sends it from the same device [F].
- What makes the account forget remembered devices is in the [table of revocations](#logout-and-revocation).
- Setup has transient rows too: type 1002 for email, 1003 for WebAuthn. Each step carries a signed `api.2fa` token.
- Codes for protected actions (type 2000, `protected_actions.rs`) last 600 s, have the same attempt limit, and are deleted
  on use, which isn't atomic either [S].

## Passkey login

`grant_type=webauthn` (`webauthn_login.rs`, `identity.rs:523`). Needs a `DOMAIN` with a host name, and `SSO_ONLY` off.

| # | Step | State | Class | Replay protection and lifetime | Restart / other process |
|---|---|---|---|---|---|
| 1 | Assertion options | **None stored.** The challenge goes to the client in a signed token | Transient | 17 minutes | Yes / yes [F] |
| 2 | Find the account and passkey | `users`, `webauthn_credentials` | | | |
| 3 | Check the answer, mark it used (`webauthn_credential.rs:173`) | `webauthn_credentials.last_challenge_issued_at`, `credential` with the counter | Authoritative: global replay state | **One conditional update.** Older challenges of that passkey stop working [F] | Yes / yes, refused on both [F] |
| 4 | Device, tokens, mail, event | As for a password. No second factor, but the organization policy applies | | | |

Registering one uses the same kind of token, for 7 minutes. Within that time only the unique credential id keeps the
answer from being used again [S]. This is the model for IAM-03: portable, atomic, and nothing to clean up.

## SSO

`sso.rs`, `sso_client.rs`, `identity.rs:202-402` and `:1355-1505`. What the server keeps between the steps is
in `sso_auth`, keyed by `state`. **The browser holds a part as well**: the cookie `VW_SSO_BINDING`, a random value of which
`sso_auth` only has the SHA-256 hash [S], and the client its `state` and PKCE verifier.

| # | Step | Writes | Class | Protection | Restart / other process |
|---|---|---|---|---|---|
| 1 | `GET /connect/authorize` (`identity.rs:1471`) | `sso_auth`: state, nonce, the client's PKCE challenge, redirect, hash of the cookie. **In the browser**: the cookie, only for `/identity/connect/`, `HttpOnly` [S] | Transient | Only `S256`. The challenge goes on to the provider only with `SSO_PKCE`, on by default [S]. The cookie lasts 10 minutes [S] | Yes [P] / yes [S] |
| 2 | `GET /connect/oidc-signin` (`:1369`). **A GET that writes** | `sso_auth.code_response` or the error. **In the browser**: clears the cookie (`:1422`) [S] | Transient | The cookie must match the hash [P]. It is cleared once it did, so the same browser can't repeat the callback [S]. **The update in SQL is separate and has no condition**: it doesn't look whether there is an answer already. Two at once, or a copy of the cookie, can replace it until step 5 deletes the row [S] | Yes [P] / yes [S] |
| 3 | `grant_type=authorization_code` (`sso.rs:248`) | `sso_auth.auth_response`: who it is, **with the provider's tokens in plain text** [S] | Transient, secret | The server checks the PKCE verifier against its own row, and the nonce. The provider redeems its code once, and checks PKCE as well if `SSO_PKCE` is on. A second call, after the second factor, reuses this row, and the server checks the verifier again [S] | Yes / yes [S] |
| 4 | Link or create the account (`identity.rs:231-355`) | `users`, `devices`, later `sso_users` | Authoritative | `sso_users.identifier` | |
| 5 | Redeem (`sso.rs:326`) | Deletes `sso_auth`, then saves `sso_users` | Deleting: consumes transient state. Link: authoritative | Later calls find nothing [P]. **The number of deleted rows isn't checked**, so two at once can both get past it [S]. What they share by then is the answer of the provider, which was exchanged once. For an account that isn't linked yet, the second insert into `sso_users` fails on its keys. Not one transaction | Yes / yes [S] |
| | Abandoned flows | `sso_auth` rows | Transient | Ignored after 10 minutes, deleted daily | |

`GET /sso/prevalidate` signs a token for 2 minutes that nothing checks. Process-local state:

- `CLIENT_CACHE` (`sso_client.rs:30`): provider metadata and keys. Operational, off by default.
- `REFRESH_CACHE` (`sso_client.rs:36`): the provider's answer to a refresh token, for 30 seconds, **errors included**.
  Operational in intent, but it is what keeps simultaneous refreshes from using a rotating token twice. It is not shared
  [S].

## Trusted devices

`device-trust.json` has the server's part [F]. The existing `sso_trusted.spec.ts` has the client's: enrolment, login, and
that **trust outlives a key rotation with a new password** [P].

| Step | State | Class |
|---|---|---|
| Trust a device, `PUT /devices/<id>/keys` (`accounts.rs:2610`), only by the device itself | `devices.encrypted_user_key`, `encrypted_public_key`, `encrypted_private_key` | Authoritative: durable and global, until removed |
| Log in on it | The keys are returned with the SSO login. The device decrypts them with a key that never leaves it | |
| Untrust, or report lost trust (`accounts.rs:2484`, `:2509`) | Clears the three columns | Authoritative |
| Key rotation (`accounts.rs:1843`) | Rewrites the first two for each trusted device | Authoritative, together with the account's keys |

There is no expiry or replay protection, as the keys are useless without the device. They share a row with the refresh
token, but not its life: **ending the sessions by a new password or address replaces the refresh tokens and keeps the
trust**. Only what deletes the device ends the trust with it [F]: see the [table of revocations](#logout-and-revocation).

## Login with device

| # | Step | State | Class | Protection | Restart / other process |
|---|---|---|---|---|---|
| 1 | Ask, `POST /auth-requests` (`accounts.rs:2656`) | New `auth_requests` row, `UserRequestedDeviceApproval` event | Transient. Audit | The device must be known, with the same type | Yes / yes |
| 2 | Wait on the anonymous hub (`notifications.rs:173`) | `WS_ANONYMOUS_SUBSCRIPTIONS`, in memory | Operational: only a hint | The id of the request is the only credential. The number of connections per address is limited [F, [BUS-01](BUS-01-notification-behavior.md)] | **Lost / not notified** [F] |
| 3 | Approve, `PUT /auth-requests/<id>` (`:2720`) | `approved`, `enc_key`, `response_date`, `response_device_id`, as a whole row. Denying deletes the row, and sends no message [F, BUS-01] | Transient, but **grants access**, so replay-sensitive | Refused once answered [F]. **Read, check, save: not atomic** | Yes / yes [F] |
| 4 | Fetch, `GET /auth-requests/<id>/response` (`:2780`) | None | | Access code, IP and device type. **No expiry, and not used up** [F] | Yes / yes [F] |
| 5 | Log in with the access code (`identity.rs:430-458`) | | | Within 5 minutes, same IP, approved. Not bound to the device that asked [F] | Yes / yes [F] |
| 6 | Use it up, after the second factor (`:505`, `auth_request.rs:198`) | `authentication_date` | Authoritative while it lasts: consumption | **One conditional update** [F] | Yes / yes |
| | Purge | Rows older than 15 minutes | Transient | Job, each minute | |

Polling step 4 makes the flow complete without the hub. The IP has to be the client's, so every replica has to see the same
address (`IP_HEADER`).

## Refresh

`grant_type=refresh_token` (`identity.rs:166-199`, `auth.rs:1556-1598`).

| # | Step | Reads | Writes | Class |
|---|---|---|---|---|
| 1 | Check the signature and expiry | | | |
| 2 | Find the device by the token inside (`auth.rs:1571`) | `devices.refresh_token` | | |
| 3 | Save the device (`:1576`) | | `devices`, **the whole row**, for `updated_at` | Operational in intent. Authoritative in effect |
| 4 | Find the account (`:1578`) | `users` | | |
| 5 | SSO only: renew with the provider (`sso.rs:434`) | `REFRESH_CACHE` | The same, and the provider's own state | Authoritative at the provider |
| 6 | Save the device again (`identity.rs:186`) | | As step 3 | As step 3 |

- **The device's own token doesn't rotate.** The new refresh token is another signature around the same
  `devices.refresh_token`. In a native session the old one works until it expires, also after another login on that
  device [F]. The server has no reuse detection to make portable.
- **The provider's token may.** It is wrapped in the refresh token of an SSO session, next to the device's own. If the
  provider replaces it, only the new refresh token has the new one, and the old one works only for as long as the provider
  or `REFRESH_CACHE` still goes along with it [S].
- `users.enabled`, the security stamp and the client id aren't checked. Revocation works because it deletes the devices or
  replaces their tokens.

Who decides on the session, after steps 1 to 4:

| Session | Step 5 | Access token lasts | Refresh token lasts | On two processes |
|---|---|---|---|---|
| Native: password, approval, passkey | Nothing else is asked. With `SSO_ONLY` it ends: `invalid_grant` [S] | 2 h | 30 days, mobile 90 | Yes [F] |
| SSO with `SSO_AUTH_ONLY_NOT_SESSION` (`auth.rs:1583`) | The same: a native session without the provider [S] | 2 h [S] | 30 days, mobile 90 [S] | Yes [S] |
| SSO, the provider gave a refresh token (`sso.rs:442`) | Exchanges it, by `REFRESH_CACHE` [P] | As the provider's access token [S] | As the provider's refresh token, if that is a JWT of the configured issuer with an expiry. **Any other, such as an opaque one: 30 days from each refresh**, also on mobile, whatever the provider's own limit is (`sso.rs:399-405`) [S] | Two at once both reach the provider [S] |
| SSO, the provider gave none (`sso.rs:456`) | Asks the provider's **userinfo** with the access token, without a cache. **Refused with less than 5 minutes left** [S] | As the provider's access token. A refresh gives a new one with **the same end** [S] | The same end, but of no use in the last 5 minutes [S] | Yes [S] |

In the last case the refresh stops before the access token does. An access token that was already issued keeps its expiry,
and works until then if the guard accepts it: those last 5 minutes only end the *refresh* [S]. A client that renews in
them, as the [clients](#other-clients-from-source-only) do, gets `invalid_grant` and logs out by itself [S].

With SSO turned off, every SSO session gets `invalid_grant` [S].

What a refresh answers depends on where it stops. These are the stages in [DB-01](DB-01-consistency-boundaries.md#login-refresh-and-sync):

| Stage | Answer | Already done by then |
|---|---|---|
| No connection in the pool, before all of it | **503** [F] | Nothing |
| No token | 400 `refresh_token cannot be blank`, without `invalid_grant` [F] | Nothing |
| A malformed, expired or wrongly signed token, or an access token | 400 `invalid_grant` [F] | Nothing |
| The device isn't found, **or can't be read** | 400 `invalid_grant` [F] | Nothing |
| The first save fails, after ten tries | 400 `invalid_grant` [F] | Nothing |
| The account isn't found, **or can't be read** | 400 `invalid_grant` [F] | **The device is saved**, with a new `updated_at` [F] |
| The provider can't be reached, or answers 408, 429, 5xx or `invalid_client` | 503 [P for a provider that is down, S for the rest] | The device is saved |
| The provider refuses the session | 400 `invalid_grant` [P]. For a token that was just used, the cache hides it [P], for up to 30 s [S] | The device is saved |
| The second save fails, after ten tries (`identity.rs:186`) | 400 **without `invalid_grant`** [F, DB-01], with the message `Error saving device` [S] | The device is saved. **The provider may have rotated its token, and the client doesn't get the new one** [S]. If it tries again on this process within 30 s, it gets it from the cache. After that the provider may refuse the old one [S] |
| None | 200 [F] | The device is saved twice |

## Logout and revocation

**The session of a single device can't be revoked on the server.** When a client logs out it forgets its tokens, and no
route ends them: both `POST /devices/<id>/deactivate` and `DELETE /devices/<id>` are 404, and `clear-token` only concerns
push. The tokens of a device that logged out keep working until they expire [F]. What can be ended is all sessions of an
account. The admin page has a logout of its own (`admin.rs:353`): it removes the cookie from the browser, and a copy of
the cookie stays valid for the rest of its 20 minutes [S].

What an action does to the *other* devices of the account differs by what it is that they hold:

| Action | Access tokens | Refresh tokens | Remember tokens | Trust | Logout message |
|---|---|---|---|---|---|
| End all sessions (`accounts.rs:1986`) | 401 | Gone | Gone | **Gone**, with the device | Yes |
| Change the password (`:1039`) | 401 [F], except on four routes (`:1079-1084`): the list of passkeys [F], and contacts, public keys and key rotation [S]. For 2 minutes [S] | Replaced, **also of the acting device** | Cleared | **Kept** | All but the acting device |
| Change the email (`:2076`). Checking the code from the mail, and marking the address as verified, are [S] | 401 | Replaced | Cleared | **Kept** | Yes |
| Change the KDF (`:1199`) | Kept | Kept | Kept | Kept | Yes, with a reason for which the web clients stay logged in |
| Key rotation with a new password (`:1880`) | 401 [F, DB-01] | Replaced [F, DB-01] | Cleared [S] | **Kept**, wrapped anew [P, F by DB-01] | All but the acting device [P] |
| Key rotation without one (`:1887`) | The old stamp is accepted for 2 hours [S] | Replaced [S] | Cleared [S] | Kept, wrapped anew [S] | All but the acting device [S] |
| Key rotation that upgrades to v2 keys | Kept [S] | Kept [S] | Kept [S] | Kept, wrapped anew [S] | The same, with a reason [F, BUS-01] |
| Recovery by an organization: **second factor only** (`organizations.rs:3811`) | **Kept** | **Kept** | Cleared [S], with the factors | Kept | **Yes, though the tokens still work** |
| Recovery by an organization: password (`:3807`) | 401 | Replaced | Cleared | Kept | Yes |
| Emergency takeover (`emergency_access.rs:747`). Checking the address of the contact by mail is [S] | 401 | Replaced | Cleared [S], with the factors | Kept | **None** |
| Recovery code (`identity.rs:1020`), admin removes the factors (`admin.rs:548`) | Kept [F, S] | Kept [S] | Cleared [S] | Kept [S] | None [S] |
| Admin: deauthorize (`admin.rs:503`) | 401 | Gone | Gone | Gone | Yes, **before the rest** |
| Admin: disable (`:524`) | 401 | Gone, also once enabled again | Gone [S] | Gone [S] | Yes [S] |
| Delete the account (`accounts.rs:2237`) | 401 | Gone | Gone [S] | Gone [S] | Yes |
| Untrust, lost trust (`accounts.rs:2484`, `:2509`) | Kept | Kept | Kept [S] | Cleared | None [S] |

Everything in this table without a mark is [F]. All of these writes are authoritative, and none of the actions is one
transaction: DB-01 has what an interrupted one leaves. The message is operational. [BUS-01](BUS-01-notification-behavior.md#event-inventory)
has its envelope, who receives it, and what is submitted to the push relay. For sessions it matters that:

- **WebSocket**: it goes to the connections that *this* process has, at once. None is sent later or to another process [F].
- **Push relay**: whichever process handles the action submits it, once [F, BUS-01], in the background and without a second
  attempt (`push.rs:195-230`). An error is only logged [S]. Deauthorizing also unregisters the devices at the relay
  after that, and disabling doesn't [S].
- **It doesn't prove that the sessions ended.** Ending all sessions, disabling and deauthorizing send it before the devices
  are deleted. Those first two, and a new password or email, also send it when saving the account failed [S].

**Connections outlive all of it.** The hub checks the signature and expiry when a client connects
(`notifications.rs:137`), and never again. A device that was logged out still receives messages on its open connection, and
can open a new one until its access token expires, also after the account is deleted [F]. A logout on one process isn't
sent to connections on another [F].

## Tokens

All are RS256, signed with the one `rsa_key.pem`, with 30 seconds of leeway (`auth.rs:132`). `iss` is the origin of
`DOMAIN` and a suffix, which keeps the types apart. Access and refresh tokens share one, and differ in their claims.

| Token | `iss` suffix | Carries | Lifetime | Checked against |
|---|---|---|---|---|
| Access | `login` | account, device, `sstamp`, name, email, premium, `client_id`, scope, and an `amr` that is always `Application` | 2 h. SSO with the provider's session: until the provider's access token expires, also when it can't be refreshed any more [S] | API: signature, `devices`, `users`, stamp (`auth.rs:674-735`). Not `enabled`. **Hub: signature only** |
| Refresh | `login` | `sub`: the kind of login, `password` also for an approval [S]. `devices.refresh_token`. SSO with the provider's session: also the provider's refresh token [P], or its access token [S], readable by the client | 30 days, mobile 90. SSO with the provider's session [S]: the expiry of the provider's refresh token if it is a JWT with one, **30 days if it is opaque**. Without one, that of the access token, and refused in its last 5 minutes. See [refresh](#refresh) | `devices`, `users`, and for SSO with the provider's session the provider |
| Organization API key | `api.organization` | organization, key id, scope | 1 h | `organization_api_key` |
| Remember device | `2faremember` | device, account | 30 days | Equal to `devices.twofactor_remember` |
| Second factor setup | `api.2fa` | account, factor, its data, whether enabled | 5 min | Account and current factor. Can be used again meanwhile |
| Email code after SSO | `api.2fa` | account, email | 5 min | Account and email |
| Passkey challenge | `webauthn` | purpose, account, issue time, challenge | 17 min, registration 7 | `last_challenge_issued_at`, except for registration |
| SSO prevalidation | `sso` | | 2 min | Nothing |
| Registration | `register_verify` | email, name, verified | 30 min | Signature and email |
| Email verification, account deletion | `verifyemail`, `delete` | account | 120 h | Signature and account |
| Organization and emergency invitation | `invite`, `emergencyaccessinvite` | email, membership or grant | 120 h | Signature and the pending row |
| Admin, a cookie | `admin` | | 20 min | **Signature only**, also after its logout |
| Send access, file download | `send`, `file_download` | Send or cipher, and file | 2 min, 1 min | **Signature only** |

Every process needs the same key and `DOMAIN`. With another key, all of these are refused, which for a refresh means
`invalid_grant` and a logout.

## Outages that look like something else

This extends the list in [FND-01](FND-01-failure-contracts.md). The cause is the same nearly everywhere: a model turns any
SQL error into "not found" with `.ok()`, and `error.rs` answers 400 for any error without a code. Only a connection
that can't be taken from the pool gives 503 (`db/mod.rs:550`), and in the guard of authenticated requests even that becomes
401 [F]. So **with an exhausted pool a refresh is answered by 503 and the API by 401** [F].

### Reported as a rejection

| Where | What fails | What the client gets |
|---|---|---|
| `auth.rs:705` | Pool, in the request guard | 401 [F] |
| `auth.rs:709`, `:713` | `devices` or `users` lookup | 401 [F] |
| `auth.rs:1571`, `:1576`, `:1578`, by `identity.rs:163` | Lookup or **first save** during a refresh: see its [stages](#refresh) | `invalid_grant` [F] |
| `identity.rs:186` | The second save of a refresh | 400 without `invalid_grant` [F, DB-01], `Error saving device` [S]. The provider may already have rotated its token [S] |
| `identity.rs:420`, `email.rs` (`send_email_login`) | `users` lookup | `Username or password is incorrect. Try again` [F] |
| `identity.rs:431` | `auth_requests` lookup | `Auth request not found. Try again.` [F] |
| `identity.rs:807`, `:893` | API key lookup | `Invalid client_id` [F] |
| `webauthn_login.rs:207`, `:211` | `users`, `webauthn_credentials` lookup | `Invalid credential` [F] |
| `accounts.rs:2667`, `:2672`, `:2703`, `:2730`, `:2789` | `auth_requests`, `devices` lookup | `AuthRequest doesn't exist` [F for `:2789`] |
| `webauthn.rs:431`, `:483` | Factor or challenge lookup | `No Webauthn devices registered`, `Can't recover login challenge` |
| `email.rs:150`, `:291` | Factor lookup | `Two factor not found` |
| `duo_oidc.rs:433`, `:475` | Context lookup, or Duo while it exchanges the code | `Error validating duo authentication`, and a **failed-login event** |
| `duo_oidc.rs:168`, `yubikey.rs:237` | Duo health check, Yubico | 400, with a message that it couldn't be reached |
| `identity.rs:1410`, `sso.rs:255` | `sso_auth` lookup | `Cannot retrieve sso_auth`, `Invalid code cannot retrieve sso auth` |
| `sso_client.rs:279`, `:329` | The provider's token and userinfo endpoints during a login | 400. Discovery before it gives 503 [P] |
| `email.rs:159`, `identity.rs:706-767` with `REQUIRE_DEVICE_EMAIL` | SMTP | 400, with the new code already saved |

### Succeeds as if nothing happened

| Where | What fails | Effect |
|---|---|---|
| `accounts.rs:2350` | `users` lookup in prelogin | **200 with made-up KDF settings** [F]. The client derives a wrong hash, and the login says the password is wrong |
| `accounts.rs:2421` | Lookup for `knowndevice` | `false` [F]: a known device is treated as new |
| `organization.rs:1562` | Memberships with the two-step policy | **The policy isn't enforced** for this login |
| `authenticator.rs:119` | `twofactor` lookup, after the factors were read | Checks against `last_used` 0: **a used code is accepted again**, if the save then works |
| `user.rs:779`, `:791`, from `identity.rs:231`, `:233` | Lookups of the provider's identity and of the email in an SSO login | The email counts as new, and an account is created for it. See [finding 15](#findings): **on MySQL and MariaDB this can overwrite an account** [S] |
| `identity.rs:923` | `devices` lookup in a login | The upsert **replaces** the device's row: new refresh token, no trust keys |
| `two_factor/mod.rs:117` | Saving a new recovery code | The factor is enabled without one |
| `duo_oidc.rs:323`, `:336` | Deleting the Duo context | It can be presented again until it expires |
| `events.rs:299-338` | Saving an event | It is missing |

### Kept apart already

The provider during a refresh, and its discovery: 503 [P]. `twofactor` can't be read: 500 [F]. The pool outside the guard,
such as in `/connect/token`: 503 [F].

## What clients do with it

### Web vault, executed

`auth_state.spec.ts`, web vault `v2026.11.5`. Unlocking checks the master password locally, then refreshes and syncs.
**Locking loads the page again**, and the items are only in memory. The locked page refreshes and syncs to get them back.
"Locked" below is after that sync.

| State | Answer | What the web vault does |
|---|---|---|
| Locked, then unlocked offline | Connection refused, by the browser and with the server stopped | **Opens, with the items it had**. The first thing it asks for is a refresh, which fails. It doesn't load the page again. Continues when the server is back |
| The same | 503 on everything | The same |
| Locked, and so loaded again, during the outage | 503 on everything but the page itself | Loads, and asks for the master password. Accepts it, and then shows **no items and "Loading"**. How long it stays so wasn't observed. The session is kept: after a reload with the server back, the items are there |
| The same | `invalid_grant` on refresh | **Logs out after that one answer.** The items are gone, also after a reload |
| The same | 401 from the API, twice | Refreshes, then sends the sync twice **with the same access token**, without another refresh in between, and **logs out** |
| The same | 401 from the API, once | Stays logged in |
| Access token expired while it was locked, by the browser's clock | Refresh 200 | Refreshes first. No request to the API carries the expired token |
| Logged in, connected to the hub | Logout message | Logs out at once |
| Reloaded, server running | | Asks for the master password, not for a login |
| Locked, reloaded or opened, server stopped | | **Doesn't load.** The page comes from the server, and nothing is kept for offline use |
| Signed out, login page open | Connection refused, by the browser | Stays there. It fails at the prelogin, before the password is sent. Logging in works once the server is back |
| Signed out | Server stopped | **Doesn't load** |

So an open tab survives an outage, but only until it is reloaded or locks itself, and only if the outage isn't reported as
401 or `invalid_grant`. The fixtures show that a failing database is, today. With 503 the web vault keeps its session,
which isn't the same as being usable: after a lock or a reload there was nothing to read.

The 503, 401 and `invalid_grant` answers were made up in the browser, with the bodies that the server sends. Stopping the
server and the admin's deauthorization were real. The expired token was so by the clock of the browser only: the server
would still have taken it, and the new one looked just as expired. So that test shows the order of the requests and
which token they carry, and not what the server does with an expired token, which `expired.json` has.

### Other clients, from source only

**Not executed.** Read at the tags below. What each client does in practice is for IAM-06.

| Client | Source | Logs out on | Stays logged in on |
|---|---|---|---|
| Browser extension `browser-v2026.11.3`, desktop `desktop-v2026.11.2`, CLI `cli-v2026.11.2` | `bitwarden/clients`, shared with the web vault | `invalid_grant` with 400 on refresh (`libs/common/src/services/api.service.ts:1663`); 401 after one retry, or **403**, on any authenticated call (`:1473`, `:1637`); a logout message, unless its reason is a KDF change or key rotation (`libs/common/src/platform/server-notifications/internal/default-server-notifications.service.ts:246`); another security stamp in a sync, or a negative revision date (`libs/common/src/platform/sync/default-sync.service.ts`) | 5xx, 429, no connection, any other 400 |
| Android `v2026.12.0-bwpm` | `bitwarden/android` | `invalid_grant`, **401 or 403** on refresh (`app/src/main/kotlin/com/x8bit/bitwarden/data/auth/repository/AuthRepositoryImpl.kt:667`); another security stamp in a sync (`.../data/vault/manager/VaultSyncManagerImpl.kt:349`); a logout push | 5xx, no connection. An API 401 leads to **one refresh and retry**, and a second 401 is only an error (`network/src/main/kotlin/com/bitwarden/network/interceptor/AuthTokenManager.kt`) |
| iOS `v2026.12.0-bwpm` | `bitwarden/ios` | `invalid_grant`, **401 or 403** on refresh (`BitwardenShared/UI/Platform/Application/AppProcessor.swift:845`); another security stamp in a sync (`BitwardenShared/Core/Vault/Services/SyncService.swift:443`); a logout push | 5xx, no connection. An API 401 leads to one refresh and retry (`Networking/Sources/Networking/HTTPService.swift:153`) |

The three clients in the first row have the same `api.service.ts` as the web vault at its tag. `default-sync.service.ts`
differs in the extension. On logout they clear the synced vault and the keys (`apps/browser/src/background/main.background.ts:2093`,
`apps/cli/src/auth/logout/cli-logout.service.ts`, `apps/desktop/src/app/app.component.ts:715`), and Android clears its data
even on what it calls a soft logout (`app/src/main/kotlin/com/x8bit/bitwarden/data/auth/manager/UserLogoutManagerImpl.kt:75`).
Afterwards there is nothing to unlock offline.

All of them renew an access token that has less than five minutes left. With native sessions, a client that is used
refreshes at least every two hours, so an outage of the refresh reaches every active client within that time. With SSO it
is the lifetime of the provider's access token.

**What an answer does to a client depends on the request**, and not on the status alone. This agrees with the
[HTTP policy in NET-01](NET-01-client-proxy-requirements.md#client-timing-evidence), which has the same paths at other tags:

| Answer | To a refresh | To an authenticated API call |
|---|---|---|
| 400 `invalid_grant` | All log out. Web vault [P], the others [S] | No meaning |
| 401 | Web vault, extension, desktop, CLI: an error, **stays logged in**. Android, iOS: **logs out** [S] | Web vault, extension, desktop, CLI: one more try, mostly with the same token, **then logs out**. Web vault [P], the others [S]. Android, iOS: one refresh and one more try. A second 401 is an error, **without a logout**, unless that refresh ends the session [S] |
| 403 | As 401 [S] | Web vault, extension, desktop, CLI: logs out. Android, iOS: an error [S] |
| 5xx, no connection | No client logs out. Web vault [P], the others [S] | The same |
| Any other 400 | No client logs out [S] | No client logs out [S] |

So during an outage neither 401 nor `invalid_grant` may be sent in place of 5xx. That a client stays logged in says nothing
about what it can still show, which for the web vault is nothing after a reload.

## Findings

None of these is fixed here. Each is pinned where it says so.

1. **A database error can log clients out and erase what they had.** In a refresh, a lookup that fails or a first save that
   fails, as on a read-only standby, gives `invalid_grant` [F]. In an authenticated request, a lookup that fails or an
   exhausted pool gives 401 [F]. Who logs out on that 401 differs by client, see above. A second save that fails gives an
   ordinary 400 [F, DB-01], and an exhausted pool gives a refresh 503 [F]: neither logs out. For **IAM-04**, and for
   AVL-01: a refresh needs writes today, also before it fails.
2. **A refresh can undo a revocation.** It reads the device and then writes the whole row, inserting it if it is gone. When
   the sessions are ended in between, the device is back and gets a token with the new security stamp [F, SQLite: a trigger
   ends them at the moment of the write]. How often that happens wasn't measured. The save repeats for up to 5 seconds,
   and more processes make it more likely. Logins write the same way. For **IAM-05**.
3. **One device can't be logged out on the server**, and the hub never checks a connection again [F]. For **IAM-05**:
   whether sockets must close.
4. **Messages stop at the process.** An approval or a logout reaches no connection on another process [F]. Approvals still
   complete by polling. A logout then only shows at the next API call or refresh. For **BUS** and **IAM-05**.
5. **Consumption isn't atomic** for TOTP, email codes, the WebAuthn challenge of a second factor, Duo's context, codes for
   protected actions, the SSO state at redemption, and answering an approval request. All from source: that two at once
   both pass wasn't run. What limits the damage differs: Duo and the SSO provider redeem their code once anyway. A passkey
   login and a login with an approval **are** conditional updates, and show how. For **IAM-03**, which
   [made them atomic](IAM-03-authentication-state-store.md#atomic-consumption).
6. **One WebAuthn challenge per account** [F]: two logins at the same time break each other. For **IAM-03**.
7. **An outage of `users` in prelogin is answered with made-up KDF settings** [F]. For **IAM-04**.
8. **The refresh cache for SSO is per process** and also hides the end of a session at the provider [P], for up to 30
   seconds [S]. With rotating tokens, two processes can trigger the provider's reuse detection [S]. Sessions without the
   provider's refresh token don't use it. For **IAM-05**.
9. **The two-step login policy isn't enforced when its query fails** [S]. For **IAM-04**: no factor or policy may be skipped.
10. **The acting device is logged out by its own password change** at its next refresh, although it is left out of the
    message [F].
11. **Rate limits multiply** by the number of processes and reset on restart [F]. For **IAM-05** or NET.
12. **A device row is created before the second factor** [S], so a password alone is enough to add one. It also makes the
    device known, which is what asking for an approval requires.
13. **The provider's tokens** are in plain text in `sso_auth` [S]. Its refresh token is also readable in the refresh token
    that the client gets [P]. For **IAM-03**, when the state moves.
14. **The personal API key survives** ending all sessions [F]. Rotating it is a separate action.
15. **An SSO login can overwrite an account, on MySQL and MariaDB** [S, confirmed in review, not run]. The result is a
    committed loss of data. Whether it also gives anybody access wasn't established.
    - *Conditions.* The lookup of the provider's identity returns nothing, which is normal for one that isn't linked. The
      lookup of the email returns nothing although the account exists, as both turn an SQL error into "not found"
      (`user.rs:779`, `:791`). The request passes the checks for SSO signups and for a verified email
      (`identity.rs:309-345`).
    - *What is written.* The new account is saved by an upsert, which on these databases also matches the unique email
      (`user.rs:460`). The id of the account stays, and so does all that refers to it. Every other column gets the
      value of a new account: no password, no wrapped key, no key pair, no API key, a new salt and security stamp, and the
      default KDF settings. The password no longer opens the vault. Copies of the account key that are wrapped for something
      else, such as a trusted device, are in other rows and stay.
    - *What the login answers* is separate. It goes on with the id of the account that it meant to create, which doesn't
      exist. So at the latest the link to the provider fails, and with it the login, after the account was written.
    - *SQLite and PostgreSQL* only match the id, so the unique email refuses the insert.

    For **IAM-04** and **DB-06**: lookups that tell a failure from "not found", and an SSO signup that can only insert.
16. **Actions that end sessions don't end the same things** [F]. A new password or email keeps the trust of every device.
    When an organization only removes the second factor, the devices are told to log out while their tokens still work. An
    emergency takeover ends the sessions without telling anybody. For **IAM-05**.
17. **A login can't be told by its access token**: `amr` is a constant, and an approval counts as a password [S]. For **IAM-02**.

### For the packages that follow

- **IAM-02**: password, approval, passkey and SSO end in the same `authenticated_response`. The two API keys don't, and only
  the personal one has a device. Keep three things apart: the *proof* (with an approval as one of its own), the `sub` of
  the refresh token, which decides how the session is renewed, and the access token, which has neither. Passkeys and
  the personal API key skip the second factor. See [who issues what](#who-issues-what).
- **IAM-03**: everything a login needs between its steps is already in SQL, in a signed token, or with the client. The last
  is how SSO ties a login to its browser: an opaque cookie there, and its hash in `sso_auth`. So the cookie has to reach
  whichever process handles the callback, under the same `DOMAIN` [S], and recording the callback's answer still needs a
  condition in SQL. No flow needs the process that started it, except for the hub [F for approval, passkey, TOTP and
  remember, P for SSO over a restart].
- **IAM-04**: the two lists above and the [stages of a refresh](#refresh) are the work list. At each stage, what was already
  written matters as much as the answer. `database-failures.json` and `pool-exhausted.json` will change with it, and the
  lines of DB-01's `NOW` that name it.
- **IAM-05**: what has to be shared is the RSA key, `DOMAIN` and the configuration. Findings 2, 3, 4, 8, 11 and 16 are open.
- **AVL-01**: every refresh **writes**, and every login but that of an organization's API key. Without writes, an access
  token that is still valid keeps reading [F], as long as the guard can read the device and the account, and the session
  isn't ended. That is for at most two hours with native sessions and with `SSO_AUTH_ONLY_NOT_SESSION`. Otherwise it is
  until the provider's access token expires, whether or not it can still be refreshed [S]. To stay logged in, a client must
  get neither `invalid_grant` nor, by client, 401 or 403. The web vault has no offline copy: after a lock or a reload it
  needs a server that can answer a refresh and a sync, and a refresh writes.

## Strength

Each mutation was built into the server and run against all of `identity.test.mjs` on SQLite. Without a mutation that
binary passes.

| Mutation | Fixtures that fail |
|---|---|
| A refresh replaces the refresh token | refresh tokens, failing database |
| The stamp isn't checked | expired tokens, changing the password, changing the email address, organization resets the password, emergency takeover |
| Ending sessions keeps the devices and their tokens | ending all sessions, changing the password, changing the email address, organization resets the password, emergency takeover, deleting the account, admin, disabled, TOTP, two processes |
| Ending sessions also clears the trust of devices | changing the password, changing the email address, organization resets the password, emergency takeover |
| Ending sessions keeps the remember tokens | changing the password, changing the email address, organization resets the password |
| Removing the second factor of a member ends their sessions | organization removes the second factor |
| A remember token of another account on the same device is accepted | TOTP codes and remembered devices |
| A refused refresh isn't `invalid_grant` | refresh, expired tokens, disabled, failing database, two processes, and each way of ending sessions |
| A failed save or account lookup in a refresh gives 503 | failing database |
| The answer to prelogin lacks the KDF settings | failing database |
| The answer to an approval lacks the encrypted key | login with device, two processes, failing database |
| The answer to a login with the personal API key lacks the access token | personal API key |
| An approval can be used twice | login with device |
| A TOTP code can be used twice | TOTP, two processes |
| An email code can be used twice | codes by email |
| A passkey answer can be used twice | passkey |

## Not covered

- **Duo and YubiKey** are only traced. Both need their service, or a stand-in for it.
- **SSO** was run with SQLite only, not on two processes, and only with a provider that gives a refresh token.
  `SSO_AUTH_ONLY_NOT_SESSION` and sessions on the provider's access token are traced only.
- **Concurrent** use of one code isn't a fixture: the outcome depends on timing. Finding 2 is, as a trigger fixes the order.
- **Failing statements and an exhausted pool** stand for an outage. A lost connection and a failover are for IAM-04 and DB-07.
- **Finding 15** wasn't reproduced.
- **Mail**: verification of the address, new-device mail and the warning about incomplete logins are traced only.
- **Change of the email and emergency takeover** are fixtures without mail. The code sent to a new address, whether that
  address counts as verified, and the invitation of a contact by mail are traced only.
- **Key rotation**: `sso_trusted.spec.ts` rotates with a new password and logs in again on trusted devices, and DB-01's
  fixture checks the old tokens of that same rotation. Without a new password, and as an upgrade, it is traced only.
- **Recovery by an organization and emergency takeover**: `organization.smtp.spec.ts` and `emergency.spec.ts` run them in the
  web vault. What the old tokens are still good for is in the fixtures here, and that remember tokens are cleared
  along with the second factor is traced only.
- **The admin's removal of factors** is traced only. So is the **push relay**, except for what BUS-01 runs against a
  stand-in.
- **Clients** other than the web vault weren't run.
