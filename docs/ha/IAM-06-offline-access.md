# IAM-06 · Offline access on existing devices

An offline vault is a client-side view of data that the device previously synced and can still decrypt. An isolated server must stop serving ordinary sync when it loses authority. A 503 preserves the client's chance to recover. It cannot provide a cache, update a local policy or deliver a revocation to a disconnected device. See [the operation matrix](AVL-01-operation-matrix.md), [the service objectives](FND-02-service-objectives.md) and [the HA architecture][architecture].

## Running the qualification

```sh
tools/fault-environment/run.sh iam06
```

Node 24, npm, curl, unzip, tar, OpenSSL and shasum are required. The runner has checked-in archive hashes for macOS arm64 and Linux x86_64. It uses the [Playwright lockfile](../../playwright/package-lock.json) and checks the versions of the downloaded CLI and browser. On macOS it uses Apple `container` through FND-04. On a Linux host the same runner uses the FND-04 Docker path. Set `VW_BASELINE_BIN` to reuse a PostgreSQL-capable build and `VW_FAULT_EVIDENCE_DIR` to retain the redacted timeline. A macOS host build may need `PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib`. The runner defaults to the current worktree binary and sets `CARGO_PROFILE_DEV_DEBUG=0`.

The opt-in suite needs about 175–220 MB of client archives, a browser with its host dependencies, PostgreSQL and the server build. It is outside CI. The Linux runner has pinned assets, with timed execution qualified on the macOS host below. The existing [Playwright auth-state suite](../../playwright/tests/auth_state.spec.ts) exercises a standalone server and browser-injected status codes. This suite uses the same Playwright release with the two real processes from [FND-04](FND-04-fault-environment.md).

The qualification baseline is Vaultwarden `ea8c9a9ba7cd810c1c243d961847a135ebcd31dd` with the IAM-04 fixes, PostgreSQL 18.7, Node 24.15.0, Apple container and macOS 27.3 (26C62) arm64. Clients are the official [Bitwarden CLI 2026.11.0][bw-release] and the [Vaultwarden web vault 2026.11.5 tar release][web-release] in Chromium Headless Shell 159.0.8154.6, driven by Playwright 1.65.1. The web tar release and Chromium archives are checksum-pinned in the runner. Browser and device storage are disposable. The native password profiles use the server defaults except for fixture settings for localhost HTTPS, enrollment, browser onboarding and mail/push isolation. WebSocket upgrades are disabled in this test ingress, so recovery is explicit and push delivery is outside this proof.

The proxy exposes one HTTPS origin, forwards to exactly one replica and records the replica and result for each relevant request. A real client creates an encrypted item, another client changes its name, and both must display the new name before routing changes. They cross A→B and B→A with the same origin and shared signing material. PostgreSQL is stopped while the client is routed to the destination, then recovered. The destination must serve a real successful sync before the trial passes. This lab has one PostgreSQL authority on one host. The replay control supplies a deliberately old sync body and measures what clients do if an isolated process were allowed to serve such a response. The lab supplies no evidence of a safe WAL promotion, split-brain fencing, independent failure domains or time to converge under the release workload.

## Lifecycle matrix

**O** means observed in the tests named below. **C** means cited client source or published documentation, with the applicable version named in the row. **?** means undetermined, including its UI and cache effect. The outcome keys describe the client action, user-visible state and readability. Each event column counts once per row. Local unlock means after an earlier successful sign-in and sync. Token expiry is distinct from the inactivity timer.

The lifecycle matrix has 24 observed, 78 cited and 10 undetermined cells. The response matrix has 14 observed, 37 cited and 3 undetermined cells. The two O5/C5 cells count as observed because the terminal response was exercised by invalidation. Their wall-clock expiry detail remains source-derived.

| Client and policy | Offline unlock | Restart offline | Access expires offline | Refresh expired or invalidated | Stamp changed while offline | Admin deauthorizes while offline | Device removed while offline | Reconnect after ordinary outage |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CLI 2026.11.0 · native, `bw lock`, master password | O1 | O1 | O4 | O5, C5 | O6 | O6 | O7 | O3 |
| Web 2026.11.5 · native, Lock, master password | O2 | O2 | O4 | O5, C5 | O6 | O6 | O7 | O3 |
| CLI 2026.11.0 · native, explicit `bw logout` | O8 | O8 | C4 | C4 | C4 | C4 | C4 | C4 |
| Web 2026.11.5 · native, explicit Log out | O8 | O8 | C4 | C4 | C4 | C4 | C4 | C4 |
| CLI 2026.11.0 · native cached session, server switches to `SSO_ONLY` | C1 | C1 | ? | O10 | ? | ? | ? | O10 |
| Web 2026.11.5 · native cached session, server switches to `SSO_ONLY` | ? | ? | ? | O10 | ? | ? | ? | O10 |
| Desktop 2026.11.0 · native, Lock, password/PIN/biometrics | C1 | C2 | C3 | C5 | C6 | C6 | C7 | C8 |
| Browser extension 2026.11.0 · native, Lock, password/PIN/biometrics | C1 | C2 | C3 | C5 | C6 | C6 | C7 | C8 |
| Android 2026.11.1 · native, Lock, password/PIN/biometrics | C1 | C2 | C3 | C5 | C6 | C6 | C7 | C8 |
| iOS 2026.11.0 · native, Lock, password/PIN/biometrics | C1 | C2 | C3 | C5 | C6 | C6 | C7 | C8 |
| Desktop 2026.11.0 · native, timeout Log out | C4 | C4 | C4 | C4 | C4 | C4 | C4 | C4 |
| Browser extension 2026.11.0 · native, timeout Log out | C4 | C4 | C4 | C4 | C4 | C4 | C4 | C4 |
| Android 2026.11.1 · native, timeout Log out | C4 | C4 | C4 | C4 | C4 | C4 | C4 | C4 |
| iOS 2026.11.0 · native, timeout Log out | C4 | C4 | C4 | C4 | C4 | C4 | C4 | C4 |

### Observed outcomes

| Key | Client action, what the user sees and what can be read | Test |
| --- | --- | --- |
| O1 | A new `bw` process reports `locked`. `bw unlock` with the correct master password produces a session, and another process can decrypt the newest item through that session. Network refusal on sync is reported to the caller. | `unreachable origin: CLI restart and web in-memory unlock versus reload` |
| O2 | The already open unlocked tab retains its newest item through refusal. A hard reload fails to load the web app. In a locked tab that did not obtain a fresh copy of item data, master-password unlock can reach the vault UI but there is no item to read. The login prompt does not replace the session. | `unreachable origin: CLI restart and web in-memory unlock versus reload`. See the [standalone auth-state tests](../../playwright/tests/auth_state.spec.ts) for an additional case where the locked page had already synced. |
| O3 | A failed refresh in `bw sync --force` exits unsuccessfully. The existing CLI shell session still reads the newer item. The open web vault keeps showing that item through a failing revision check. Explicit sync and web reload/unlock after recovery show the same newer name. Both directions reach the intended process. | `handoff A to B: authority outage and recovery preserve the newer view` and its B→A counterpart |
| O4 | The web revision check attempts renewal after the browser clock passes expiry. A CLI with its local access token marked expired likewise attempts renewal on `bw sync --force`, which can renew even with a fresh token. The failed refresh leaves the terminal's session and the already open tab usable for the newer cached item. The server clock and refresh credential are genuine. | `access expiry, failed refresh and timeout preserve existing sessions` |
| O5 | Authoritative `400 invalid_grant` during refresh leads to `unauthenticated` in CLI or the login prompt in web. The item is no longer readable. Invalidation is driven by revocation. Wall-clock refresh expiry is C5. | `offline revocation: … then authoritative reconnect` |
| O6 | The disconnected client keeps reading its item after the stamp-reset or admin command succeeds on B. Upon an authoritative refresh both clients are asked to log in again and lose access to that cache. | `offline revocation: security stamp then authoritative reconnect` and `offline revocation: admin deauthorize then authoritative reconnect` |
| O7 | Vaultwarden rejects both tested single-device removal routes with 404. Deleting the corresponding device rows by a lab SQL fixture leaves the disconnected item readable and causes refresh rejection and sign-out at B. This fixture models missing device records. | `offline revocation: device removal then authoritative reconnect` |
| O8 | After explicit local logout there is no readable item. CLI unlock and read fail in new processes. Web shows the login form while it is loaded, and a new offline web page fails to load. | `local logout discards access even before the network returns` |
| O9 | A signed-out profile needs a successful login after recovery. The login succeeds and a full sync restores the item. | `login failures leave signed-out clients without a cache` |
| O10 | Enabling global `SSO_ENABLED=true` and `SSO_ONLY=true` behind the disconnected clients leaves their cached item readable. The server still accepts the previously issued access token on sync. Native refresh is rejected and both clients return to sign-in with no readable cache. The fixture supplies no successful IdP exchange. | `server SSO-only cutover: cached native session survives offline, then refresh demands login` |

### Cited outcomes for manual cohorts

| Key | Expected behavior and limits |
| --- | --- |
| C1 | With Lock and a local unlock method already configured, a password, PIN or supported OS biometric prompt can restore read-only access to the existing encrypted cache. For the CLI the local prompt is `bw unlock`, with a master password. The SSO-only CLI restart variant was not run. [Bitwarden offline use][offline], [lock versus login][lock-login], [CLI session][cli-docs]. |
| C2 | Expect the app to prompt according to its restart and timeout settings. An in-memory PIN key can require a master password after restart. A persisted PIN key is expected to permit local unlock where the platform supports it. If the restart setting logs out, C4 applies. Exact OS wake, cold restart, biometric denial and fallback UI are undetermined. [Timeout options][timeout], [PIN restart behavior][pin], [biometric prerequisites][biometrics]. |
| C3 | An expired access token affects authenticated network calls. A transient refresh failure does not select the auth-rejection branch. The previously unlocked cache is expected to remain readable. Exact presentation differs by screen and OS. [NET-01 client request paths](NET-01-client-proxy-requirements.md#client-timing-evidence), [offline use][offline]. |
| C4 | After explicit logout or timeout action Log out, the sign-in screen or signed-out terminal state replaces the vault, the local vault is cleared, and login with required factors is needed to regain readable items. There is no signed-in cache for a later token expiry or remote logout to change. Actual inactivity timers for these cohorts were not run. [Timeout actions][timeout], [CLI logout][cli-docs]. |
| C5 | When a required refresh reaches the authority with an expired or rejected refresh credential, Vaultwarden returns `invalid_grant` and the pinned client takes its sign-out path. The next readable vault requires reauthentication and sync. An offline client has received no such answer yet. [IAM-01 lifetimes and client handling](IAM-01-authentication-state.md#refresh), [NET-01 client request paths](NET-01-client-proxy-requirements.md#client-timing-evidence), [lock versus login][lock-login]. |
| C6 | The offline device can retain readable cached data. On reconnect a genuine authenticated rejection, terminal refresh error, a changed stamp in sync, or an applicable logout notification can end the session. Desktop and extension log out after a final authenticated 401. Android and iOS try refresh and replay, and a second API 401 alone may remain an error. After terminal logout the user needs to sign in and sync. [IAM-01 revocation](IAM-01-authentication-state.md#logout-and-revocation), [NET-01 client request paths](NET-01-client-proxy-requirements.md#client-timing-evidence). |
| C7 | Vaultwarden exposes no working single-device revocation route among the two tested routes. Clearing a push token or withdrawing device trust is a different action and does not revoke an existing access token. If the underlying row disappears, the next refresh can take C5. No operator-visible device-removal flow was observed for these clients. [IAM-01 revocation](IAM-01-authentication-state.md#logout-and-revocation). |
| C8 | A successful authoritative sync updates the view. Desktop and extension use SignalR plus client triggers. Android and iOS use push and lifecycle/manual sync triggers. The user can continue to see the old cache until a sync succeeds. Recovery UI and timing under a partition are undetermined. [NET-01 reconnect behavior](NET-01-client-proxy-requirements.md#client-timing-evidence), [Bitwarden sync controls][sync]. |

## Responses by operation

Columns are ordered 503, TCP refusal, timeout for each operation. A timeout marked observed below is Chromium's injected `ERR_TIMED_OUT`. It supplies no measurement of operating system or application timeout under packet loss. In the signed-out test, the CLI's 503 was at prelogin. Chromium saw 503 at the password grant after the form loaded, and refusal and timeout at password prelogin on retries. Cases with no completed response cannot validate a server status.

| Client and policy | Sync 503 | Sync refused | Sync timeout | Refresh 503 | Refresh refused | Refresh timeout | Login 503 | Login refused | Login timeout |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CLI 2026.11.0 · native password | O11 | C9 | ? | O3 | O1 | ? | O9 | O9 | ? |
| Web 2026.11.5 · native password | O11 | O2 | O12 | O4 | O2 | O12 | O9 | O9 | O9 |
| Desktop 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| Extension 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| Android 2026.11.1 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| iOS 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |

- **O9, login.** `login failures leave signed-out clients without a cache` sees a failed CLI command, or a password form available to retry in web. There is no readable cache until an online login and sync succeed.
- **O11, sync.** `negative controls: stale HTTP 200 rolls back and false sync 401 logs out` also substitutes a 503 for full sync after successful refresh. The CLI command fails and the same shell session still reads the item. The web tab continues showing the item. The handoff tests independently get a real IAM-04 503 on CLI refresh and the web revision check.
- **O12, timeout.** `access expiry, failed refresh and timeout preserve existing sessions` injects browser timeout completions into separate refresh and full-sync attempts. The open web tab stays signed in and shows the item.
- **C9, sync/refresh transport error.** The [NET-01 request paths](NET-01-client-proxy-requirements.md#client-timing-evidence) distinguish transport and 5xx errors from logout. An open unlocked cache is expected to remain readable. A sync can fail silently or offer retry depending on client and entry point. The exact UI and elapsed timeout are undetermined. For CLI with a healthy refresh and unreachable full sync, the source predicts a command error and a readable cache.
- **C10, signed-out login.** Login requires the server and download of encrypted data. These failures cannot establish a session or yield a local vault. Expect the sign-in flow to remain incomplete. Exact error copy, retries and timeout length are undetermined. [Login versus unlock][lock-login], [IAM-04 login contract](IAM-04-outages-and-rejection.md#before-and-after).

## Server and device policy

| Setting | Qualification and limits |
| --- | --- |
| Vaultwarden organization policy 9, maximum timeout, and policy 4, require SSO | The API rejects both. `organization policy publication: no maximum timeout or require SSO; PIN removal is delivered` checks the responses on A and their absence from the member sync on B. Bitwarden's [enterprise timeout and require-SSO documentation][policies] does not describe features supplied by this server. |
| Vaultwarden organization policy 14, Remove Unlock with PIN | The same test proves an enabled policy set on A reaches a regular member's sync on B. [Bitwarden policy documentation][policies] covers web, extension and desktop, with mobile enforcement planned. Existing users with PIN enabled can retain it until next login or until they turn it off. Client enforcement timing and the PIN-to-password or biometric fallback are manual. A disconnected device cannot receive a new policy or prove its policy is current. |
| Web 2026.11.5 local timer, Lock versus Log out | The suite uses the explicit UI actions and distinguishes a locked profile from sign-out. An unattended timer under suspension, background throttling and OS sleep is undetermined. The documented Log out action requires reauthentication and repopulation of the cache. [Timeout actions][timeout]. |
| CLI 2026.11.0 | The suite uses `bw lock`, `bw unlock`, the shell session and `bw logout`. The documentation describes termination and protection of that session key. No inactivity timer or PIN setting is exercised. [CLI documentation][cli-docs]. |
| Native password or passkey sign-in with `SSO_ONLY` | The server blocks new native password/WebAuthn grants and rejects renewal of an existing native grant. See `src/api/identity.rs` and `src/auth.rs`. O10 covers the password cutover, with a current native access token still accepted before expiry. Provider-backed session refresh, SSO auth-only mode, trusted device unlock and IdP expiry need the separate [IAM-01 session profiles](IAM-01-authentication-state.md#refresh). |

## Signed-out, web-only and remote access

- **Signed out.** New login requires reachable Bitwarden identity and sync endpoints, and any active second factor or IdP. A cached login form is just the form. New credentials, an item that was never synced, uncached attachments, new Sends, edits and imports remain unavailable offline. [Offline use][offline], [login versus unlock][lock-login].
- **Web only.** A loaded, synced tab can retain decrypted access. Closing or reloading while unreachable loses the in-memory vault. When the page assets are served but identity or sync is unavailable, a retained session can still show a lock prompt or an empty vault after unlock. The standalone tests also show unlock with items when the already loaded locked page had previously synced. Treat a usable open tab and a newly loaded tab as separate cases.
- **Log in with device and admin approval.** The requester needs the server to create the request, obtain the approval and redeem it. The approving device or administrator also needs the service to record the decision. Pending requests and trusted encryption keys do not create an offline session on the requester. IAM-01 records five-minute device-grant expiry. NET-01 records the requesting IP and device-type checks, which can matter across a site move. [Log in with device][device], [trusted device enrollment][trusted], [IAM-01 approval state](IAM-01-authentication-state.md#login-with-device).
- **SSO with trusted devices.** Trust supplies a way to decrypt through the configured SSO flow. It does not replace the IdP exchange, the authority serving device keys, or an approval on a new device. Bitwarden documents that trusted-device login and unlock require connectivity and that, without a configured local PIN or biometrics, timeout logs the user out. Qualify a preconfigured local unlock separately by platform because the model and fallback depend on the client. [Bitwarden trusted devices][trusted], [timeout behavior][timeout], [Vaultwarden device state](IAM-01-authentication-state.md#trusted-devices).
- **Passkey.** A passkey login still needs a server challenge and token issuance. With a supported PRF-capable authenticator it can also supply decryption material. The presence of that authenticator does not create an offline server session. An existing account's local passkey-based unlock is a distinct flow in supported client builds. Its offline behavior with a given browser and authenticator was not determined. [Bitwarden passkeys][passkeys], [Vaultwarden challenge state](IAM-01-authentication-state.md#passkey-login).

## Failure controls

| Claim | What must make the check fail |
| --- | --- |
| Outage keeps the current cache and session | The suite substitutes 401 for full-sync 503 and requires two 401s per client, then the CLI's `unauthenticated` state and the browser's login prompt. Either is incompatible with the ordinary retention assertion. |
| The cached revision never goes backwards on a safe handoff | The suite replays its own real, older encrypted 200 sync response while routing to B. Both clients show the old name and both newer-view assertions fail. Removing the stub and returning to authoritative sync restores the newer name. |
| Unlock versus logout, cold reload, refresh and login | A fresh CLI process without an unlock key starts locked and a logged-out profile cannot unlock at all. A browser reload under TCP refusal fails. The same browser can sign in or unlock again when the endpoint returns. CLI exit status, the presence of the password form and the decrypted fixture name distinguish these outcomes. |
| Expiry and response class | The locally expired client must attempt refresh and receive a 503 in the real database outage. With rejection after real revocation or SSO-only cutover, retention becomes a failure. A browser timeout is witnessed as `ERR_TIMED_OUT`; an unanswered request or any other browser failure misses that check. |
| Policy, routing and authoritative state | A policy write that starts succeeding for type 4 or 9, or fails to propagate type 14 to B's sync, fails the policy assertions. A missing target request, successful outage response, lost Retry-After, stale item, missing terminal rejection or wrong replica fails the relevant direction or revocation test. |

## Manual qualification

Use synthetic accounts, a synthetic edited item, disposable profiles, and a separate operator session. Record the exact client build, OS/browser, factors, timeout duration/action, local key persistence options, Vaultwarden build, server settings, and organization membership. Use the common origin and capture only route, status, timing and fixture revision. Keep bearer and refresh credentials, approval codes and item contents out of traces.

1. For desktop 2026.11.0, extension 2026.11.0, Android 2026.11.1 and iOS 2026.11.0, sign in and sync revision 1 to both sites. Change the marker to revision 2 on A, prove the device displays it, then switch the client path to B alone. Repeat B→A. In each direction inject 503 with Retry-After, TCP refusal and a packet blackhole separately. Try actual sync and renewal, then try login in a separate signed-out profile. Record whether the request returns, what the UI shows and which revision remains readable.
2. While disconnected test password unlock, then restart the full app, browser worker or phone before unlocking again. Repeat with PIN after restart both with and without a required master password, and with OS biometrics where supported. Compare automatic Lock and Log out after the chosen timeout. For a non-admin organization member test Remove Unlock with PIN after a connected policy sync, again after sign-in, and when the policy changes while the device is offline.
3. Use a disposable profile and let its access token expire. Test a refresh token that has actually expired separately from one invalidated by a server-side action. For each of security-stamp reset, admin deauthorize and device trust removal, issue the action while the target cannot connect, try cached read and unlock, then restore the target to the current authority and trigger sync. Check trust removal and deauthorization separately. Where needed, use a disposable lab row deletion to reproduce the missing-device case without touching a real account.
4. Try login with device, administrator approval, SSO with a previously trusted device and a fresh device, and passkey login and local unlock where offered. Cut the requester, approver, Vaultwarden and IdP paths separately. Test expired approvals, routing changes and restoration. Record each fallback prompt and whether there was any previously readable cache. Repeat with the expected exact web/browser or native client build.

These are manual runs. The four native GUI cohorts require their platform application, key-store/biometric and lifecycle controls. Approval, trusted-device and passkey flows also require provisioned actors and authenticators. The lab has not run those combinations.

| Client, exact build, OS/browser | Server setting and timeout/unlock policy | Event and route/fault | What client did and what user saw | Last readable revision offline / on reconnect | Result and evidence |
| --- | --- | --- | --- | --- | --- |
| | | | | | |
| | | | | | |
| | | | | | |
| | | | | | |

## Hand-offs

| Package | Evidence to carry forward |
| --- | --- |
| LAB-06 | In the three-site lab, retain revision 2 on the device through asymmetric loss and a real former-writer partition in both directions. Assert the isolated replica exposes no older successful sync. Show safe rejoin before routing the survivor or rejoining site to clients. |
| ISO-01 | Set data, identity and policy exposure limits separately. An offline client can still read after an unseen revocation. A distinct historical viewer must avoid the regular sync path and must preserve the newer device cache. |
| REL-01 | Repeat the bidirectional test on separate hosts and complete the manual cohort, timeout and network matrix with exact deployed versions. Capture both recovery to an authoritative response and presentation of the expected revision. This qualification supplies no convergence time objective. |
| AVL-03 | Prove that liveness and readiness diverge when authority is lost. Keep a live but ineligible replica out of authoritative routing and preserve IAM-04 503 with Retry-After on reachable admission failures. Do not classify an unavailable dependency as credential failure. |
| NET-02 | Provision the same external origin, web build and signing material on every eligible replica. Verify the session remains portable across a cutover and approved key transition. Exercise TLS, callback paths and source-IP preservation for approvals under actual ingress. |

[architecture]: https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#site-isolation
[bw-release]: https://github.com/bitwarden/clients/releases/tag/cli-v2026.11.0
[web-release]: https://github.com/dani-garcia/bw_web_builds/releases/tag/v2026.11.5
[cli-docs]: https://bitwarden.com/help/cli/#session-key
[offline]: https://bitwarden.com/help/using-bitwarden-offline/
[lock-login]: https://bitwarden.com/help/understand-log-in-vs-unlock/
[timeout]: https://bitwarden.com/help/vault-timeout/
[pin]: https://bitwarden.com/help/unlock-with-pin/
[biometrics]: https://bitwarden.com/help/biometrics/
[policies]: https://bitwarden.com/help/policies/
[device]: https://bitwarden.com/help/log-in-with-device/
[trusted]: https://bitwarden.com/help/add-a-trusted-device/
[passkeys]: https://bitwarden.com/help/login-with-passkeys/
[sync]: https://bitwarden.com/help/vault-sync/
