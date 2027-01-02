use chrono::TimeDelta;
use data_encoding::BASE32;
use num_traits::FromPrimitive;
use rocket::{Route, serde::json::Json};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    CONFIG,
    api::{
        ApiResult, EmptyResult, JsonResult, PasswordOrOtpData,
        core::{events::log_user_event_with_memberships, log_event},
    },
    auth::Headers,
    crypto,
    db::{
        DbConn, DbPool,
        models::{
            Device, DeviceType, EventType, Membership, MembershipStatus, MembershipType, OrgPolicyType, Organization,
            OrganizationId, TwoFactor, TwoFactorIncomplete, TwoFactorType, User, UserId,
        },
    },
    error::Error,
    mail,
};

pub mod authenticator;
pub mod duo;
pub mod duo_oidc;
pub mod email;
pub mod protected_actions;
pub mod webauthn;
pub mod yubikey;

fn has_global_duo_credentials() -> bool {
    CONFIG._enable_duo() && CONFIG.duo_host().is_some() && CONFIG.duo_ikey().is_some() && CONFIG.duo_skey().is_some()
}

pub fn is_twofactor_provider_usable(provider_type: &TwoFactorType, provider_data: Option<&str>) -> bool {
    #[derive(Deserialize)]
    struct DuoProviderData {
        host: String,
        ik: String,
        sk: String,
    }

    match provider_type {
        TwoFactorType::Authenticator | TwoFactorType::RecoveryCode => true,
        TwoFactorType::Email => CONFIG._enable_email_2fa(),
        TwoFactorType::Duo | TwoFactorType::OrganizationDuo => {
            provider_data
                .and_then(|raw| serde_json::from_str::<DuoProviderData>(raw).ok())
                .is_some_and(|duo| !duo.host.is_empty() && !duo.ik.is_empty() && !duo.sk.is_empty())
                || has_global_duo_credentials()
        }
        TwoFactorType::YubiKey => {
            CONFIG._enable_yubico() && CONFIG.yubico_client_id().is_some() && CONFIG.yubico_secret_key().is_some()
        }
        TwoFactorType::Webauthn => CONFIG.is_webauthn_2fa_supported(),
        TwoFactorType::Remember => !CONFIG.disable_2fa_remember(),
        TwoFactorType::U2f
        | TwoFactorType::U2fRegisterChallenge
        | TwoFactorType::U2fLoginChallenge
        | TwoFactorType::EmailVerificationChallenge
        | TwoFactorType::WebauthnRegisterChallenge
        | TwoFactorType::WebauthnLoginChallenge
        | TwoFactorType::ProtectedActions => false,
    }
}

pub fn routes() -> Vec<Route> {
    let mut routes = routes![get_twofactor, get_recover, get_device_verification_settings];

    routes.append(&mut authenticator::routes());
    routes.append(&mut duo::routes());
    routes.append(&mut email::routes());
    routes.append(&mut webauthn::routes());
    routes.append(&mut yubikey::routes());
    routes.append(&mut protected_actions::routes());

    routes
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerificationTokenData {
    user_verification_token: String,
}

#[get("/two-factor")]
async fn get_twofactor(headers: Headers, conn: DbConn) -> Json<Value> {
    let twofactors = TwoFactor::find_by_user(&headers.user.uuid, &conn).await;
    let twofactors_json: Vec<Value> = twofactors
        .iter()
        .filter_map(|tf| {
            let provider_type = TwoFactorType::from_i32(tf.atype)?;
            is_twofactor_provider_usable(&provider_type, Some(&tf.data)).then(|| TwoFactor::to_json_provider(tf))
        })
        .collect();

    Json(json!({
        "data": twofactors_json,
        "object": "list",
        "continuationToken": null,
    }))
}

#[post("/two-factor/get-recover", data = "<data>")]
async fn get_recover(data: Json<PasswordOrOtpData>, headers: Headers, conn: DbConn) -> JsonResult {
    let data: PasswordOrOtpData = data.into_inner();
    let mut user = headers.user;

    data.validate(&mut user, &conn).await?;

    Ok(Json(json!({
        "code": user.totp_recover,
        "object": "twoFactorRecover"
    })))
}

async fn generate_recover_code(user: &mut User, conn: &DbConn) {
    if user.totp_recover.is_none() {
        let totp_recover = crypto::encode_random_bytes::<20>(&BASE32);
        user.totp_recover = Some(totp_recover);
        user.save(conn).await.ok();
    }
}

#[derive(Default)]
pub(super) struct FactorRemoval {
    revoked: Vec<(Membership, Option<Organization>)>,
    pub(super) disabled: bool,
    audit_memberships: Vec<Membership>,
}

impl FactorRemoval {
    /// Check the current factor list and any required policies before deleting a provider.
    pub(super) async fn prepare(&mut self, user: &User, removed_types: &[i32], conn: &DbConn) -> EmptyResult {
        if CONFIG.org_events_enabled() {
            self.audit_memberships = Membership::try_find_confirmed_by_user(&user.uuid, conn).await?;
        }
        if TwoFactor::try_find_by_user(&user.uuid, conn)
            .await?
            .iter()
            .all(|factor| removed_types.contains(&factor.atype))
        {
            self.revoked = revoke_2fa_memberships(user, true, conn).await?;
        }
        Device::clear_twofactor_remember_by_user(&user.uuid, conn).await
    }
}

/// Serialize removals for an account so concurrent requests cannot both see another factor.
pub(super) async fn remove_2fa<T>(
    headers: &Headers,
    conn: &DbConn,
    remove: impl AsyncFnOnce(&mut FactorRemoval) -> ApiResult<T>,
) -> ApiResult<T> {
    let (response, effects) = conn
        .transaction(crate::db::RevisionScope::user(&headers.user.uuid), async || {
            Membership::fence_all_of_user(&headers.user.uuid, conn).await?;
            User::lock_factor_removal(&headers.user.uuid, conn).await?;
            let mut effects = FactorRemoval::default();
            let response = remove(&mut effects).await?;
            Ok((response, effects))
        })
        .await
        .map_err(Error::auth_storage)?;
    let user = &headers.user;
    if effects.disabled && CONFIG.org_events_enabled() {
        log_user_event_with_memberships(
            EventType::UserDisabled2fa as i32,
            &user.uuid,
            headers.device.atype,
            None,
            &headers.ip.ip,
            effects.audit_memberships,
            conn,
        )
        .await;
    }
    report_2fa_revocations(user, &user.uuid, headers.device.atype, &headers.ip.ip, effects.revoked, conn).await;
    Ok(response)
}

/// Revokes the user's memberships that the 2FA policy no longer allows. With `accepted_too`, which is for removing the
/// user's last 2FA method, accepted memberships are revoked as well, as in Bitwarden. Otherwise only confirmed ones
/// are: an accepted member still has to set up 2FA before being confirmed.
pub async fn enforce_2fa_policy(
    user: &User,
    act_user_id: &UserId,
    device_type: i32,
    ip: &std::net::IpAddr,
    accepted_too: bool,
    conn: &DbConn,
) -> EmptyResult {
    let revoked = revoke_2fa_memberships(user, accepted_too, conn).await.map_err(Error::auth_storage)?;
    report_2fa_revocations(user, act_user_id, device_type, ip, revoked, conn).await;
    Ok(())
}

async fn revoke_2fa_memberships(
    user: &User,
    accepted_too: bool,
    conn: &DbConn,
) -> ApiResult<Vec<(Membership, Option<Organization>)>> {
    let mut revoked = Vec::new();
    for mut member in
        Membership::find_by_user_and_policy(&user.uuid, OrgPolicyType::TwoFactorAuthentication, conn).await?
    {
        // Policy only applies to non-Owner/non-Admin members who have accepted joining the org.
        if member.atype < MembershipType::Admin && (accepted_too || member.has_status(MembershipStatus::Confirmed)) {
            let org = if CONFIG.mail_enabled() {
                Organization::try_find_by_uuid(&member.org_uuid, conn).await?
            } else {
                None
            };
            member.revoke();
            member.save(conn).await?;
            revoked.push((member, org));
        }
    }
    Ok(revoked)
}

async fn report_2fa_revocations(
    user: &User,
    act_user_id: &UserId,
    device_type: i32,
    ip: &std::net::IpAddr,
    revoked: Vec<(Membership, Option<Organization>)>,
    conn: &DbConn,
) {
    for (member, org) in revoked {
        log_event(
            EventType::OrganizationUserRevokedTwoFactorNonCompliance,
            &member.uuid,
            &member.org_uuid,
            act_user_id,
            device_type,
            ip,
            conn,
        )
        .await;
        if let Some(org) = org
            && let Err(e) = mail::send_2fa_removed_from_org(&user.email, &org.name).await
        {
            error!("Error sending the 2FA policy removal email: {e:#?}");
        }
    }
}

pub async fn enforce_2fa_policy_for_org(
    org_id: &OrganizationId,
    act_user_id: &UserId,
    device_type: i32,
    ip: &std::net::IpAddr,
    conn: &DbConn,
) -> EmptyResult {
    let org = Organization::find_by_uuid(org_id, conn).await.unwrap();
    for member in Membership::find_by_org(org_id, conn).await {
        // As in Bitwarden, accepted and confirmed members lose access, except Owners, Admins and the member enabling
        // the policy.
        if (member.has_status(MembershipStatus::Accepted) || member.has_status(MembershipStatus::Confirmed))
            && member.atype < MembershipType::Admin
            && member.user_uuid != *act_user_id
            && TwoFactor::find_by_user(&member.user_uuid, conn).await.is_empty()
        {
            let mut member = member;
            member.revoke();
            member.save(conn).await?;

            log_event(
                EventType::OrganizationUserRevokedTwoFactorNonCompliance,
                &member.uuid,
                org_id,
                act_user_id,
                device_type,
                ip,
                conn,
            )
            .await;

            if CONFIG.mail_enabled() {
                let user = User::find_by_uuid(&member.user_uuid, conn).await.unwrap();
                if let Err(e) = mail::send_2fa_removed_from_org(&user.email, &org.name).await {
                    error!("Error sending the 2FA policy removal email: {e:#?}");
                }
            }
        }
    }

    Ok(())
}

pub async fn send_incomplete_2fa_notifications(pool: DbPool) {
    debug!("Sending notifications for incomplete 2FA logins");

    if CONFIG.incomplete_2fa_time_limit() == 0 || !CONFIG.mail_enabled() {
        return;
    }

    let Ok(conn) = pool.get().await else {
        error!("Failed to get DB connection in send_incomplete_2fa_notifications()");
        return;
    };

    let now = crate::jobs::now().naive_utc();
    let Some(time_limit) = TimeDelta::try_minutes(i64::from(CONFIG.incomplete_2fa_time_limit())) else {
        error!("Failed to calculate the time limit for sending incomplete 2fa attempts");
        return;
    };
    let Some(time_before) = now.checked_sub_signed(time_limit) else {
        error!("Failed to calculate the timestamp for sending incomplete 2fa attempts");
        return;
    };

    let incomplete_logins = TwoFactorIncomplete::find_logins_before(&time_before, &conn).await;
    for login in incomplete_logins {
        let Some(user) = User::find_by_uuid(&login.user_uuid, &conn).await else {
            error!("User '{}', not found!", login.user_uuid);
            continue;
        };
        info!(
            "User {} did not complete a 2FA login within the configured time limit. IP: {}",
            user.email, login.ip_address
        );
        if !conn.may_continue().await {
            return;
        }
        match mail::send_incomplete_2fa_login(
            &user.email,
            &login.ip_address,
            &login.login_time,
            &login.device_name,
            &DeviceType::from_i32(login.device_type).to_string(),
        )
        .await
        {
            Ok(()) => {
                if let Err(e) = conn.leased(async || login.delete(&conn).await).await {
                    error!("Error deleting incomplete 2FA record: {e:#?}");
                }
            }
            Err(e) => {
                error!("Error sending incomplete 2FA email: {e:#?}");
            }
        }
    }
}

// This function currently is just a dummy and the actual part is not implemented yet.
// This also prevents 404 errors.
//
// See the following Bitwarden PR's regarding this feature.
// https://github.com/bitwarden/clients/pull/2843
// https://github.com/bitwarden/clients/pull/2839
// https://github.com/bitwarden/server/pull/2016
//
// The HTML part is hidden via the CSS patches done via the bw_web_build repo
#[get("/two-factor/get-device-verification-settings")]
fn get_device_verification_settings(_headers: Headers, _conn: DbConn) -> Json<Value> {
    Json(json!({
        "isDeviceVerificationSectionEnabled":false,
        "unknownDeviceVerificationEnabled":false,
        "object":"deviceVerificationSettings"
    }))
}
