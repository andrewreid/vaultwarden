# IAM-02 Identity proof and session issuance

The token route verifies the grant and passes one request-local `IdentityProof` to `issue_session`. The proof identifies the
account by its Vaultwarden user UUID, including accounts linked through OIDC. An organization API key identifies the
organization and key by their stored UUIDs. Neither identity depends on an email address. A device-backed proof carries
the loaded user and device for the response. These records and provider credentials stay in the request that verified
them.

## What each proof records

The method variant specifies the primary evidence. `SecondFactorProof.assurance` records the local factor that actually
succeeded, including a remember token or recovery code, or `NotUsed` for a grant that completes without a local factor.
Refresh records `NotReevaluated`. A refresh token carries the session method but supplies no evidence about the original
local factor. These states describe the checks performed in the current request without assigning an assurance level
or granting permissions.

`expires_at` is the earliest nominal deadline available from the checks that produced the proof, as Unix seconds in UTC.
An absent deadline means the verifier has no local time bound to report. The deadline records the credential or flow
that was checked. Session lifetimes and existing validation rules, including clock skew and one-time consumption, are
independent.

| Proof method | Primary assurance | Primary deadline |
| --- | --- | --- |
| Password | The account's password hash matched. Any required local factor completed. | None for the password. |
| Device approval | The approved request's access code matched, the existing request checks passed, any required local factor completed, and the request was marked used. | Five minutes from request creation. |
| Passkey | A user-verified WebAuthn assertion resolved to this account and the challenge was marked used. | The signed assertion-state token's `exp`. The challenge lasts 17 minutes. |
| OIDC | The existing OIDC exchange and account resolution succeeded, any required local factor completed, and the authorization state was consumed. The returned assurance is provider-asserted, with the local factor recorded separately when present. | The Vaultwarden authorization state deadline, ten minutes from creation. The exchange validates the ID token, and the stored OIDC response reused after a local factor has no ID token expiry. Provider access and refresh token lifetimes continue to shape the session in issuance. |
| Personal API key | The account's API key matched. This grant skips the local factor. | None for the key. |
| Organization API key | The organization API key matched. This grant has no user device or local factor. | None for the key. |
| Refresh | The presented Vaultwarden refresh token was accepted and resolved to its device and account. Provider-backed SSO also renews the provider refresh credential or checks the existing provider access token at userinfo. | The presented Vaultwarden refresh token's `exp`. Provider exchange results and the existing limit on access-only renewal still determine whether and how the session can be renewed. |

See IAM-01's [grant table](IAM-01-authentication-state.md#who-issues-what),
[passkey assertions](IAM-01-authentication-state.md#passkey-login), [SSO state](IAM-01-authentication-state.md#sso),
[device approvals](IAM-01-authentication-state.md#login-with-device), and [refresh](IAM-01-authentication-state.md#refresh).

For the [local second factors](IAM-01-authentication-state.md#second-factors), the validator returns its existing
deadline where available. TOTP uses the end of the last accepted window for the matched step under the configured clock
drift setting. Email uses the issue time plus the configured lifetime. Duo uses the local context expiry. Remembered
devices use the verified token's `exp`. Recovery codes and WebAuthn second-factor challenges have no local deadline, and
the YubiKey OTP lifetime is determined externally. The token returned when the client asks to remember the device is
response data, separate from the factor it used.

## Where issuance begins

`src/api/identity.rs::issue_session` receives the completed proof at the token route. It selects the existing claim
builder and response for the grant. Password and device approval still give refresh tokens with `sub: password`.
Passkey still uses `webauthn` and adds its PRF response option after the shared response is built. OIDC still uses `sso`,
including sessions configured to renew locally. Personal API-key login still issues only a user access token.
Organization API-key login still issues only the organization access token. The access token's existing scopes and
`amr` stay the same.

The password, approval, passkey and OIDC response still uses the existing mail, push, device-save, authorization and
decryption sequence. Initial device creation remains on the proof side, even where it precedes the local factor. SSO
still consumes its SQL state and links the account before building tokens. Personal API-key issuance still builds the
claims after new-device mail and before saving the device. Refresh still saves the device before looking up the user,
verifies the provider when required, builds the claims, and saves the device again before serializing the response.
The refresh result distinguishes a native session (password, passkey or SSO authentication-only) from a provider-backed
session with a verified provider response.
The first save and provider errors keep their legacy refresh mapping, and the second save keeps its ordinary error.
See [DB-01](DB-01-consistency-boundaries.md#login-refresh-and-sync).

Current authorization and decryption still use the existing guards and response builders. The OIDC redirect, callback,
browser binding and provider caches keep their existing behavior. The Send grant remains in its own path. This
extraction introduces no provider selection, configuration input, dependencies, shared runtime state or policy
enforcement.

The orchestrator approved a file-scope exception to FND-05 for the passkey validator and the TOTP, email and Duo
validators under `src/api/core/`. Their existing validation paths now return deadlines for the proof.

## Hand-offs

- **IAM-03** owns the SQL authentication-state store and consumption rules. The proof is already complete when issuance
  receives it. Keep transient challenges separate from the authoritative device, trust, membership, replay and
  revocation records. Follow IAM-01's findings on SSO, TOTP, email, WebAuthn, Duo and approval consumption.
- **IAM-04** owns failure classification on both sides of this seam. Use the [IAM-01 findings](IAM-01-authentication-state.md#findings)
  and [DB-01 interruption tests](DB-01-consistency-boundaries.md#interruption-tests) to preserve credential rejection
  while making authoritative-store and provider outages retryable as required by [FND-01](FND-01-failure-contracts.md).
  In particular, existing SSO account lookups can collapse a database error into a missing account. On MySQL and
  MariaDB, the resulting signup write can overwrite an existing account. IAM-04 owns distinguishing lookup failures,
  and DB-06 owns the insert-only signup write.
- **IAM-05** owns refresh versus revocation, portability and provider refresh cache behavior. The existing full-row
  device saves can race revocation, and the provider refresh cache still coordinates only within a process.
- **AVL-02** can use method, factor and deadline as inputs to its operation-specific policy alongside authoritative
  state and provider evidence. A completed proof alone conveys no current authorization or snapshot freshness.

### Remaining fixture gaps

These checks were outside the review's new focused fixtures. IAM-03 owns characterization of SSO local second-factor
requirements, the PKCE verifier on the second grant request, and the Duo context deadline. IAM-04 owns characterization
of provider email verification, native refresh under `SSO_ONLY`, SSO refresh with SSO disabled, shared login new-device
mail and best-effort mail failure, server-side KDF upgrades, and login audit events.

## Compatibility evidence

The [identity fixtures](../../tools/standalone-baseline/identity.test.mjs) cover native login and refresh with SSO disabled
and no provider, organization API-key issuance and token use, passkey PRF unlock data, and the legacy refresh labels for
approval and passkey.
The [loopback OIDC fixtures](../../tools/standalone-baseline/oidc.test.mjs) cover locally renewed sessions, access-only
provider sessions and provider refresh token rotation. They exercise the existing callback binding cookie and verify
which requests reach the provider. They also pin authorization-code consumption, the account link, trusted-device
unlock, access-only expiry and refresh error mapping. The native fixtures pin remembered-device binding and expiry
checks, mail delivery failures, and the disabled account, verification and organization policy gates. Rust tests cover
the proof's factor, earliest deadline and refresh assurance.
