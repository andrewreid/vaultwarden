use chrono::{NaiveDateTime, TimeDelta, Utc, naive::serde::ts_seconds};
use rocket::{Route, serde::json::Json};

use crate::{
    CONFIG,
    api::EmptyResult,
    auth::{
        Headers,
        state::{self, AuthenticationStateStore, ChallengeKind},
    },
    crypto,
    db::{
        DbConn,
        models::{TwoFactor, TwoFactorType, UserId},
    },
    error::{Error, MapResult},
    mail,
};

pub fn routes() -> Vec<Route> {
    routes![request_otp, verify_otp]
}

/// Data stored in the TwoFactor table in the db
#[derive(Debug, Serialize, Deserialize)]
pub struct ProtectedActionData {
    /// Token issued to validate the protected action
    pub token: String,
    /// UNIX timestamp of token issue.
    #[serde(with = "ts_seconds")]
    pub token_sent: NaiveDateTime,
    // The total amount of attempts
    pub attempts: u64,
}

impl ProtectedActionData {
    pub fn new(token: String) -> Self {
        Self {
            token,
            token_sent: Utc::now().naive_utc(),
            attempts: 0,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self).unwrap()
    }

    pub fn from_json(string: &str) -> Result<Self, Error> {
        let res: Result<Self, serde_json::Error> = serde_json::from_str(string);
        if let Ok(x) = res {
            Ok(x)
        } else {
            err!("Could not decode ProtectedActionData from string")
        }
    }

    pub fn add_attempt(&mut self) {
        self.attempts = self.attempts.saturating_add(1);
    }

    pub fn time_since_sent(&self) -> TimeDelta {
        Utc::now().naive_utc() - self.token_sent
    }
}

#[post("/accounts/request-otp")]
async fn request_otp(headers: Headers, conn: DbConn) -> EmptyResult {
    if !CONFIG.mail_enabled() {
        err!(
            "Email is disabled for this server. Either enable email or login using your master password instead of login via device."
        );
    }

    let user = headers.user;

    // Only one Protected Action per user is allowed to take place, delete the previous one
    let store = state::store(&conn);
    if let Some(pa) = store.find_challenge(&user.uuid, ChallengeKind::ProtectedAction).await? {
        let pa_data = ProtectedActionData::from_json(&pa.data)?;
        let elapsed = pa_data.time_since_sent().num_seconds();
        let delay = 30;
        if elapsed < delay {
            err!(format!("Please wait {} seconds before requesting another code.", (delay - elapsed)));
        }

        store.consume_challenge(pa).await?;
    }

    let generated_token = crypto::generate_email_token(CONFIG.email_token_size());
    let pa_data = ProtectedActionData::new(generated_token);

    // Uses EmailVerificationChallenge as type to show that it's not verified yet.
    let twofactor = TwoFactor::new(user.uuid, TwoFactorType::ProtectedActions, pa_data.to_json());
    store.save_challenge(&twofactor).await?;

    mail::send_protected_action_token(&user.email, &pa_data.token).await?;

    Ok(())
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ProtectedActionVerify {
    #[serde(rename = "OTP", alias = "otp")]
    otp: String,
}

#[post("/accounts/verify-otp", data = "<data>")]
async fn verify_otp(data: Json<ProtectedActionVerify>, headers: Headers, conn: DbConn) -> EmptyResult {
    if !CONFIG.mail_enabled() {
        err!(
            "Email is disabled for this server. Either enable email or login using your master password instead of login via device."
        );
    }

    let user = headers.user;
    let data: ProtectedActionVerify = data.into_inner();

    validate_protected_action_otp(&data.otp, &user.uuid, &conn).await
}

pub async fn validate_protected_action_otp(otp: &str, user_id: &UserId, conn: &DbConn) -> EmptyResult {
    let store = state::store(conn);
    let pa = store
        .find_challenge(user_id, ChallengeKind::ProtectedAction)
        .await?
        .map_res("Protected action token not found, try sending the code again or restart the process")?;
    let mut pa_data = ProtectedActionData::from_json(&pa.data)?;

    // Fail after x attempts if the token has been used too many times.
    // Don't delete it, as we use it to keep track of attempts.
    if pa_data.attempts >= u64::from(CONFIG.email_attempts_limit()) {
        err!("Token has expired")
    }

    // Check if the token has expired (Using the email 2fa expiration time)
    let max_time = i64::from(CONFIG.email_expiration_time());
    if pa_data.time_since_sent().num_seconds() > max_time {
        store.consume_challenge(pa).await?;
        err!("Token has expired")
    }

    if !crypto::ct_eq(&pa_data.token, otp) {
        pa_data.add_attempt();
        store.update_challenge(&pa, &pa.data, &pa_data.to_json()).await?;
        err!("Token is invalid")
    }

    // It can have been used, or another attempt counted, since it was found
    if !store.consume_challenge(pa).await? {
        err!("Protected action token not found, try sending the code again or restart the process")
    }

    Ok(())
}
