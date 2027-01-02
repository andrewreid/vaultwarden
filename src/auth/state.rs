//! The state that an authentication keeps between its steps, and what makes each proof work once.
//! See docs/ha/IAM-03-authentication-state-store.md.
//!
//! What makes an account or a device trusted, such as the factors, the remember tokens, the security stamp and the
//! refresh tokens, isn't in here. It stays in its own rows, which are read each time.

use webauthn_rs::prelude::Passkey;

use crate::{
    api::{ApiResult, EmptyResult},
    auth::ClientIp,
    db::{
        DbConn,
        models::{
            AuthRequest, AuthRequestId, DeviceId, SsoAuth, TwoFactor, TwoFactorDuoContext, TwoFactorIncomplete,
            TwoFactorType, UserId, WebauthnCredential,
        },
    },
    error::Error,
    provider::Capability,
    sso::{OIDCCode, OIDCState},
};

/// What an account can have one pending of each, in a row of `twofactor`
#[derive(Clone, Copy, Debug)]
pub(crate) enum ChallengeKind {
    /// The code of the email second factor. It shares its row with the address, which is a durable setting.
    EmailCode,
    /// The code for an action that needs the user verified, sent by email
    ProtectedAction,
    WebauthnLogin,
    WebauthnRegistration,
}

impl From<ChallengeKind> for TwoFactorType {
    fn from(kind: ChallengeKind) -> Self {
        match kind {
            ChallengeKind::EmailCode => Self::Email,
            ChallengeKind::ProtectedAction => Self::ProtectedActions,
            ChallengeKind::WebauthnLogin => Self::WebauthnLoginChallenge,
            ChallengeKind::WebauthnRegistration => Self::WebauthnRegisterChallenge,
        }
    }
}

/// A `find` returns state without using it up. Except for SSO, which only finds what hasn't expired, the caller checks
/// the age, as it does the owner where the lookup isn't limited to one.
///
/// What returns a `bool` is one conditional write, which is `false` when the state isn't there any more as it was found.
/// Of everyone who found the same state only one gets `true`, also in other processes, and only that one may go on.
pub(crate) trait AuthenticationStateStore: Send + Sync {
    #[allow(dead_code, reason = "pending provider integration")]
    fn capabilities(&self) -> &'static [Capability];

    /// Stores a new authorization.
    fn save_sso(&self, sso_auth: &SsoAuth) -> impl Future<Output = EmptyResult> + Send;
    fn find_sso_by_state(&self, state: &OIDCState) -> impl Future<Output = ApiResult<Option<SsoAuth>>> + Send;
    fn find_sso_by_code(&self, code: &OIDCCode) -> impl Future<Output = ApiResult<Option<SsoAuth>>> + Send;
    /// Stores what the provider answered to one.
    fn answer_sso(&self, sso_auth: &SsoAuth) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Stores the identity that its code was exchanged for.
    fn identify_sso(&self, sso_auth: &SsoAuth) -> impl Future<Output = ApiResult<bool>> + Send;
    fn consume_sso(&self, sso_auth: SsoAuth) -> impl Future<Output = ApiResult<bool>> + Send;

    /// Stores a challenge in place of the one of the same kind that the account had.
    fn save_challenge(&self, challenge: &TwoFactor) -> impl Future<Output = EmptyResult> + Send;
    fn find_challenge(
        &self,
        user_id: &UserId,
        kind: ChallengeKind,
    ) -> impl Future<Output = ApiResult<Option<TwoFactor>>> + Send;
    /// Counts a failed attempt, or uses up a code whose row stays. `seen` is the data that the attempt was checked with.
    fn update_challenge(
        &self,
        challenge: &TwoFactor,
        seen: &str,
        data: &str,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    fn consume_challenge(&self, challenge: TwoFactor) -> impl Future<Output = ApiResult<bool>> + Send;

    /// Records the time step of an accepted code, which has to be later than that of the last one. It is global replay
    /// state, and stays in the row of the factor.
    fn accept_totp_step(&self, factor: &TwoFactor, time_step: i64) -> impl Future<Output = ApiResult<bool>> + Send;

    /// Records that a passkey answered the challenge that was issued at this time, with its new counter. It can't have
    /// answered this or a newer one before.
    fn consume_passkey_challenge(
        &self,
        credential: &WebauthnCredential,
        issued_at: i64,
        passkey: &Passkey,
    ) -> impl Future<Output = ApiResult<bool>> + Send;

    fn save_duo_context(
        &self,
        state: &str,
        user_email: &str,
        nonce: &str,
        ttl: i64,
    ) -> impl Future<Output = EmptyResult> + Send;
    fn find_duo_context(&self, state: &str) -> impl Future<Output = ApiResult<Option<TwoFactorDuoContext>>> + Send;
    fn consume_duo_context(&self, context: &TwoFactorDuoContext) -> impl Future<Output = ApiResult<bool>> + Send;

    /// Stores a new request to log in with another device.
    fn save_auth_request(&self, auth_request: &AuthRequest) -> impl Future<Output = EmptyResult> + Send;
    /// For who asked, who isn't logged in: the caller has to check the access code.
    fn find_auth_request(&self, id: &AuthRequestId) -> impl Future<Output = ApiResult<Option<AuthRequest>>> + Send;
    fn find_auth_request_of_user(
        &self,
        id: &AuthRequestId,
        user_id: &UserId,
    ) -> impl Future<Output = ApiResult<Option<AuthRequest>>> + Send;
    fn auth_requests_of_user(&self, user_id: &UserId) -> impl Future<Output = ApiResult<Vec<AuthRequest>>> + Send;
    /// Stores the answer that the request was approved with. A request is answered once.
    fn approve_auth_request(&self, auth_request: &AuthRequest) -> impl Future<Output = ApiResult<bool>> + Send;
    fn deny_auth_request(&self, auth_request: &AuthRequest) -> impl Future<Output = ApiResult<bool>> + Send;
    fn consume_auth_request(&self, id: &AuthRequestId) -> impl Future<Output = ApiResult<bool>> + Send;

    /// Records that a login passed its first step and waits for the second factor. A pending one keeps its time.
    /// Does nothing if the server doesn't warn about these.
    fn mark_second_factor_pending(
        &self,
        user_id: &UserId,
        device_id: &DeviceId,
        device_name: &str,
        device_type: i32,
        ip: &ClientIp,
    ) -> impl Future<Output = EmptyResult> + Send;
    fn is_second_factor_pending(
        &self,
        user_id: &UserId,
        device_id: &DeviceId,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    fn mark_second_factor_complete(
        &self,
        user_id: &UserId,
        device_id: &DeviceId,
    ) -> impl Future<Output = EmptyResult> + Send;
}

/// The state in the database of the server, where every process that shares the database finds it.
///
/// Lookups and conditional writes return a failure of the database as `Error::auth_storage` classifies it, so that an outage
/// is never taken for state that is absent or used up. A `save` or `mark` leaves that to its caller.
pub(crate) struct SqlAuthenticationStateStore<'a> {
    conn: &'a DbConn,
}

pub(crate) fn store(conn: &DbConn) -> SqlAuthenticationStateStore<'_> {
    SqlAuthenticationStateStore {
        conn,
    }
}

impl SqlAuthenticationStateStore<'_> {
    pub(crate) const CAPABILITIES: &'static [Capability] = &[];
}

impl AuthenticationStateStore for SqlAuthenticationStateStore<'_> {
    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }

    async fn save_sso(&self, sso_auth: &SsoAuth) -> EmptyResult {
        sso_auth.save(self.conn).await
    }

    async fn find_sso_by_state(&self, state: &OIDCState) -> ApiResult<Option<SsoAuth>> {
        SsoAuth::find(state, self.conn).await.map_err(Error::auth_storage)
    }

    async fn find_sso_by_code(&self, code: &OIDCCode) -> ApiResult<Option<SsoAuth>> {
        SsoAuth::find_by_code(code, self.conn).await.map_err(Error::auth_storage)
    }

    async fn answer_sso(&self, sso_auth: &SsoAuth) -> ApiResult<bool> {
        sso_auth.set_code_response(self.conn).await.map_err(Error::auth_storage)
    }

    async fn identify_sso(&self, sso_auth: &SsoAuth) -> ApiResult<bool> {
        sso_auth.set_auth_response(self.conn).await.map_err(Error::auth_storage)
    }

    async fn consume_sso(&self, sso_auth: SsoAuth) -> ApiResult<bool> {
        sso_auth.delete(self.conn).await.map_err(Error::auth_storage)
    }

    async fn save_challenge(&self, challenge: &TwoFactor) -> EmptyResult {
        challenge.save(self.conn).await
    }

    async fn find_challenge(&self, user_id: &UserId, kind: ChallengeKind) -> ApiResult<Option<TwoFactor>> {
        TwoFactor::try_find_by_user_and_type(user_id, kind.into(), self.conn).await.map_err(Error::auth_storage)
    }

    async fn update_challenge(&self, challenge: &TwoFactor, seen: &str, data: &str) -> ApiResult<bool> {
        challenge.replace_data(seen, data, self.conn).await.map_err(Error::auth_storage)
    }

    async fn consume_challenge(&self, challenge: TwoFactor) -> ApiResult<bool> {
        challenge.take(self.conn).await.map_err(Error::auth_storage)
    }

    async fn accept_totp_step(&self, factor: &TwoFactor, time_step: i64) -> ApiResult<bool> {
        factor.use_time_step(time_step, self.conn).await.map_err(Error::auth_storage)
    }

    async fn consume_passkey_challenge(
        &self,
        credential: &WebauthnCredential,
        issued_at: i64,
        passkey: &Passkey,
    ) -> ApiResult<bool> {
        credential.use_challenge(issued_at, passkey, self.conn).await.map_err(Error::auth_storage)
    }

    async fn save_duo_context(&self, state: &str, user_email: &str, nonce: &str, ttl: i64) -> EmptyResult {
        TwoFactorDuoContext::save(state, user_email, nonce, ttl, self.conn).await
    }

    async fn find_duo_context(&self, state: &str) -> ApiResult<Option<TwoFactorDuoContext>> {
        TwoFactorDuoContext::find_by_state(state, self.conn).await.map_err(Error::auth_storage)
    }

    async fn consume_duo_context(&self, context: &TwoFactorDuoContext) -> ApiResult<bool> {
        context.delete(self.conn).await.map_err(Error::auth_storage)
    }

    async fn save_auth_request(&self, auth_request: &AuthRequest) -> EmptyResult {
        auth_request.save(self.conn).await
    }

    async fn find_auth_request(&self, id: &AuthRequestId) -> ApiResult<Option<AuthRequest>> {
        AuthRequest::find_by_uuid(id, self.conn).await.map_err(Error::auth_storage)
    }

    async fn find_auth_request_of_user(&self, id: &AuthRequestId, user_id: &UserId) -> ApiResult<Option<AuthRequest>> {
        AuthRequest::find_by_uuid_and_user(id, user_id, self.conn).await.map_err(Error::auth_storage)
    }

    async fn auth_requests_of_user(&self, user_id: &UserId) -> ApiResult<Vec<AuthRequest>> {
        AuthRequest::find_by_user(user_id, self.conn).await.map_err(Error::auth_storage)
    }

    async fn approve_auth_request(&self, auth_request: &AuthRequest) -> ApiResult<bool> {
        auth_request.approve(self.conn).await.map_err(Error::auth_storage)
    }

    async fn deny_auth_request(&self, auth_request: &AuthRequest) -> ApiResult<bool> {
        auth_request.deny(self.conn).await.map_err(Error::auth_storage)
    }

    async fn consume_auth_request(&self, id: &AuthRequestId) -> ApiResult<bool> {
        AuthRequest::set_authentication_date(id, self.conn).await.map_err(Error::auth_storage)
    }

    async fn mark_second_factor_pending(
        &self,
        user_id: &UserId,
        device_id: &DeviceId,
        device_name: &str,
        device_type: i32,
        ip: &ClientIp,
    ) -> EmptyResult {
        TwoFactorIncomplete::mark_incomplete(user_id, device_id, device_name, device_type, ip, self.conn).await
    }

    async fn is_second_factor_pending(&self, user_id: &UserId, device_id: &DeviceId) -> ApiResult<bool> {
        let pending = TwoFactorIncomplete::find_by_user_and_device(user_id, device_id, self.conn).await;
        pending.map(|pending| pending.is_some()).map_err(Error::auth_storage)
    }

    async fn mark_second_factor_complete(&self, user_id: &UserId, device_id: &DeviceId) -> EmptyResult {
        TwoFactorIncomplete::mark_complete(user_id, device_id, self.conn).await
    }
}

#[cfg(test)]
#[path = "state/tests.rs"]
mod tests;
