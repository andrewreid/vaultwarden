# IAM-06 · Offline access on existing devices

An offline vault is a client-side view of data that the device previously synced and can still decrypt. An isolated server must stop serving ordinary sync when it loses authority. A 503 preserves the client's chance to recover. It cannot provide a cache, update a local policy or deliver a revocation to a disconnected device. See [the operation matrix](AVL-01-operation-matrix.md), [the service objectives](FND-02-service-objectives.md) and [the HA architecture][architecture].

## Running the qualification

```sh
tools/fault-environment/run.sh iam06
```

Node 24, npm, curl, unzip, tar, OpenSSL and shasum are required. The runner uses Apple `container` through FND-04 and requires the macOS arm64 client sandbox. It validates the archive hashes, uses the [Playwright lockfile](../../playwright/package-lock.json) and checks the downloaded CLI and browser versions. Set `VW_BASELINE_BIN` to reuse a PostgreSQL-capable build and `VW_FAULT_EVIDENCE_DIR` to retain the redacted timeline. A macOS host build may need `PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib`. The runner defaults to the current worktree binary and sets `CARGO_PROFILE_DEV_DEBUG=0`.

The opt-in suite needs about 200 MB of client archives, a browser with its host dependencies, PostgreSQL and the server build. It is outside CI. Every CLI process, including the version probe, has a disposable home and app data directory. The first command configures the lab server. Both clients run with outbound connections restricted to the lab's assigned loopback port. Startup verifies that the lab port works and that the sandbox denies a TCP connection to a second listening port before it launches either client. The existing [Playwright auth-state suite](../../playwright/tests/auth_state.spec.ts) exercises a standalone server and browser-injected status codes. This suite uses the same Playwright release with the two real processes from [FND-04](FND-04-fault-environment.md).

The qualification baseline is Vaultwarden `ea8c9a9ba7cd810c1c243d961847a135ebcd31dd` with the IAM-04 fixes, PostgreSQL 18.7, Node 24.15.0, Apple container and macOS 27.3 (26C62) arm64. Clients are the official [Bitwarden CLI 2026.11.0][bw-release] and the [Vaultwarden web vault 2026.11.5 tar release][web-release] in Chromium Headless Shell 159.0.8154.6, driven by Playwright 1.65.1. The web tar release and Chromium archives are checksum-pinned in the runner. Browser and device storage are disposable. The native password profiles use the server defaults except for fixture settings for localhost HTTPS, enrollment, browser onboarding and mail/push isolation. WebSocket upgrades are disabled in this test ingress, so recovery is explicit and push delivery is outside this proof.

The proxy exposes one HTTPS origin, forwards to exactly one replica and records the replica and result for each relevant request. A real client creates an encrypted item, another client changes its name, and both must display the new name before routing changes. They cross A→B and B→A with the same origin and shared signing material. PostgreSQL is stopped while the client is routed to the destination, then recovered. The destination must serve a real successful sync before the trial passes. The outage case uses one PostgreSQL authority. The stale case connects B to a separate database cloned at the older revision on the same PostgreSQL instance. These cases exercise authority loss and a lagging copy without measuring WAL promotion, fencing, independent fault domains or release-workload convergence.

## Lifecycle matrix

**O** means observed in the tests named below. **C** means cited client source or published documentation. The rows name the target versions. C1, C2 and C4 use unversioned product help read on 2027-01-02, as does the client-side part of C10. Of the 54 cells using C1, C2 or C4, 44 express the same signed-out cache rule. **?** means undetermined, including its UI and cache effect. Each event column counts once per row. Local unlock follows an earlier successful sign-in and sync. Token expiry is distinct from the inactivity timer.

The lifecycle matrix has 24 observed, 78 cited and 10 undetermined cells. The response matrix has 14 observed, 37 cited and 3 undetermined cells. The lagging-copy matrix adds eight observed cells, for a total of 46 observed, 115 cited and 13 undetermined. O5/C5 counts as observed for invalidation and O2/C11 for the unpopulated locked page. Their other variants remain cited.

| Client and policy | Offline unlock | Restart offline | Access expires offline | Refresh expired or invalidated | Stamp changed while offline | Admin deauthorizes while offline | Device removed while offline | Reconnect after ordinary outage |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CLI 2026.11.0 · native, `bw lock`, master password | O1 | O1 | O4 | O5, C5 | O6 | O6 | O7 | O3 |
| Web 2026.11.5 · native, Lock, master password | O2 without a locked pre-sync, C11 after a locked pre-sync | O2 | O4 | O5, C5 | O6 | O6 | O7 | O3 |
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
| O2 | The already open unlocked tab retains its newest item through refusal of the revision check. A hard reload fails to load the web app. The lab ingress omits WebSocket forwarding. Its locked page had no opportunity to sync over a connection event before the cut, so unlock reaches the vault UI with no readable item and the session remains. | `unreachable origin: CLI restart and web in-memory unlock versus reload` |
| O3 | A failed refresh in `bw sync --force` exits unsuccessfully. The existing CLI shell session still reads the newer item. The open web vault keeps showing that item through a failing revision check. Explicit sync and web reload/unlock after recovery show the same newer name. Both directions reach the intended process. | `handoff A to B: authority outage and recovery preserve the newer view` and its B→A counterpart |
| O4 | The web revision check attempts renewal after the browser clock passes expiry. A CLI with its local access token marked expired likewise attempts renewal on `bw sync --force`, which can renew even with a fresh token. The failed refresh leaves the terminal's session and the already open tab usable for the newer cached item. The server clock and refresh credential are genuine. | `access expiry, failed refresh and timeout preserve existing sessions` |
| O5 | Authoritative `400 invalid_grant` during refresh leads to `unauthenticated` in CLI or the login prompt in web. The item is no longer readable. Invalidation is driven by revocation. Wall-clock refresh expiry is C5. | `offline revocation: … then authoritative reconnect` |
| O6 | The disconnected client keeps reading its item after the stamp-reset or admin command succeeds on B. On reconnect the test advances the browser clock past access-token expiry to trigger renewal, and the CLI explicitly syncs. The authority rejects both refreshes, so the clients ask for login and lose access to the cache. | `offline revocation: security stamp then authoritative reconnect` and `offline revocation: admin deauthorize then authoritative reconnect` |
| O7 | `DELETE /devices/{id}` and `POST /devices/{id}/deactivate` both return 404 and leave device rows intact. Deleting those rows in the disposable database leaves the disconnected item readable and causes refresh rejection and sign-out at B. | `offline revocation: device removal then authoritative reconnect` |
| O8 | After explicit local logout there is no readable item. CLI unlock and read fail in new processes. Web shows the login form while it is loaded, and a new offline web page fails to load. | `local logout discards access even before the network returns` |
| O9 | A signed-out profile needs a successful login after recovery. The login succeeds and a full sync restores the item. | `login failures leave signed-out clients without a cache` |
| O10 | Enabling global `SSO_ENABLED=true` and `SSO_ONLY=true` behind the disconnected clients leaves their cached item readable. The server still accepts the previously issued access token on sync. Native refresh is rejected and both clients return to sign-in with no readable cache. The fixture supplies no successful IdP exchange. | `server SSO-only cutover: cached native session survives offline, then refresh demands login` |

### Cited outcomes for manual cohorts

| Key | Expected behavior and limits |
| --- | --- |
| C1 | With Lock and a local unlock method already configured, a password, PIN or supported OS biometric prompt can restore read-only access to the existing encrypted cache. For the CLI the local prompt is `bw unlock`, with a master password. The SSO-only CLI restart variant was not run. [Bitwarden offline use][offline], [lock versus login][lock-login], [CLI session][cli-docs]. |
| C2 | Expect the app to prompt according to its restart and timeout settings. An in-memory PIN key can require a master password after restart. A persisted PIN key is expected to permit local unlock where the platform supports it. The help also describes automatic logout after five incorrect PINs. Offline, this removes access to the cache until the next online sign-in. Exact OS wake, cold restart, biometric denial and fallback UI are undetermined. [Timeout options][timeout], [PIN restart behavior][pin], [biometric prerequisites][biometrics]. |
| C3 | An expired access token affects authenticated network calls. A transient refresh failure does not select the auth-rejection branch. The previously unlocked cache is expected to remain readable. Exact presentation differs by screen and OS. [NET-01 client request paths](NET-01-client-proxy-requirements.md#client-timing-evidence), [offline use][offline]. |
| C4 | After explicit logout or timeout action Log out, the sign-in screen or signed-out terminal state replaces the vault, the local vault is cleared, and login with required factors is needed to regain readable items. There is no signed-in cache for a later token expiry or remote logout to change. Actual inactivity timers for these cohorts were not run. [Timeout actions][timeout], [CLI logout][cli-docs]. |
| C5 | When a required refresh reaches the authority with an expired or rejected refresh credential, Vaultwarden returns `invalid_grant` and the pinned client takes its sign-out path. The next readable vault requires reauthentication and sync. An offline client has received no such answer yet. [IAM-01 server lifetimes](IAM-01-authentication-state.md#refresh), [NET-01 behavior at the client versions in this matrix](NET-01-client-proxy-requirements.md#client-timing-evidence), [lock versus login][lock-login]. |
| C6 | The offline device can retain readable cached data. On reconnect a genuine authenticated rejection, terminal refresh error, a changed stamp in sync, or an applicable logout notification can end the session. Desktop and extension log out after a final authenticated 401. Android and iOS try refresh and replay, and a second API 401 alone may remain an error. After terminal logout the user needs to sign in and sync. [IAM-01 revocation](IAM-01-authentication-state.md#logout-and-revocation), [NET-01 client request paths](NET-01-client-proxy-requirements.md#client-timing-evidence). |
| C7 | The missing single-device revocation routes are a long-standing Vaultwarden limit. For a lost device, deauthorize all sessions as the user or as a server administrator. Either action needs a reachable authority and affects the disconnected device only after it next contacts that authority. Clearing a push token or withdrawing trust leaves an existing access token valid. [IAM-01 revocation](IAM-01-authentication-state.md#logout-and-revocation), [upstream account routes][upstream-accounts]. |
| C8 | A successful authoritative sync updates the view. Desktop and extension use SignalR plus client triggers. Android and iOS use push and lifecycle/manual sync triggers. The user can continue to see the old cache until a sync succeeds. Recovery UI and timing under a partition are undetermined. [NET-01 reconnect behavior](NET-01-client-proxy-requirements.md#client-timing-evidence), [Bitwarden sync controls][sync]. |
| C11 | With NET-01 WebSocket forwarding, the locked page can receive a connection event and sync before the outage. Offline unlock in that same populated page can show the newest item. A reload after connectivity is lost still discards the view. [Standalone web auth test](../../playwright/tests/auth_state.spec.ts), [NET-01 connection-triggered sync](NET-01-client-proxy-requirements.md#client-timing-evidence). |

## Responses by operation

Columns are ordered 503, TCP refusal, timeout for each operation. The handoff uses a real 503 on the ordinary web revision check and on the CLI refresh for forced sync. The web “Sync refused” cell covers the ordinary revision request. A timeout marked observed below is Chromium's injected `ERR_TIMED_OUT`. It supplies no measurement of operating system or application timeout under packet loss. In the signed-out test, the CLI's 503 was at prelogin. Chromium saw 503 at the password grant after the form loaded, and refusal and timeout at password prelogin on retries. Cases with no completed response cannot validate a server status.

| Client and policy | Sync 503 | Sync refused | Sync timeout | Refresh 503 | Refresh refused | Refresh timeout | Login 503 | Login refused | Login timeout |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CLI 2026.11.0 · native password | O11 | C9 | ? | O3 | O1 | ? | O9 | O9 | ? |
| Web 2026.11.5 · native password | O11 | O2 | O12 | O4 | O2 | O12 | O9 | O9 | O9 |
| Desktop 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| Extension 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| Android 2026.11.1 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |
| iOS 2026.11.0 · native password | C9 | C9 | C9 | C9 | C9 | C9 | C10 | C10 | C10 |

- **O9, login.** `login failures leave signed-out clients without a cache` sees a failed CLI command, or a password form available to retry in web. There is no readable cache until an online login and sync succeed.
- **O11, sync.** `negative control: false full-sync 401 logs out both clients` substitutes a 503 and then a 401 for full sync after successful refresh. For the web tab the fixture replies to the revision check with a date 24 hours ahead to make it request full sync without reloading. The CLI uses `--force`. On 503 the CLI command fails, its shell session can still read the item, and web continues showing it.
- **O12, timeout.** `access expiry, failed refresh and timeout preserve existing sessions` injects browser timeout completions into separate refresh and full-sync attempts. These attempts also use the 24-hour-ahead revision stub to trigger full sync in the open tab. The tab stays signed in and shows the item.
- **C9, sync/refresh transport error.** The [NET-01 request paths](NET-01-client-proxy-requirements.md#client-timing-evidence) distinguish transport and 5xx errors from logout. An open unlocked cache is expected to remain readable. A sync can fail silently or offer retry depending on client and entry point. The exact UI and elapsed timeout are undetermined. For CLI with a healthy refresh and unreachable full sync, the source predicts a command error and a readable cache.
- **C10, signed-out login.** Login requires the server and download of encrypted data. These failures cannot establish a session or yield a local vault. Expect the sign-in flow to remain incomplete. Exact error copy, retries and timeout length are undetermined. [Login versus unlock][lock-login], [IAM-04 login contract](IAM-04-outages-and-rejection.md#before-and-after).

## Lagging copy and stale writes

`an older PostgreSQL copy rolls back forced sync and ordinary sync can stay stale on return` starts both clients at revision 2 on A. While both are logged in, the fixture clones the lab database at revision 1 before making the revision 2 edit. B serves the clone with the same origin and signing material. The table records the request and readable marker without a revision-date stub or replayed response.

| Client | Ordinary check on older B | Force full sync on B | Ordinary check on return to A | Force full sync on return to A |
| --- | --- | --- | --- | --- |
| CLI 2026.11.0 | O · `bw sync` checks the revision and keeps revision 2 | O · `bw sync --force` displays revision 1 | O · `bw sync` checks the revision and stays on revision 1 | O · `bw sync --force` restores revision 2 |
| Web 2026.11.5 | O · in-page vault entry checks the revision and keeps revision 2 | O · Lock and unlock fetches full sync and displays revision 1 | O · in-page vault entry checks the revision and stays on revision 1 | O · Lock and unlock fetches full sync and restores revision 2 |

The ordinary sync path compares the server revision against the client's last-sync time, which can advance after a skipped or stale sync. Restoring the authoritative route alone can therefore leave the older view in place. [Pinned web and CLI sync source](NET-01-client-proxy-requirements.md#client-timing-evidence).

On a single authority the same test sends an edit from the rolled-back CLI before forced recovery. The authority rejects it with HTTP 400 as out of date and forced sync shows the unchanged revision 2. The [cipher update guard](../../src/api/core/ciphers.rs#L588-L598) compares an optional client revision timestamp to the stored item timestamp using whole seconds and refuses a difference greater than one. It does not establish that the client and server share the same history.

In a separate split-database reproduction, a device edited on a lagging replica after another device edited on A. The lagging replica accepted the edit, giving the first device a later timestamp from a divergent history. After the first device returned to A, A accepted its next edit over the other device's change. The timestamp guard admits that write because the authoritative timestamp is earlier than the client timestamp, even though the client never saw the intervening edit. This is existing server behavior when both copies are writable.

## Server and device policy

| Setting | Qualification and limits |
| --- | --- |
| Vaultwarden organization policy 9, maximum timeout, and policy 4, require SSO | The API rejects both. `organization policy publication: no maximum timeout or require SSO; PIN removal is delivered` checks the responses on A and their absence from the member sync on B. Both policies have been deliberately unsupported upstream. [Upstream policy types][upstream-policies], [Bitwarden enterprise policy documentation][policies]. |
| Vaultwarden organization policy 14, Remove Unlock with PIN | The same test proves an enabled policy set on A reaches a regular member's sync on B. [Bitwarden policy documentation][policies] covers web, extension and desktop, with mobile enforcement planned. Existing users with PIN enabled can retain it until next login or until they turn it off. Client enforcement timing and the PIN-to-password or biometric fallback are manual. A disconnected device cannot receive a new policy or prove its policy is current. |
| Web 2026.11.5 local timer, Lock versus Log out | The suite uses the explicit UI actions and distinguishes a locked profile from sign-out. An unattended timer under suspension, background throttling and OS sleep is undetermined. The documented Log out action requires reauthentication and repopulation of the cache. [Timeout actions][timeout]. |
| CLI 2026.11.0 | The suite uses `bw lock`, `bw unlock`, the shell session and `bw logout`. The documentation describes termination and protection of that session key. No inactivity timer or PIN setting is exercised. [CLI documentation][cli-docs]. |
| Native password or passkey sign-in with `SSO_ONLY` | The server blocks new native password/WebAuthn grants and rejects renewal of an existing native grant. See `src/api/identity.rs` and `src/auth.rs`. O10 covers the password cutover, with a current native access token still accepted before expiry. Provider-backed session refresh, SSO auth-only mode, trusted device unlock and IdP expiry need the separate [IAM-01 session profiles](IAM-01-authentication-state.md#refresh). |

## Signed-out, web-only and remote access

- **Signed out.** New login requires reachable Bitwarden identity and sync endpoints, and any active second factor or IdP. A cached login form is just the form. New credentials, an item that was never synced, uncached attachments, new Sends, edits and imports remain unavailable offline. [Offline use][offline], [login versus unlock][lock-login].
- **Web only.** A loaded, synced tab can retain decrypted access. Closing or reloading while unreachable loses the in-memory vault. The laboratory's locked page had no WebSocket-driven pre-sync and unlocked to an empty vault. The standalone tests with sockets forwarded also show unlock with items when the already loaded locked page had synced. Treat a usable open tab, an already synced locked page and a newly loaded tab as separate cases. [NET-01 WebSocket forwarding](NET-01-client-proxy-requirements.md#ingress-contract), [standalone web auth test](../../playwright/tests/auth_state.spec.ts).
- **Log in with device and admin approval.** The requester needs the server to create the request, obtain the approval and redeem it. The approving device or administrator also needs the service to record the decision. Pending requests and trusted encryption keys do not create an offline session on the requester. IAM-01 records five-minute device-grant expiry. NET-01 records the requesting IP and device-type checks, which can matter across a site move. [Log in with device][device], [trusted device enrollment][trusted], [IAM-01 approval state](IAM-01-authentication-state.md#login-with-device).
- **SSO with trusted devices.** Trust supplies a way to decrypt through the configured SSO flow. It does not replace the IdP exchange, the authority serving device keys, or an approval on a new device. Bitwarden documents that trusted-device login and unlock require connectivity and that, without a configured local PIN or biometrics, timeout logs the user out. Qualify a preconfigured local unlock separately by platform because the model and fallback depend on the client. [Bitwarden trusted devices][trusted], [timeout behavior][timeout], [Vaultwarden device state](IAM-01-authentication-state.md#trusted-devices).
- **Passkey.** A passkey login still needs a server challenge and token issuance. With a supported PRF-capable authenticator it can also supply decryption material. The presence of that authenticator does not create an offline server session. An existing account's local passkey-based unlock is a distinct flow in supported client builds. Its offline behavior with a given browser and authenticator was not determined. [Bitwarden passkeys][passkeys], [Vaultwarden challenge state](IAM-01-authentication-state.md#passkey-login).

## Failure controls

| Claim | What must make the check fail |
| --- | --- |
| Outage keeps the current cache and session | The suite substitutes 401 for full-sync 503 and requires two 401s per client, then the CLI's `unauthenticated` state and the browser's login prompt. Either is incompatible with the ordinary retention assertion. The CLI forces sync and the web tab uses the revision-date stub described in O11. |
| The cached revision survives a safe handoff | The clone starts B at revision 1 while the authoritative copy has revision 2. Forcing sync on B makes both newer-view assertions fail. An ordinary check on return does not rescue the older view. Forcing sync on A restores revision 2 and proves that the authority did not accept the stale edit. |
| Unlock versus logout, cold reload, refresh and login | A fresh CLI process without an unlock key starts locked and a logged-out profile cannot unlock at all. A browser reload under TCP refusal fails. The same browser can sign in or unlock again when the endpoint returns. CLI exit status, the presence of the password form and the decrypted fixture name distinguish these outcomes. |
| Expiry and response class | The locally expired client must attempt refresh and receive a 503 in the real database outage. With rejection after real revocation or SSO-only cutover, retention becomes a failure. A browser timeout is witnessed as `ERR_TIMED_OUT`; an unanswered request or any other browser failure misses that check. |
| Policy, routing and authoritative state | A policy write that starts succeeding for type 4 or 9, or fails to propagate type 14 to B's sync, fails the policy assertions. A missing target request, successful outage response, lost Retry-After, stale item, missing terminal rejection or wrong replica fails the relevant direction or revocation test. |

## Manual qualification

Use synthetic accounts, a synthetic edited item, disposable profiles, and a separate operator session. Record the exact client build, OS/browser, factors, timeout duration/action, local key persistence options, Vaultwarden build, server settings, and organization membership. Use the common origin and capture only route, status, timing and fixture revision. Keep bearer and refresh credentials, approval codes and item contents out of traces.

1. **Responses and reconnect (C8–C10, lagging-copy matrix).** For each native GUI client listed above, sync revision 1, publish revision 2 through A, and verify that the device shows it. Route to B alone and repeat B→A. For a phone, use a separate test ingress on Wi-Fi or a VPN with a trusted certificate and the same test origin in both directions. The runner's loopback ingress is reachable only from its host. Configure the test ingress to return 503 with Retry-After, reject TCP connections, or silently drop packets in separate runs. Disable cellular fallback. Exercise normal foreground/revision checks and explicit reload or full sync separately, and try login in a fresh profile. Pass if each outage preserves the existing unlocked revision 2 and session, signed-out login supplies no readable vault, and authoritative recovery restores sync. Run the stale-copy comparison only in a disposable lab. Record the ordinary and forced outcomes in each direction and whether only a forced recovery restores revision 2.
2. **Offline unlock and restart (C1, C2, C4, C11 and policy 14).** Disconnect and try password unlock, then restart the full app, worker or phone and try again. Repeat with PIN persistence enabled and disabled, and with OS biometrics where available. Test five wrong PIN attempts on a separate disposable profile. Compare automatic Lock and Log out. For a regular org member, sync Remove Unlock with PIN, test after sign-in, and apply it once more while the device is offline. Pass if an allowed local unlock restores the last readable revision, C4 and the failed-PIN limit leave no readable cache, and PIN policy is enforced when the client has received it and reached the documented enforcement trigger. For web, repeat with a locked page that has already synced over NET-01's socket connection, then reload during the same fault.
3. **Expiry and revocation (C3, C5–C7).** Let an access token expire. Test natural native refresh expiry separately in an idle disposable session. The lifetime is 30 days, or 90 days for mobile. Provider-bound sessions follow the IdP's rules. Issue each stamp reset or admin deauthorization from an operator session on the reachable side while the target stays offline. Test trust removal separately. Use only an isolated clone for the missing-device-row case. Pass if temporary failure preserves the unlocked cache when the client policy permits it, the disconnected device sees no remote revocation yet, and authoritative rejection after reconnect ends the revoked session. Record the actual refresh status, client prompt and readability before and after reconnect.
4. **Remote access and passkeys (signed-out and remote-access limitations).** Try login with device, administrator approval, SSO with a previously trusted device and a fresh device, and passkey login and local unlock where offered. Cut the requester, approver, Vaultwarden and IdP paths separately. Include expired approvals and routing changes. Pass if the disconnected flow cannot establish new online trust or fetch items, and if the supported flow resumes with a fresh approval or challenge after availability returns. Record each fallback prompt and which previously cached items a preconfigured local method can open.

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
| LAB-06 | In the three-site lab, retain revision 2 through asymmetric loss and a former-writer partition in both directions. Assert the isolated replica exposes no older successful sync. Check for an older view that survives an ordinary sync after return, and record the forced recovery trigger. Show safe rejoin before admitting traffic. |
| ISO-01 | Set data, identity and policy exposure limits separately. An offline client can still read after an unseen revocation. Keep historical views off the regular sync and write paths. Verify the current device cache survives ordinary and forced sync after return from an isolated view. |
| REL-01 | Repeat the bidirectional test on separate hosts and complete the manual cohort, timeout and network matrix with exact deployed versions. Capture both recovery to an authoritative response and presentation of the expected revision. This qualification supplies no convergence time objective. |
| AVL-03 | Prove that liveness and readiness diverge when authority is lost. Fence writes and authoritative sync on lagging or isolated replicas. Preserve IAM-04 503 with Retry-After on reachable admission failures. |
| DB-07 | Verify write admission follows the current database authority across promotion and recovery. A stale replica must refuse writes even when an item timestamp comparison would have accepted them. |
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
[upstream-accounts]: https://github.com/dani-garcia/vaultwarden/blob/main/src/api/core/accounts.rs
[upstream-policies]: https://github.com/dani-garcia/vaultwarden/blob/main/src/db/models/org_policy.rs
