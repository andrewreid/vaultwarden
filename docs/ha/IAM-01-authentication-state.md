# IAM-01 Authentication state and client behaviour

What each login, second factor, approval, refresh and logout reads and writes today, which of it a second process could
pick up, and what a client does with each answer. Work package
[IAM-01](https://github.com/andrewreid/vaultwarden/wiki/HA-Identity-and-Sessions#iam-01-map-authentication-state-and-client-behavior).
Nothing here changes the server. Where the behaviour looks wrong it is pinned and listed under [Findings](#findings).

| | |
|---|---|
| Server source | `8c567d959512e6bd6aa7a90a06a1bba93afd5e40`. `src/` is unchanged on `main` up to `b1088bf3`. Line numbers refer to it |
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
- `expected/identity.*.json` list steps. A refusal is recorded completely. Of a success only what the fixture is about.
- The expectations are the same on all four databases. Two fixtures need SQLite, as they make its statements fail.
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

## Password login

`POST /identity/connect/token`, `grant_type=password` (`identity.rs:404-520`), after a prelogin for the KDF settings.

| # | Step | Reads | Writes | Class and why | Restart / other process |
|---|---|---|---|---|---|
| 1 | Prelogin (`accounts.rs:2343`) | `users` by email. Unknown: settings picked by a hash keyed from the RSA key (`auth.rs:126`) | Rate limiter | Operational: per-IP budget | Yes / yes, with the same RSA key |
| 2 | Rate limit (`ratelimit.rs:52`) | `LIMITER_LOGIN`, by IP | The same, in memory | Operational | **Reset / separate budget** [F] |
| 3 | Find the account, check the password (`identity.rs:420`, `:459`) | `users` | None | | |
| 4 | Disabled, client version (`:470`, `:480`) | `users.enabled`, key version | None. The disabled check comes after the password [F] | | |
| 5 | Upgrade the server-side hash (`:484`, `user.rs:481`) | `users.password_iterations` | `users.password_hash`, `password_iterations`. Conditional on the old values | Authoritative: the credential itself | Yes / yes |
| 6 | Unverified email, only with `SIGNUPS_VERIFY` (`:487`) | `users.verified_at` | `users.last_verifying_at`, `login_verify_count` | Operational: limits resending. A failed save is only logged | Yes / yes |
| 7 | Find or create the device (`:500`, `:915`) | `devices` | New `devices` row, **before the second factor** | Authoritative: holds the refresh token | Yes / yes |
| 8 | [Second factor](#second-factors) (`:502`) | | | | |
| 9 | New-device mail (`:706-767`) | `devices.created_at` = `updated_at` | Mail | Operational. Blocks the login only with `REQUIRE_DEVICE_EMAIL` | |
| 10 | Save the device (`:731`) | | `devices`, **the whole row**: `updated_at`, `twofactor_remember` and all the rest | Authoritative, as it includes the refresh token and trust keys | Yes / yes, see [finding 2](#findings) |
| 11 | Issue the tokens (`auth.rs`, `AuthTokens::new`) | `users.security_stamp`, `devices.refresh_token` | None. Access tokens aren't stored | | Yes / yes, with the same RSA key [F] |
| 12 | Event, only with `ORG_EVENTS_ENABLED` (`events.rs:299`) | `users_organizations` | `event` | Audit. Errors are ignored. An unknown account leaves none | |

A password has no replay protection of its own. The personal API key (`identity.rs:794-884`) skips the second factor,
gets no refresh token, and **stays valid after all sessions are ended** [F]. It is `users.api_key`, authoritative. The
organization API key (`:886`) only reads, and its token lasts one hour [S].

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
| **TOTP** (`authenticator.rs:106`) | `twofactor.data` secret, authoritative. `twofactor.last_used`, authoritative: global replay state | Time step must be above `last_used`. **Read, compare, save: not atomic** | One step of drift either way | Yes / yes [F] |
| **Email** (`email.rs:148`, `:282`) | `twofactor.data`: address authoritative, `last_token`, `token_sent` and `attempts` transient, in one JSON value | Token cleared on success or after 3 wrong codes. **Read, compare, save: not atomic** | 600 s, `EMAIL_EXPIRATION_TIME` | Yes [F] / yes [S] |
| **WebAuthn** (`webauthn.rs:431-540`) | `twofactor` type 7 keys with counter, authoritative. Type 1004 challenge, transient | Challenge deleted before it is checked. **Find, then delete: not atomic.** One challenge per *account*: a second login replaces the first [F] | None on the server | Yes [F] / yes [S] |
| **Duo** (`duo_oidc.rs:375`, `:412`) | `twofactor_duo_ctx` state and nonce, transient. Keys authoritative | Context deleted after it is found. A failed delete is ignored (`:323`, `:336`). Duo redeems its code once | 300 s, purged by a job | Yes / yes [S] |
| **YubiKey OTP** (`yubikey.rs:223`) | `twofactor.data` key ids, authoritative. Nothing is written | Only the counter at Yubico, or the configured server | Decided there | Yes / yes [S] |
| **Recovery code** (`identity.rs:1020`) | Deletes all `twofactor` rows and every `devices.twofactor_remember`, then clears `users.totp_recover`. Authoritative, **in separate statements** | The code is cleared last. By then there is no factor left to ask for | None | Yes / yes |
| **Remember token** (`identity.rs:997`) | `devices.twofactor_remember`, authoritative: it stands in for a factor | Reusable by design. Must equal the stored one *and* name this device and account | 30 days, `TWO_FACTOR_REMEMBER_DAYS` | Yes / yes [F] |

- A wrong remember token **deletes the right one**, also when another account sends it from the same device [F].
- Ending all sessions, changing the password and the recovery code all forget remembered devices.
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

`sso.rs`, `sso_client.rs`, `identity.rs:202-402` and `:1355-1505`. Every step is in `sso_auth`, keyed by `state`.

| # | Step | Writes | Class | Protection | Restart / other process |
|---|---|---|---|---|---|
| 1 | `GET /connect/authorize` (`identity.rs:1471`) | `sso_auth`: state, nonce, the client's PKCE challenge, redirect, hash of a browser cookie | Transient | Only `S256`. Cookie `VW_SSO_BINDING`, 10 minutes | Yes [P] / yes [S] |
| 2 | `GET /connect/oidc-signin` (`:1369`). **A GET that writes** | `sso_auth.code_response` or the error | Transient | The cookie must match [P]. Nothing keeps it from being called again before step 4 | Yes [P] / yes [S] |
| 3 | `grant_type=authorization_code` (`sso.rs:248`) | `sso_auth.auth_response`: who it is, **with the provider's tokens in plain text** | Transient, secret | The provider redeems its code once and checks PKCE, the server checks the nonce. A second call, after the second factor, reuses this row and checks PKCE again | Yes / yes [S] |
| 4 | Link or create the account (`identity.rs:231-355`) | `users`, `devices`, later `sso_users` | Authoritative | `sso_users.identifier` | |
| 5 | Redeem (`sso.rs:326`) | Deletes `sso_auth`, then saves `sso_users` | Deleting: consumes transient state. Link: authoritative | Later calls find nothing [P]. **The number of deleted rows isn't checked**, so two at once can both pass. Not one transaction | Yes / yes [S] |
| | Abandoned flows | `sso_auth` rows | Transient | Ignored after 10 minutes, deleted daily | |

`GET /sso/prevalidate` signs a token for 2 minutes that nothing checks. Process-local state:

- `CLIENT_CACHE` (`sso_client.rs:30`): provider metadata and keys. Operational, off by default.
- `REFRESH_CACHE` (`sso_client.rs:36`): the provider's answer to a refresh token, for 30 seconds, **errors included**.
  Operational in intent, but it is what keeps simultaneous refreshes from using a rotating token twice. It is not shared.

## Trusted devices

[S], and the existing `sso_trusted.spec.ts` covers enrolment and login [P].

| Step | State | Class |
|---|---|---|
| Trust a device, `PUT /devices/<id>/keys` (`accounts.rs:2610`), only by the device itself | `devices.encrypted_user_key`, `encrypted_public_key`, `encrypted_private_key` | Authoritative: durable and global, until removed |
| Log in on it | The keys are returned with the SSO login. The device decrypts them with a key that never leaves it | |
| Untrust, or report lost trust (`accounts.rs:2484`, `:2509`) | Clears the three columns | Authoritative |
| Key rotation (`accounts.rs:1843`) | Rewrites the first two for each trusted device | Authoritative, together with the account's keys |

There is no expiry or replay protection, as the keys are useless without the device. They share a row with the refresh
token, so deleting the device, and every way of ending all sessions does, also ends its trust.

## Login with device

| # | Step | State | Class | Protection | Restart / other process |
|---|---|---|---|---|---|
| 1 | Ask, `POST /auth-requests` (`accounts.rs:2656`) | New `auth_requests` row, `UserRequestedDeviceApproval` event | Transient. Audit | The device must be known, with the same type | Yes / yes |
| 2 | Wait on the anonymous hub (`notifications.rs:173`) | `WS_ANONYMOUS_SUBSCRIPTIONS`, in memory | Operational: only a hint | The id of the request is the only credential. 25 connections per IP | **Lost / not notified** [F] |
| 3 | Approve, `PUT /auth-requests/<id>` (`:2720`) | `approved`, `enc_key`, `response_date`, `response_device_id`, as a whole row. Denying deletes the row | Transient, but **grants access**, so replay-sensitive | Refused once answered [F]. **Read, check, save: not atomic** | Yes / yes [F] |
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

- **Nothing rotates.** The new refresh token is another signature around the same `devices.refresh_token`. The old one
  works until it expires, also after another login on that device [F]. There is no reuse detection to make portable.
- `users.enabled`, the security stamp and the client id aren't checked. Revocation works because it deletes the devices or
  replaces their tokens.
- A refresh on another process works [F]. For SSO, two at once on two processes both reach the provider [S].

| Refresh with | Answer |
|---|---|
| A current or an earlier token of the session | 200 [F] |
| A malformed, expired, or wrongly signed token, or an access token | 400 `{"error":"invalid_grant"}` [F] |
| No token at all | 400 `refresh_token cannot be blank`, without `invalid_grant` [F] |
| A token from before the sessions were ended, the password was changed, or the account was disabled, deleted or deauthorized | 400 `{"error":"invalid_grant"}` [F] |
| A valid token, when a device or account can't be read, or the device can't be saved | 400 `{"error":"invalid_grant"}` [F] |
| A valid SSO token, when the provider is down | 503 [P] |
| A valid SSO token, when the provider ended the session | 400 `{"error":"invalid_grant"}` [P], up to 30 s late for a token that was just used [P] |

## Logout and revocation

**There is no server-side logout.** Clients forget their tokens, and the server has no route to end one device: both
`POST /devices/<id>/deactivate` and `DELETE /devices/<id>` are 404, and `clear-token` only concerns push. The tokens of a
device that logged out keep working until they expire [F].

| Action | Writes, in order | Other devices: API | Other devices: refresh | Logout message |
|---|---|---|---|---|
| End all sessions (`accounts.rs:1986`) | Refresh tokens, `users`, message, delete `devices` | 401 [F] | `invalid_grant` [F] | Yes [F] |
| Change the password (`:1039`) | Refresh tokens, `users`, message | 401, except four routes for 2 minutes [F] | `invalid_grant`, **also on the acting device** [F] | All but the acting device |
| Change the KDF (`:1199`) | `users` | 200 [F] | 200 [F] | With a reason, for which the web clients stay logged in |
| Key rotation (`:1880`) | Refresh tokens, `users`, message. The old stamp is accepted for 2 hours, unless the password changes too | 200 for 2 hours [S] | `invalid_grant` [S] | All but the acting device. An upgrade to v2 keys keeps the sessions, and says so in the message |
| Change the email (`:2076`) | Refresh tokens, `users`, message | 401 [S] | `invalid_grant` [S] | Yes [S] |
| Admin: deauthorize (`admin.rs:503`) | **Message first**, delete `devices`, refresh tokens, `users` | 401 [F] | `invalid_grant` [F] | Yes [F] |
| Admin: disable (`:524`) | Refresh tokens, `users`, message, delete `devices` | 401 [F] | `invalid_grant`, also once enabled again [F] | Yes |
| Delete the account (`accounts.rs:2237`) | Everything, then message | 401 [F] | `invalid_grant` [F] | Yes [F] |
| Recovery by an organization admin (`organizations.rs:3808`) | Refresh tokens, `users`, message | 401 [S] | `invalid_grant` [S] | Yes [S] |
| Emergency takeover (`emergency_access.rs:747`) | Password, stamp, refresh tokens, factors, memberships | 401 [S] | `invalid_grant` [S] | **None** [S] |

All of these writes are authoritative. None of them is one transaction. The message is operational.

**Connections outlive all of it.** The hub checks the signature and expiry when a client connects
(`notifications.rs:137`), and never again. A device that was logged out still receives messages on its open connection, and
can open a new one until its access token expires, also after the account is deleted [F]. A logout on one process isn't
sent to connections on another [F].

## Tokens

All are RS256, signed with the one `rsa_key.pem`, with 30 seconds of leeway (`auth.rs:132`). `iss` is the origin of
`DOMAIN` and a suffix, which keeps the types apart. Access and refresh tokens share one, and differ in their claims.

| Token | `iss` suffix | Carries | Lifetime | Checked against |
|---|---|---|---|---|
| Access | `login` | account, device, `sstamp`, name, email, premium, `client_id`, scope, `amr` | 2 h. SSO: as the provider's | API: signature, `devices`, `users`, stamp (`auth.rs:674-735`). Not `enabled`. **Hub: signature only** |
| Refresh | `login` | login method, `devices.refresh_token`. SSO: also the provider's refresh or access token, readable by the client | 30 days, mobile 90. SSO: as the provider's | `devices`, `users`, and the provider |
| Organization API key | `api.organization` | organization, key id, scope | 1 h | `organization_api_key` |
| Remember device | `2faremember` | device, account | 30 days | Equal to `devices.twofactor_remember` |
| Second factor setup | `api.2fa` | account, factor, its data, whether enabled | 5 min | Account and current factor. Can be used again meanwhile |
| Email code after SSO | `api.2fa` | account, email | 5 min | Account and email |
| Passkey challenge | `webauthn` | purpose, account, issue time, challenge | 17 min, registration 7 | `last_challenge_issued_at`, except for registration |
| SSO prevalidation | `sso` | | 2 min | Nothing |
| Registration | `register_verify` | email, name, verified | 30 min | Signature and email |
| Email verification, account deletion | `verifyemail`, `delete` | account | 120 h | Signature and account |
| Organization and emergency invitation | `invite`, `emergencyaccessinvite` | email, membership or grant | 120 h | Signature and the pending row |
| Admin | `admin` | | 20 min | **Signature only** |
| Send access, file download | `send`, `file_download` | Send or cipher, and file | 2 min, 1 min | **Signature only** |

Every process needs the same key and `DOMAIN`. With another key, all of these are refused, which for a refresh means
`invalid_grant` and a logout.

## Outages that look like something else

This extends the list in [FND-01](FND-01-failure-contracts.md). The cause is the same nearly everywhere: a model turns any
SQL error into "not found" with `.ok()`, and `error.rs` answers 400 for any error without a code. Only a connection
that can't be taken from the pool gives 503 (`db/mod.rs:550`), and in the request guard even that becomes 401.

### Reported as a rejection

| Where | What fails | What the client gets |
|---|---|---|
| `auth.rs:705` | Pool, in the request guard | 401 |
| `auth.rs:709`, `:713` | `devices` or `users` lookup | 401 [F] |
| `auth.rs:1571`, `:1576`, `:1578`, by `identity.rs:163` | Lookup or **save** during a refresh | `invalid_grant` [F] |
| `identity.rs:186` | The second save of a refresh | 400 `Error saving device`. The provider may already have rotated its token |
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
| `identity.rs:231`, `:233` | `sso_users` lookups | When both fail, an existing account looks like a new one. On SQLite and PostgreSQL saving it fails on the unique email. **On MySQL and MariaDB the upsert (`user.rs:460`) matches the email as well, and overwrites that account** unless a foreign key stops it [S] |
| `identity.rs:923` | `devices` lookup in a login | The upsert **replaces** the device's row: new refresh token, no trust keys |
| `two_factor/mod.rs:117` | Saving a new recovery code | The factor is enabled without one |
| `duo_oidc.rs:323`, `:336` | Deleting the Duo context | It can be presented again until it expires |
| `events.rs:299-338` | Saving an event | It is missing |

### Kept apart already

The provider during a refresh, and its discovery: 503 [P]. `twofactor` can't be read: 500 [F]. The pool outside the guard,
such as in `/connect/token`: 503 [S].

## What clients do with it

### Web vault, executed

`auth_state.spec.ts`, web vault `v2026.11.5`. Unlocking checks the master password locally, then refreshes and syncs.
**Locking loads the page again**, and the items are only in memory. The locked page refreshes and syncs to get them back.
"Locked" below is after that sync.

| State | Answer | What the web vault does |
|---|---|---|
| Locked, then unlocked offline | Connection refused, by the browser and with the server stopped | **Opens, with the items it had**. The refresh is tried once. Continues when the server is back |
| The same | 503 on everything | The same |
| Locked, and so loaded again, during the outage | 503 on everything | Asks for the master password and accepts it, then **shows no items and stays on "Loading"**. The session is kept, and the items are back after a reload once the server is |
| The same | `invalid_grant` on refresh | **Logs out after that one answer.** The items are gone, also after a reload |
| The same | 401 from the API, twice | Repeats the request once **with the same token, without a refresh**, then **logs out** |
| The same | 401 from the API, once | Stays logged in |
| Access token expired while it was locked | Refresh 200 | Refreshes before it uses the API. The expired token is never sent |
| Logged in, connected to the hub | Logout message | Logs out at once |
| Reloaded, server running | | Asks for the master password, not for a login |
| Locked, reloaded or opened, server stopped | | **Doesn't load.** The page comes from the server, and nothing is kept for offline use |
| Signed out | Server stopped | As above: there is nothing to open and no way to log in |

So an open tab survives an outage, but only until it is reloaded or locks itself, and only if the outage isn't reported as
401 or `invalid_grant`. The fixtures show that a failing database is, today. Nobody loses the session to a 503, but a web
vault can't be relied on to read anything during an outage.

The 503, 401 and `invalid_grant` answers were made up in the browser, with the bodies that the server sends. Stopping the
server and the admin's deauthorization were real. The session with an expired token used the clock of the browser.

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

All of them renew an access token that has less than five minutes left. A client that is used will refresh at least every
two hours, so an outage of the refresh reaches every active client within that time.

**What a server must not send for an outage:** 401 or 403 to an authenticated call or a refresh, and 400 `invalid_grant` to a
refresh. 503 is safe in every client that was read, and was tested in the web vault.

## Findings

None of these is fixed here. Each is pinned where it says so.

1. **A database error logs clients out and erases their cache.** A failing lookup, or a refresh that can't be *saved*, as on
   a read-only standby, gives `invalid_grant` or 401 [F]. For **IAM-04**, and for AVL-01: refresh needs writes today.
2. **A refresh can undo a revocation.** It reads the device and then writes the whole row, inserting it if it is gone. When
   the sessions are ended in between, the device is back and gets a token with the new security stamp [F, SQLite, with the
   other side played by the test]. The window is short, but the save repeats for up to 5 seconds, and more processes
   make it more likely. Logins write the same way. For **IAM-05**.
3. **A logout is only local**, and the hub never checks a connection again [F]. For **IAM-05**: whether sockets must close.
4. **Messages stop at the process.** An approval or a logout reaches no connection on another process [F]. Approvals still
   complete by polling. A logout then only shows at the next API call or refresh. For **BUS** and **IAM-05**.
5. **Consumption isn't atomic** for TOTP, email codes, WebAuthn as a second factor, protected actions, SSO redemption and
   approving a request [S]. Passkeys and using an approval are, and show how. For **IAM-03**.
6. **One WebAuthn challenge per account** [F]: two logins at the same time break each other. For **IAM-03**.
7. **An outage of `users` in prelogin is answered with made-up KDF settings** [F]. For **IAM-04**.
8. **The refresh cache for SSO is per process** and also hides the end of a session at the provider for up to 30 seconds
   [P]. With rotating tokens, two processes can trigger the provider's reuse detection [S]. For **IAM-05**.
9. **The two-step login policy isn't enforced when its query fails** [S]. For **IAM-04**: no factor or policy may be skipped.
10. **The acting device is logged out by its own password change** at its next refresh, although it is left out of the
    message [F].
11. **Rate limits multiply** by the number of processes and reset on restart [F]. For **IAM-05** or NET.
12. **A device row is created before the second factor** [S], so a password alone is enough to add one. It also makes the
    device known, which is what asking for an approval requires.
13. **The provider's tokens** are in plain text in `sso_auth`, and readable in the client's refresh token [P]. For **IAM-03**,
    when the state moves.
14. **The personal API key survives** ending all sessions [F]. Rotating it is a separate action.
15. **An SSO login during failing lookups could overwrite an account** on MySQL and MariaDB [S]: see the `sso_users` row
    above. It takes two failed reads and then a write that works. For **IAM-04** and DB-06.

### For the packages that follow

- **IAM-02**: five ways in end in the same `authenticated_response`. What differs is the proof: password, approval, passkey,
  provider, API key. `AuthMethod` and `amr` are the only record of it. Passkeys skip the second factor, API keys too.
- **IAM-03**: everything a login needs between its steps is already in SQL or in a signed token. No flow needs the process
  that started it, except for the hub [F for approval, passkey, TOTP and remember, P for SSO over a restart].
- **IAM-04**: the two lists above are the work list. `database-failures.json` will change with it, and only it should.
- **IAM-05**: what has to be shared is the RSA key, `DOMAIN` and the configuration. Findings 2, 3, 4, 8 and 11 are open.
- **AVL-01**: every way to log in and every refresh **writes**. Without writes, an access token still reads for up to two hours
  [F]. Only 503 keeps clients logged in. The web vault has no offline copy: after a lock or a reload it needs a server that
  can answer a refresh and a sync, and a refresh writes.

## Strength

Each mutation was built into the server and run against all of `identity.test.mjs` on SQLite. Without a mutation that
binary passes.

| Mutation | Fixtures that fail |
|---|---|
| A refresh replaces the refresh token | refresh tokens, failing database |
| The stamp isn't checked | changing the password, expired tokens |
| Ending sessions keeps the devices and their tokens | ending all sessions, changing the password, deleting the account, admin, disabled, TOTP, two processes |
| A remember token of another account on the same device is accepted | TOTP codes and remembered devices |
| A refused refresh isn't `invalid_grant` | refresh, expired tokens, failing database, two processes, and each way of ending sessions |
| A failed save or account lookup in a refresh gives 503 | failing database |
| An approval can be used twice | login with device |
| A TOTP code can be used twice | TOTP, two processes |
| An email code can be used twice | codes by email |
| A passkey answer can be used twice | passkey |

## Not covered

- **Duo and YubiKey** are only traced. Both need their service, or a stand-in for it.
- **SSO** was run with SQLite only, and not on two processes. Trust keys aren't in the new tests.
- **Concurrent** use of one code isn't a fixture: the outcome depends on timing. Finding 2 is, as SQLite can hold the write.
- **Failing statements** stand for an outage. A lost connection, a pool that runs dry and a failover are for IAM-04 and DB-07.
- **Mail**: verification of the address, new-device mail and the warning about incomplete logins are traced only.
- **Key rotation, emergency takeover** and the admin's removal of factors are traced only.
- **Clients** other than the web vault weren't run.
