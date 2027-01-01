use chrono::{TimeDelta, Utc};
use totp_lite::{Sha1, totp_custom};

use super::*;
use crate::{
    CONFIG,
    api::core::two_factor::{
        authenticator::validate_totp_code_str,
        email::{EmailTokenData, validate_email_code_str},
        protected_actions::{ProtectedActionData, validate_protected_action_otp},
    },
    db::{
        DbPool,
        models::{DeviceType, OIDCAuthenticatedUser, OIDCCodeResponseError, User},
    },
    sso::SSO_AUTH_EXPIRATION,
};

/// A passkey as webauthn-rs stores it, with the key from its own test data
const PASSKEY: &str = r#"{"cred":{"cred_id":"dmF1bHR3YXJkZW4gdGVzdCBwYXNza2V5","cred":{"type_":"ES256","key":{"EC_EC2":{"curve":"SECP256R1","x":[194,126,127,109,252,23,131,21,252,6,223,99,44,254,140,27,230,17,94,5,133,28,104,41,144,69,171,149,161,26,200,243],"y":[143,123,183,156,24,178,21,248,117,159,162,69,171,52,188,252,26,59,6,47,103,92,19,58,117,103,249,0,219,8,95,196]}}},"counter":2,"user_verified":true,"backup_eligible":false,"backup_state":false,"registration_policy":"required","extensions":{"cred_protect":"NotRequested","hmac_create_secret":"NotRequested"},"attestation":{"data":"None","metadata":"None"},"attestation_format":"None"}}"#;

/// As long as all ids, since PostgreSQL pads shorter ones
const APPROVER: &str = "a0000000-0000-4000-8000-000000000001";

const KINDS: [ChallengeKind; 4] = [
    ChallengeKind::EmailCode,
    ChallengeKind::ProtectedAction,
    ChallengeKind::WebauthnLogin,
    ChallengeKind::WebauthnRegistration,
];

/// Two accounts, the first with a passkey. Each part of a test has its own.
struct Accounts {
    alice: User,
    bob: User,
    credential: WebauthnCredential,
    passkey: Passkey,
}

impl Accounts {
    async fn new(conn: &DbConn) -> Self {
        let user = async |name| {
            let mut user = User::new(&format!("{name}-{}@example.test", crate::util::get_uuid()), None);
            user.save(conn).await.unwrap();
            user
        };
        let (alice, bob) = (user("alice").await, user("bob").await);
        let passkey: Passkey = serde_json::from_str(PASSKEY).unwrap();
        let credential =
            WebauthnCredential::new(alice.uuid.clone(), "Key".into(), &passkey, false, None, None, None).unwrap();
        credential.insert(conn).await.unwrap();
        Self {
            alice,
            bob,
            credential,
            passkey,
        }
    }
}

fn ip() -> ClientIp {
    ClientIp {
        ip: "192.0.2.1".parse().unwrap(),
    }
}

fn new_sso() -> SsoAuth {
    SsoAuth::new(
        OIDCState::from(crate::util::get_uuid()),
        serde_json::from_value(json!("client challenge")).unwrap(),
        "nonce".into(),
        "https://client.example/".into(),
        Some("binding".into()),
    )
}

fn identity(subject: &str) -> OIDCAuthenticatedUser {
    OIDCAuthenticatedUser {
        refresh_token: None,
        access_token: "access".into(),
        expires_in: None,
        identifier: subject.to_owned().into(),
        email: "sso@example.test".into(),
        email_verified: Some(true),
        user_name: None,
    }
}

fn new_code() -> OIDCCode {
    OIDCCode::from(crate::util::get_uuid())
}

fn challenge(user: &User, kind: ChallengeKind, data: &str) -> TwoFactor {
    TwoFactor::new(user.uuid.clone(), kind.into(), data.to_owned())
}

async fn challenge_data(store: &impl AuthenticationStateStore, user: &User, kind: ChallengeKind) -> Option<String> {
    store.find_challenge(&user.uuid, kind).await.unwrap().map(|challenge| challenge.data)
}

fn new_auth_request(user: &User) -> AuthRequest {
    AuthRequest::new(
        user.uuid.clone(),
        crate::util::get_uuid().into(),
        DeviceType::ChromeBrowser as i32,
        "192.0.2.1".into(),
        "access code".into(),
        "public key".into(),
    )
}

fn approved(mut auth_request: AuthRequest, key: &str) -> AuthRequest {
    auth_request.approved = Some(true);
    auth_request.enc_key = Some(key.into());
    auth_request.master_password_hash = Some("hash".into());
    auth_request.response_device_id = Some(APPROVER.to_owned().into());
    auth_request.response_date = Some(Utc::now().naive_utc());
    auth_request
}

/// What every store does. `a` and `b` are the same store, as two processes use it.
async fn contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore, accounts: &Accounts) {
    assert_eq!(a.capabilities(), []);
    sso_contract(a, b).await;
    challenge_contract(a, b, accounts).await;
    passkey_contract(a, b, accounts).await;
    duo_contract(a, b).await;
    auth_request_contract(a, b, accounts).await;
    pending_contract(a, b, accounts).await;
}

async fn sso_contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore) {
    // Each step finds what the last one stored
    let code = new_code();
    let started = new_sso();
    assert!(b.find_sso_by_state(&started.state).await.unwrap().is_none());
    a.save_sso(&started).await.unwrap();
    let mut answered = b.find_sso_by_state(&started.state).await.unwrap().unwrap();
    assert_eq!(*answered.client_challenge, *started.client_challenge);
    assert_eq!(answered.nonce, started.nonce);
    assert_eq!(answered.redirect_uri, started.redirect_uri);
    assert_eq!(answered.binding_hash, started.binding_hash);
    assert!(answered.code_response.is_none() && answered.auth_response.is_none());
    assert!(b.find_sso_by_code(&code).await.unwrap().is_none());

    answered.code_response = Some(code.clone());
    b.save_sso(&answered).await.unwrap();
    let mut identified = a.find_sso_by_code(&code).await.unwrap().unwrap();
    assert_eq!(*identified.state, *started.state);
    assert_eq!(*identified.client_challenge, *started.client_challenge);
    identified.auth_response = Some(identity("issuer/alice"));
    a.save_sso(&identified).await.unwrap();

    // The identity stays for a login that is asked for its second factor first
    for found in [a.find_sso_by_code(&code).await, b.find_sso_by_code(&code).await] {
        assert_eq!(*found.unwrap().unwrap().auth_response.unwrap().identifier, *"issuer/alice");
    }

    // It is used once, and no other one is
    let other = new_sso();
    a.save_sso(&other).await.unwrap();
    let again = a.find_sso_by_code(&code).await.unwrap().unwrap();
    // Two that found it both use it up
    b.consume_sso(identified).await.unwrap();
    a.consume_sso(again).await.unwrap();
    for found in [
        a.find_sso_by_state(&started.state).await,
        b.find_sso_by_state(&started.state).await,
        a.find_sso_by_code(&code).await,
        b.find_sso_by_code(&code).await,
    ] {
        assert!(found.unwrap().is_none());
    }
    assert!(a.find_sso_by_state(&other.state).await.unwrap().is_some());

    // A refusal of the provider
    let mut refused = new_sso();
    a.save_sso(&refused).await.unwrap();
    let code = new_code();
    refused.code_response = Some(code.clone());
    refused.code_response_error = Some(OIDCCodeResponseError {
        error: "access_denied".into(),
        error_description: None,
    });
    b.save_sso(&refused).await.unwrap();
    let refused = a.find_sso_by_code(&code).await.unwrap().unwrap();
    assert_eq!(refused.code_response_error.unwrap().error, "access_denied");

    // Either side of when it expires
    for (left, valid) in [(TimeDelta::seconds(20), true), (TimeDelta::seconds(-1), false)] {
        let code = new_code();
        let mut aged = new_sso();
        aged.created_at -= *SSO_AUTH_EXPIRATION - left;
        aged.code_response = Some(code.clone());
        a.save_sso(&aged).await.unwrap();
        assert_eq!(b.find_sso_by_state(&aged.state).await.unwrap().is_some(), valid, "{left}");
        assert_eq!(b.find_sso_by_code(&code).await.unwrap().is_some(), valid, "{left}");
    }
}

async fn challenge_contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore, accounts: &Accounts) {
    let (alice, bob) = (&accounts.alice, &accounts.bob);
    for kind in KINDS {
        assert!(challenge_data(b, alice, kind).await.is_none(), "{kind:?}");
        a.save_challenge(&challenge(alice, kind, &format!("{kind:?}"))).await.unwrap();
    }
    for kind in KINDS {
        // Only for its account and its purpose
        assert_eq!(challenge_data(b, alice, kind).await, Some(format!("{kind:?}")));
        assert!(challenge_data(b, bob, kind).await.is_none(), "{kind:?}");
        a.save_challenge(&challenge(bob, kind, "of bob")).await.unwrap();

        // The last one replaces the others
        let replaced = a.find_challenge(&alice.uuid, kind).await.unwrap().unwrap();
        b.save_challenge(&challenge(alice, kind, "latest")).await.unwrap();
        assert_eq!(challenge_data(a, alice, kind).await.as_deref(), Some("latest"));
        b.consume_challenge(replaced).await.unwrap();
        assert_eq!(challenge_data(a, alice, kind).await.as_deref(), Some("latest"));

        // Looking it up doesn't use it, and it is used once
        let first = a.find_challenge(&alice.uuid, kind).await.unwrap().unwrap();
        let second = b.find_challenge(&alice.uuid, kind).await.unwrap().unwrap();
        // Two that found it both use it up
        b.consume_challenge(first).await.unwrap();
        a.consume_challenge(second).await.unwrap();
        assert!(challenge_data(a, alice, kind).await.is_none(), "{kind:?}");
        assert!(challenge_data(b, alice, kind).await.is_none(), "{kind:?}");
        assert_eq!(challenge_data(b, bob, kind).await.as_deref(), Some("of bob"));
    }
}

async fn passkey_contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore, accounts: &Accounts) {
    let Accounts {
        credential,
        passkey,
        ..
    } = accounts;
    assert!(a.consume_passkey_challenge(credential, 1_000, passkey).await.unwrap());
    assert!(!b.consume_passkey_challenge(credential, 1_000, passkey).await.unwrap());
    assert!(!b.consume_passkey_challenge(credential, 999, passkey).await.unwrap());
    assert!(b.consume_passkey_challenge(credential, 1_001, passkey).await.unwrap());
    assert!(!a.consume_passkey_challenge(credential, 1_001, passkey).await.unwrap());
}

async fn duo_contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore) {
    let (state, other) = (crate::util::get_uuid(), crate::util::get_uuid());
    assert!(b.find_duo_context(&state).await.unwrap().is_none());
    a.save_duo_context(&state, "alice@example.test", "nonce", 300).await.unwrap();
    a.save_duo_context(&other, "bob@example.test", "other nonce", 300).await.unwrap();
    // One that is there already is never changed
    b.save_duo_context(&state, "bob@example.test", "changed", 600).await.unwrap();
    let found = b.find_duo_context(&state).await.unwrap().unwrap();
    assert_eq!((found.user_email.as_str(), found.nonce.as_str()), ("alice@example.test", "nonce"));
    let left = found.exp - Utc::now().timestamp();
    assert!((290..=300).contains(&left), "{left}");

    let again = a.find_duo_context(&state).await.unwrap().unwrap();
    // Two that found it both use it up
    b.consume_duo_context(&found).await.unwrap();
    a.consume_duo_context(&again).await.unwrap();
    assert!(a.find_duo_context(&state).await.unwrap().is_none());
    assert!(b.find_duo_context(&state).await.unwrap().is_none());
    assert!(a.find_duo_context(&other).await.unwrap().is_some());
}

async fn auth_request_contract(
    a: &impl AuthenticationStateStore,
    b: &impl AuthenticationStateStore,
    accounts: &Accounts,
) {
    let (alice, bob) = (&accounts.alice, &accounts.bob);
    let request = new_auth_request(alice);
    let id = request.uuid.clone();
    assert!(b.find_auth_request(&id).await.unwrap().is_none());
    a.save_auth_request(&request).await.unwrap();
    assert!(b.find_auth_request(&id).await.unwrap().unwrap().approved.is_none());
    assert!(b.find_auth_request_of_user(&id, &alice.uuid).await.unwrap().is_some());
    assert!(b.find_auth_request_of_user(&id, &bob.uuid).await.unwrap().is_none());
    assert_eq!(b.auth_requests_of_user(&alice.uuid).await.unwrap().len(), 1);
    assert!(b.auth_requests_of_user(&bob.uuid).await.unwrap().is_empty());

    b.save_auth_request(&approved(request, "key")).await.unwrap();
    let found = a.find_auth_request(&id).await.unwrap().unwrap();
    assert_eq!(found.approved, Some(true));
    assert_eq!(found.enc_key.as_deref(), Some("key"));
    assert_eq!(found.master_password_hash.as_deref(), Some("hash"));
    assert_eq!(found.response_device_id, Some(APPROVER.to_owned().into()));
    assert!(found.response_date.is_some() && found.authentication_date.is_none());
    assert!(found.check_access_code("access code") && !found.check_access_code("another"));

    // It is used for one login, and stays to tell that
    assert!(b.consume_auth_request(&id).await.unwrap());
    assert!(!a.consume_auth_request(&id).await.unwrap());
    assert!(!b.consume_auth_request(&id).await.unwrap());
    assert!(a.find_auth_request(&id).await.unwrap().unwrap().authentication_date.is_some());
    assert!(!a.consume_auth_request(&new_auth_request(alice).uuid).await.unwrap());

    // A denied one is gone
    let denied = new_auth_request(alice);
    a.save_auth_request(&denied).await.unwrap();
    b.deny_auth_request(&denied).await.unwrap();
    assert!(a.find_auth_request(&denied.uuid).await.unwrap().is_none());
    assert!(!a.consume_auth_request(&denied.uuid).await.unwrap());
}

async fn mark_pending(store: &impl AuthenticationStateStore, user: &UserId, device: &DeviceId) {
    store.mark_second_factor_pending(user, device, "Device", 9, &ip()).await.unwrap();
}

async fn pending_contract(a: &impl AuthenticationStateStore, b: &impl AuthenticationStateStore, accounts: &Accounts) {
    let (alice, bob) = (&accounts.alice.uuid, &accounts.bob.uuid);
    let (device, other): (DeviceId, DeviceId) = (crate::util::get_uuid().into(), crate::util::get_uuid().into());
    assert!(!b.is_second_factor_pending(alice, &device).await.unwrap());
    mark_pending(a, alice, &device).await;
    mark_pending(b, alice, &device).await;
    mark_pending(a, bob, &device).await;
    assert!(b.is_second_factor_pending(alice, &device).await.unwrap());
    assert!(!b.is_second_factor_pending(alice, &other).await.unwrap());
    b.mark_second_factor_complete(alice, &device).await.unwrap();
    assert!(!a.is_second_factor_pending(alice, &device).await.unwrap());
    assert!(a.is_second_factor_pending(bob, &device).await.unwrap());
    // As each login does, also one that didn't have to wait
    b.mark_second_factor_complete(alice, &device).await.unwrap();
}

/// The checks of each second factor that keeps its state here. `a` and `b` are connections of two processes.
mod checks {
    use super::*;

    const EMAIL_LIFETIME: i64 = 600;

    fn refused<T>(result: ApiResult<T>, message: &str) {
        let error = result.err().expect("it is refused");
        assert!(error.message().starts_with(message), "{}", error.message());
    }

    const KEY: &[u8] = b"a secret of 20 bytes";

    pub(super) async fn enable_totp(user: &User, conn: &DbConn) {
        let secret = data_encoding::BASE32.encode(KEY);
        TwoFactor::new(user.uuid.clone(), TwoFactorType::Authenticator, secret).save(conn).await.unwrap();
    }

    pub(super) fn totp_code(time_step: i64) -> String {
        totp_custom::<Sha1>(30, 6, KEY, (time_step * 30).cast_unsigned())
    }

    pub(super) async fn use_totp(user_id: &UserId, time_step: i64, conn: &DbConn) -> ApiResult<i64> {
        let secret = data_encoding::BASE32.encode(KEY);
        validate_totp_code_str(user_id, &totp_code(time_step), &secret, &ip(), conn).await
    }

    async fn last_step(user: &User, conn: &DbConn) -> i64 {
        TwoFactor::find_by_user_and_type(&user.uuid, TwoFactorType::Authenticator, conn).await.unwrap().last_used
    }

    pub(super) async fn totp(a: &DbConn, b: &DbConn, accounts: &Accounts) {
        let (alice, bob) = (&accounts.alice, &accounts.bob);
        enable_totp(alice, a).await;
        enable_totp(bob, a).await;
        let step = Utc::now().timestamp() / 30;
        refused(use_totp(&alice.uuid, step + 10, a).await, "Invalid TOTP code!");
        assert_eq!(last_step(alice, b).await, 0);

        use_totp(&alice.uuid, step, a).await.unwrap();
        assert_eq!(last_step(alice, b).await, step);
        for conn in [a, b] {
            refused(use_totp(&alice.uuid, step, conn).await, "Invalid TOTP code!");
            refused(use_totp(&alice.uuid, step - 1, conn).await, "Invalid TOTP code!");
        }
        assert_eq!(last_step(bob, b).await, 0);
        use_totp(&alice.uuid, step + 1, b).await.unwrap();
        assert_eq!(last_step(alice, a).await, step + 1);
        refused(use_totp(&alice.uuid, step + 1, a).await, "Invalid TOTP code!");
        refused(use_totp(&alice.uuid, step, a).await, "Invalid TOTP code!");
    }

    async fn store_email(user: &User, email: &EmailTokenData, conn: &DbConn) {
        store(conn).save_challenge(&challenge(user, ChallengeKind::EmailCode, &email.to_json())).await.unwrap();
    }

    pub(super) async fn email_row(user_id: &UserId, conn: &DbConn) -> String {
        store(conn).find_challenge(user_id, ChallengeKind::EmailCode).await.unwrap().unwrap().data
    }

    async fn use_email(user: &User, code: &str, conn: &DbConn) -> ApiResult<i64> {
        let data = email_row(&user.uuid, conn).await;
        validate_email_code_str(&user.uuid, code, &data, &ip().ip, conn).await
    }

    pub(super) async fn email(a: &DbConn, b: &DbConn, accounts: &Accounts) {
        let (alice, bob) = (&accounts.alice, &accounts.bob);
        let stored = async |user: &User| EmailTokenData::from_json(&email_row(&user.uuid, a).await).unwrap();
        let issued = || EmailTokenData::new("alice@example.test".into(), Some("123456".into()));
        store_email(bob, &EmailTokenData::new("bob@example.test".into(), Some("654321".into())), a).await;

        // One that fails is counted, and the code still works, once
        store_email(alice, &issued(), a).await;
        refused(use_email(alice, "654321", a).await, "Token is invalid!");
        assert_eq!(stored(alice).await.attempts, 1);
        use_email(alice, "123456", b).await.unwrap();
        let used = stored(alice).await;
        assert!(used.last_token.is_none() && used.attempts == 0 && used.email == "alice@example.test");
        refused(use_email(alice, "123456", a).await, "No token available!");
        refused(use_email(alice, "123456", b).await, "No token available!");

        // The last attempt takes the code away
        store_email(alice, &issued(), a).await;
        for conn in [a, b, a] {
            refused(use_email(alice, "000000", conn).await, "Token is invalid!");
        }
        refused(use_email(alice, "123456", b).await, "No token available!");

        // Either side of when it expires, which uses it up
        for (left, valid) in [(20, true), (-1, false)] {
            let mut aged = issued();
            aged.token_sent -= EMAIL_LIFETIME - left;
            store_email(alice, &aged, a).await;
            let result = use_email(alice, "123456", b).await;
            if valid {
                result.unwrap();
            } else {
                refused(result, "Token has expired");
            }
            assert!(stored(alice).await.last_token.is_none());
        }

        // Two that read the code before it was used both pass, and a wrong one brings it back
        store_email(alice, &issued(), a).await;
        let data = email_row(&alice.uuid, a).await;
        validate_email_code_str(&alice.uuid, "123456", &data, &ip().ip, a).await.unwrap();
        validate_email_code_str(&alice.uuid, "123456", &data, &ip().ip, b).await.unwrap();
        refused(validate_email_code_str(&alice.uuid, "000000", &data, &ip().ip, b).await, "Token is invalid!");
        assert_eq!(stored(alice).await.last_token.as_deref(), Some("123456"));

        assert_eq!(stored(bob).await.last_token.as_deref(), Some("654321"));
    }

    pub(super) async fn store_otp(user: &User, otp: &ProtectedActionData, conn: &DbConn) {
        store(conn).save_challenge(&challenge(user, ChallengeKind::ProtectedAction, &otp.to_json())).await.unwrap();
    }

    pub(super) async fn protected_action(a: &DbConn, b: &DbConn, accounts: &Accounts) {
        let (alice, bob) = (&accounts.alice, &accounts.bob);
        let missing = "Protected action token not found";
        let kind = ChallengeKind::ProtectedAction;
        refused(validate_protected_action_otp("123456", &alice.uuid, a).await, missing);
        store_otp(alice, &ProtectedActionData::new("123456".into()), a).await;
        refused(validate_protected_action_otp("123456", &bob.uuid, b).await, missing);
        refused(validate_protected_action_otp("654321", &alice.uuid, b).await, "Token is invalid");
        validate_protected_action_otp("123456", &alice.uuid, b).await.unwrap();
        refused(validate_protected_action_otp("123456", &alice.uuid, a).await, missing);
        refused(validate_protected_action_otp("123456", &alice.uuid, b).await, missing);

        // After the last attempt it stays to tell that
        store_otp(alice, &ProtectedActionData::new("123456".into()), a).await;
        for conn in [a, b, a] {
            refused(validate_protected_action_otp("000000", &alice.uuid, conn).await, "Token is invalid");
        }
        for conn in [b, a] {
            refused(validate_protected_action_otp("123456", &alice.uuid, conn).await, "Token has expired");
        }
        assert!(challenge_data(&store(a), alice, kind).await.is_some());

        // Either side of when it expires
        for (left, valid) in [(20, true), (-1, false)] {
            let mut aged = ProtectedActionData::new("123456".into());
            aged.token_sent -= TimeDelta::seconds(EMAIL_LIFETIME - left);
            store_otp(alice, &aged, a).await;
            let result = validate_protected_action_otp("123456", &alice.uuid, b).await;
            if valid {
                result.unwrap();
            } else {
                refused(result, "Token has expired");
            }
            assert!(challenge_data(&store(a), alice, kind).await.is_none());
        }
    }
}

/// What tools/standalone-baseline/auth-state.test.mjs runs for each database server
#[test]
#[ignore = "needs a process of its own, and a database at DATABASE_URL"]
fn sql_store_on_a_database() {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
        assert!(CONFIG.mail_enabled() && CONFIG.incomplete_2fa_time_limit() > 0);
        let pool = DbPool::from_config().unwrap();
        let (a, b) = (pool.get().await.unwrap(), pool.get().await.unwrap());
        contract(&store(&a), &store(&b), &Accounts::new(&a).await).await;
        checks::totp(&a, &b, &Accounts::new(&a).await).await;
        checks::email(&a, &b, &Accounts::new(&a).await).await;
        checks::protected_action(&a, &b, &Accounts::new(&a).await).await;
        drop((a, b));
    });
}

#[cfg(sqlite)]
#[test]
fn sql_store_on_sqlite() {
    let folder = std::env::temp_dir().join(format!("vaultwarden-auth-state-{}", crate::util::get_uuid()));
    std::fs::create_dir(&folder).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "auth::state::tests::sql_store_on_a_database", "--nocapture"])
        .current_dir(&folder)
        .env_clear()
        .env("DATA_FOLDER", &folder)
        .env("DATABASE_URL", format!("sqlite://{}", folder.join("db.sqlite3").display()))
        // No mail is sent, but it has to be possible for the pending second factors to be recorded
        .envs([("SMTP_HOST", "127.0.0.1"), ("SMTP_FROM", "vaultwarden@example.test")])
        .output()
        .unwrap();
    std::fs::remove_dir_all(folder).unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
