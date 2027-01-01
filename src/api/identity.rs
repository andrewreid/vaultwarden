use chrono::{NaiveDateTime, Utc};
use num_traits::FromPrimitive;
use rocket::{
    Route,
    form::{Form, FromForm},
    http::{Accept, Cookie, CookieJar, MediaType, SameSite},
    response::Redirect,
    serde::json::Json,
};
use serde_json::Value;

use crate::{
    CONFIG,
    api::{
        ApiResult, EmptyResult, JsonResult,
        core::{
            accounts::{PreloginData, RegisterData, prelogin, register},
            log_user_event,
            two_factor::{
                authenticator, duo_oidc, email, enforce_2fa_policy, is_twofactor_provider_usable, webauthn, yubikey,
            },
            webauthn_login,
        },
        identity_master_password_policy,
        push::register_push_device,
    },
    auth,
    auth::{
        AuthMethod, ClientHeaders, ClientIp, Secure, generate_organization_api_key_login_claims,
        state::{self, AuthenticationStateStore},
    },
    crypto,
    db::{
        DbConn,
        models::{
            AuthRequestId, Device, DeviceId, DeviceType, EventType, Invitation, OIDCAuthenticatedUser,
            OIDCCodeResponseError, OrgApiKeyId, OrganizationApiKey, OrganizationId, SendId, SsoUser, TwoFactor,
            TwoFactorType, User, UserId, WebauthnCredential,
        },
    },
    error::{Error, MapResult},
    mail, sso,
    sso::{OIDCCode, OIDCCodeChallenge, OIDCCodeVerifier, OIDCState},
    util,
};

pub fn routes() -> Vec<Route> {
    routes![
        login,
        post_prelogin,
        prelogin_password,
        register_verification_email,
        register_verification_email_clicked,
        register_finish,
        prevalidate,
        get_webauthn_login_assertion_options,
        authorize,
        oidcsignin,
        oidcsignin_error
    ]
}

#[post("/connect/token", data = "<data>")]
async fn login(data: Form<ConnectData>, client_header: ClientHeaders, conn: DbConn) -> JsonResult {
    let data: ConnectData = data.into_inner();

    let mut user_id: Option<UserId> = None;

    let proof = match data.grant_type.as_ref() {
        "refresh_token" => {
            check_is_some(data.refresh_token.as_ref(), "refresh_token cannot be blank")?;
            verify_refresh_login(data, &conn, &client_header.ip).await
        }
        "password" | "webauthn" if CONFIG.sso_enabled() && CONFIG.sso_only() => err!("SSO sign-in is required"),
        "password" => {
            check_is_some(data.client_id.as_ref(), "client_id cannot be blank")?;
            check_is_some(data.password.as_ref(), "password cannot be blank")?;
            check_is_some(data.scope.as_ref(), "scope cannot be blank")?;
            check_is_some(data.username.as_ref(), "username cannot be blank")?;

            check_is_some(data.device_identifier.as_ref(), "device_identifier cannot be blank")?;
            check_is_some(data.device_name.as_ref(), "device_name cannot be blank")?;
            check_is_some(data.device_type.as_ref(), "device_type cannot be blank")?;

            verify_password_login(data, &mut user_id, &conn, &client_header).await
        }
        "client_credentials" => {
            check_is_some(data.client_id.as_ref(), "client_id cannot be blank")?;
            check_is_some(data.client_secret.as_ref(), "client_secret cannot be blank")?;
            check_is_some(data.scope.as_ref(), "scope cannot be blank")?;

            verify_api_key_login(data, &mut user_id, &conn, &client_header).await
        }
        "authorization_code" if CONFIG.sso_enabled() => {
            check_is_some(data.client_id.as_ref(), "client_id cannot be blank")?;
            check_is_some(data.code.as_ref(), "code cannot be blank")?;
            check_is_some(data.code_verifier.as_ref(), "code verifier cannot be blank")?;

            check_is_some(data.device_identifier.as_ref(), "device_identifier cannot be blank")?;
            check_is_some(data.device_name.as_ref(), "device_name cannot be blank")?;
            check_is_some(data.device_type.as_ref(), "device_type cannot be blank")?;

            verify_sso_login(data, &mut user_id, &conn, &client_header).await
        }
        "authorization_code" => err!("SSO sign-in is not available"),
        "webauthn" => {
            check_is_some(data.client_id.as_ref(), "client_id cannot be blank")?;
            check_is_some(data.token.as_ref(), "token cannot be blank")?;
            check_is_some(data.device_response.as_ref(), "deviceResponse cannot be blank")?;
            check_is_some(data.scope.as_ref(), "scope cannot be blank")?;

            check_is_some(data.device_identifier.as_ref(), "device_identifier cannot be blank")?;
            check_is_some(data.device_name.as_ref(), "device_name cannot be blank")?;
            check_is_some(data.device_type.as_ref(), "device_type cannot be blank")?;

            verify_passkey_login(data, &mut user_id, &conn, &client_header).await
        }
        "send_access" => {
            crate::ratelimit::check_limit_unauthenticated(&client_header.ip.ip)?;
            check_is_some(data.client_id.as_ref(), "client_id cannot be blank")?;
            check_is_some(data.send_id.as_ref(), "send_id cannot be blank")?;

            let tokens = auth::SendTokens::generate_tokens(
                data.send_id.as_ref().unwrap(),
                data.password_hash_b64,
                data.email.map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()),
                data.otp,
                &client_header.ip,
                &conn,
            )
            .await
            .map_err(Error::auth_storage)?;
            return Ok(Json(tokens.to_json()));
        }
        t => err!("Invalid type", t.escape_debug().to_string()),
    };

    let login_result = match proof {
        Ok(proof) => issue_session(proof, &conn, &client_header.ip).await,
        Err(err) => Err(err),
    };

    if let Some(user_id) = user_id {
        match &login_result {
            Ok(_) => {
                log_user_event(
                    EventType::UserLoggedIn,
                    &user_id,
                    client_header.device_type,
                    &client_header.ip.ip,
                    &conn,
                )
                .await;
            }
            Err(e) => {
                if let Some(ev) = e.get_event() {
                    log_user_event(ev.event, &user_id, client_header.device_type, &client_header.ip.ip, &conn).await;
                }
            }
        }
    }

    login_result.map_err(Error::auth_storage)
}

// Clients log out on 400 invalid_grant, so a provider outage keeps its 5xx code.
// The provider details only go to the log, the client gets a generic message.
fn refresh_failed<T>(err: &Error) -> ApiResult<T> {
    if err.is_server_error() {
        err_code!("Unable to refresh login credentials, try again later", format!("{err:?}"), err.get_code())
    }
    err_json!(json!({"error": "invalid_grant"}), format!("Unable to refresh login credentials: {}", err.message()))
}

async fn verify_refresh_login(data: ConnectData, conn: &DbConn, ip: &ClientIp) -> ApiResult<IdentityProof> {
    // When a refresh token is invalid or missing we need to respond with an HTTP BadRequest (400)
    // It also needs to return a json which holds at least a key `error` with the value `invalid_grant`
    // See the link below for details
    // https://github.com/bitwarden/clients/blob/2ee158e720a5e7dbe3641caf80b569e97a1dd91b/libs/common/src/services/api.service.ts#L1786-L1797

    let Some(refresh_token) = data.refresh_token else {
        err_json!(json!({"error": "invalid_grant"}), "Missing refresh_token")
    };

    // ---
    // Disabled this variable, it was used to generate the JWT
    // Because this might get used in the future, and is add by the Bitwarden Server, lets keep it, but then commented out
    // See: https://github.com/dani-garcia/vaultwarden/issues/4156
    // ---
    // let members = Membership::find_confirmed_by_user(&user.uuid, conn).await;
    match auth::verify_refresh(ip, &refresh_token, conn).await {
        Err(err) => refresh_failed(&Error::auth_storage(err)),
        Ok(verified) => Ok(IdentityProof::refresh(verified, data.client_id)),
    }
}

// After exchanging the code we need to check first if 2FA is needed before continuing
async fn verify_sso_login(
    data: ConnectData,
    user_id: &mut Option<UserId>,
    conn: &DbConn,
    client_header: &ClientHeaders,
) -> ApiResult<IdentityProof> {
    let ip = &client_header.ip;
    AuthMethod::Sso.check_scope(data.scope.as_ref())?;

    // Ratelimit the login
    crate::ratelimit::check_limit_login(&ip.ip)?;

    let (code, code_verifier) = match (data.code.as_ref(), data.code_verifier.as_ref()) {
        (None, _) => err!(
            "Got no code in OIDC data",
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        ),
        (_, None) => err!(
            "Got no code verifier in OIDC data",
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        ),
        (Some(code), Some(code_verifier)) => (code, code_verifier.clone()),
    };

    let (sso_auth, user_infos) = sso::exchange_code(code, code_verifier, conn).await?;
    let user_with_sso = match SsoUser::find_by_identifier(&user_infos.identifier, conn).await? {
        None => match SsoUser::try_find_by_mail(&user_infos.email, conn).await? {
            None => None,
            Some((user, Some(_))) => {
                error!(
                    "Login failure ({}), existing SSO user ({}) with same email ({})",
                    user_infos.identifier, user.uuid, user.email
                );
                err_silent!(
                    "Existing SSO user with same email",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                )
            }
            Some((user, None))
                if user.private_key.is_none()
                    && !CONFIG.sso_signups_allowed()
                    && !CONFIG.is_email_domain_allowed(&user.email)
                    && !CONFIG.mail_enabled()
                    && Invitation::try_find_by_mail(&user.email, conn).await?.is_none() =>
            {
                error!(
                    "Login failure ({}), no invitation with email ({}) was found",
                    user_infos.identifier, user.email
                );
                err_silent!(
                    "Missing invitation",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                )
            }
            Some((user, None)) if user.private_key.is_some() && !CONFIG.sso_signups_match_email() => {
                error!(
                    "Login failure ({}), existing non SSO user ({}) with same email ({}) and association is disabled",
                    user_infos.identifier, user.uuid, user.email
                );
                err_silent!(
                    "Existing non SSO user with same email",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                )
            }
            Some((user, None)) => match user_infos.email_verified {
                None if !CONFIG.sso_allow_unknown_email_verification() => {
                    error!(
                        "Login failure ({}), existing non SSO user ({}) with same email ({}) and email verification status is unknown",
                        user_infos.identifier, user.uuid, user.email
                    );
                    err_silent!(
                        "Email verification status is unknown",
                        ErrorEvent {
                            event: EventType::UserFailedLogIn
                        }
                    )
                }
                Some(false) => {
                    error!(
                        "Login failure ({}), existing non SSO user ({}) with same email ({}) and email is not verified",
                        user_infos.identifier, user.uuid, user.email
                    );
                    err_silent!(
                        "Email is not verified by the SSO provider",
                        ErrorEvent {
                            event: EventType::UserFailedLogIn
                        }
                    )
                }
                _ => Some((user, None)),
            },
        },
        Some((user, sso_user)) => Some((user, Some(sso_user))),
    };

    let now = Utc::now().naive_utc();
    // Will trigger 2FA flow if needed
    let (user, device, second_factor, sso_user) = match user_with_sso {
        None => {
            if !CONFIG.is_sso_signup_allowed(&user_infos.email) {
                if CONFIG.signups_domains_whitelist().is_empty() {
                    err!(
                        "Signups are disabled. You will need an invitation",
                        ErrorEvent {
                            event: EventType::UserFailedLogIn
                        }
                    );
                }
                err!(
                    "Email domain not allowed",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                );
            }

            match user_infos.email_verified {
                None if !CONFIG.sso_allow_unknown_email_verification() => err!(
                    "Your provider does not send email verification status.\n\
                    You will need to change the server configuration (check `SSO_ALLOW_UNKNOWN_EMAIL_VERIFICATION`) to log in.",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                ),
                Some(false) => err!(
                    "You need to verify your email with your provider before you can log in",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn
                    }
                ),
                _ => (),
            }

            let mut user = User::new(&user_infos.email, user_infos.user_name.clone());
            // Before saving, so that a client that can't log in doesn't create the account
            check_client_version(&user, client_header)?;
            user.verified_at = Some(now);
            user.save(conn).await?;

            let device = get_device(&data, conn, &user).await?;

            (user, device, SecondFactorProof::default(), None)
        }
        Some((user, _)) if !user.enabled => {
            // Set in both arms, not only after the match, so that their failed logins are logged
            *user_id = Some(user.uuid.clone());
            err!(
                "This user has been disabled",
                format!("IP: {}. Username: {}.", ip.ip, user.email),
                ErrorEvent {
                    event: EventType::UserFailedLogIn
                }
            )
        }
        Some((mut user, sso_user)) => {
            *user_id = Some(user.uuid.clone());
            check_client_version(&user, client_header)?;

            let mut device = get_device(&data, conn, &user).await?;

            let second_factor = twofactor_auth(&mut user, &data, &mut device, ip, conn).await?;

            if user.private_key.is_none() {
                // User was invited a stub was created
                user.verified_at = Some(now);
                if let Some(ref user_name) = user_infos.user_name {
                    user.name = user_name.clone();
                }

                user.save(conn).await?;
            }

            if user.email != user_infos.email {
                if CONFIG.mail_enabled() {
                    mail::send_sso_change_email(&user_infos.email).await?;
                }
                info!("User {} email changed in SSO provider from {} to {}", user.uuid, user.email, user_infos.email);
            }

            (user, device, second_factor, sso_user)
        }
    };

    // Set the user_uuid here to be passed back used for event logging.
    *user_id = Some(user.uuid.clone());

    let expires_at = sso_auth.created_at.and_utc().timestamp() + sso::SSO_AUTH_EXPIRATION.num_seconds();
    sso::redeem(&user, sso_user, sso_auth, &user_infos.identifier, conn).await?;

    Ok(IdentityProof::device(
        user,
        device,
        data.client_id,
        ProofMethod::Oidc(user_infos),
        Some(expires_at),
        second_factor,
    ))
}

async fn verify_password_login(
    data: ConnectData,
    user_id: &mut Option<UserId>,
    conn: &DbConn,
    client_header: &ClientHeaders,
) -> ApiResult<IdentityProof> {
    let ip = &client_header.ip;
    // Validate scope
    AuthMethod::Password.check_scope(data.scope.as_ref())?;

    // Ratelimit the login
    crate::ratelimit::check_limit_login(&ip.ip)?;

    // Get the user
    let username = data.username.as_ref().unwrap().trim();
    let log_username = username.escape_debug();
    let user = if username.contains('\0') {
        None
    } else {
        User::try_find_by_mail(username, conn).await?
    };
    let Some(mut user) = user else {
        err!("Username or password is incorrect. Try again", format!("IP: {}. Username: {log_username}.", ip.ip))
    };

    // Set the user_id here to be passed back used for event logging.
    *user_id = Some(user.uuid.clone());

    let password = data.password.as_ref().unwrap();

    // If we get an auth request, we don't check the user's password, but the access code of the auth request
    let (method, expires_at) = if let Some(ref auth_request_id) = data.auth_request {
        let auth_request = if auth_request_id.fits_storage() {
            state::store(conn).find_auth_request_of_user(auth_request_id, &user.uuid).await?
        } else {
            None
        };
        let Some(auth_request) = auth_request else {
            err!(
                "Auth request not found. Try again.",
                format!("IP: {}. Username: {log_username}.", ip.ip),
                ErrorEvent {
                    event: EventType::UserFailedLogIn,
                }
            )
        };

        let expiration_time = auth_request.creation_date + chrono::Duration::minutes(5);
        let request_expired = Utc::now().naive_utc() >= expiration_time;

        if auth_request.user_uuid != user.uuid
            || !auth_request.approved.unwrap_or(false)
            || auth_request.authentication_date.is_some()
            || request_expired
            || ip.ip.to_string() != auth_request.request_ip
            || !auth_request.check_access_code(password)
        {
            err!(
                "Username or access code is incorrect. Try again",
                format!("IP: {}. Username: {log_username}.", ip.ip),
                ErrorEvent {
                    event: EventType::UserFailedLogIn,
                }
            )
        }
        (ProofMethod::DeviceApproval, Some(expiration_time.and_utc().timestamp()))
    } else {
        if !user.check_valid_password(password) {
            err!(
                "Username or password is incorrect. Try again",
                format!("IP: {}. Username: {log_username}.", ip.ip),
                ErrorEvent {
                    event: EventType::UserFailedLogIn,
                }
            )
        }
        (ProofMethod::Password, None)
    };

    // Check if the user is disabled
    if !user.enabled {
        err!(
            "This user has been disabled",
            format!("IP: {}. Username: {log_username}.", ip.ip),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    check_client_version(&user, client_header)?;

    // Change the KDF Iterations (only when not logging in with an auth request)
    if data.auth_request.is_none() {
        user.check_persist_kdf_upgrade(password, conn).await?;
    }

    if user.verified_at.is_none() && CONFIG.mail_enabled() && CONFIG.signups_verify() {
        resend_verify_email(&mut user, conn).await;

        // We still want the login to fail until they actually verified the email address
        err!(
            "Please verify your email before trying again.",
            format!("IP: {}. Username: {log_username}.", ip.ip),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    let mut device = get_device(&data, conn, &user).await?;

    let second_factor = twofactor_auth(&mut user, &data, &mut device, ip, conn).await?;

    // Like upstream, an auth request can be used for one login only. Marked after 2FA so a 2FA prompt doesn't use it up.
    if let Some(ref auth_request_id) = data.auth_request
        && !state::store(conn).consume_auth_request(auth_request_id).await?
    {
        err!(
            "Username or access code is incorrect. Try again",
            format!("IP: {}. Username: {log_username}.", ip.ip),
            ErrorEvent {
                event: EventType::UserFailedLogIn,
            }
        )
    }

    Ok(IdentityProof::device(user, device, data.client_id, method, expires_at, second_factor))
}

/// Ref: <https://github.com/bitwarden/server/blob/341acc9d3d8988cec8fe05debfa6d557cf5ab749/src/Identity/IdentityServer/RequestValidators/TwoFactorAuthenticationValidator.cs#L50-L53>
async fn verify_passkey_login(
    data: ConnectData,
    user_id: &mut Option<UserId>,
    conn: &DbConn,
    client_header: &ClientHeaders,
) -> ApiResult<IdentityProof> {
    let ip = &client_header.ip;
    AuthMethod::Webauthn.check_scope(data.scope.as_ref())?;
    crate::ratelimit::check_limit_login(&ip.ip)?;
    if !webauthn_login::passkey_login_available() {
        err!("Passkey login is not available")
    }

    let (mut user, credential, expires_at) = webauthn_login::assert_login(
        data.token.as_deref().unwrap_or_default(),
        data.device_response.as_deref().unwrap_or_default(),
        &ip.ip,
        conn,
    )
    .await?;

    // For the event log, only now that the assertion is verified
    *user_id = Some(user.uuid.clone());
    let log_username = user.email.escape_debug();

    if !user.enabled {
        err!(
            "This user has been disabled",
            format!("IP: {}. Username: {log_username}.", ip.ip),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    check_client_version(&user, client_header)?;

    if user.verified_at.is_none() && CONFIG.mail_enabled() && CONFIG.signups_verify() {
        resend_verify_email(&mut user, conn).await;

        err!(
            "Please verify your email before trying again.",
            format!("IP: {}. Username: {}.", ip.ip, user.email.escape_debug()),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    let device = get_device(&data, conn, &user).await?;

    // The authenticator's user verification replaces two-step login, but an organization's two-step login policy still
    // applies, as for passwords
    if TwoFactor::try_find_by_user(&user.uuid, conn).await?.is_empty() {
        enforce_2fa_policy(&user, &user.uuid, device.atype, &ip.ip, false, conn).await?;
    }

    Ok(IdentityProof::device(
        user,
        device,
        data.client_id,
        ProofMethod::Passkey(credential),
        Some(expires_at),
        SecondFactorProof::default(),
    ))
}

/// For a login refused because the email isn't verified yet: sends another verification email, at most once per
/// `SIGNUPS_VERIFY_RESEND_TIME` and `SIGNUPS_VERIFY_RESEND_LIMIT` times in all (0 for no limit).
async fn resend_verify_email(user: &mut User, conn: &DbConn) {
    let now = Utc::now().naive_utc();
    if user
        .last_verifying_at
        .is_none_or(|d| now.signed_duration_since(d).num_seconds() > i64::from(CONFIG.signups_verify_resend_time()))
    {
        let resend_limit = i32::from(CONFIG.signups_verify_resend_limit());
        if resend_limit == 0 || user.login_verify_count < resend_limit {
            user.last_verifying_at = Some(now);
            user.login_verify_count += 1;

            if let Err(e) = user.save(conn).await {
                error!("Error updating user: {e:#?}");
            }

            if let Err(e) = mail::send_verify_email(&user.email, &user.uuid).await {
                error!("Error auto-sending email verification email: {e:#?}");
            }
        }
    }
}

/// Like upstream's `ClientVersionValidator`, every login needs the `Bitwarden-Client-Version` header, and a V2 account
/// ([`User::has_v2_encryption`]) a client of at least 2026.10.1 (2026.10.2 for the desktop app). Called right after the
/// credentials are checked, like upstream, so that it doesn't tell anyone else which accounts are V2.
///
/// Ref: <https://github.com/bitwarden/server/blob/15c94ac58bf361a162381749c146d254a21b2098/src/Identity/IdentityServer/RequestValidators/ClientVersionValidator.cs#L33-L79>
/// Ref: <https://github.com/bitwarden/server/blob/15c94ac58bf361a162381749c146d254a21b2098/src/Core/KeyManagement/Constants.cs#L5-L6>
fn check_client_version(user: &User, client_header: &ClientHeaders) -> EmptyResult {
    let Some((error, description)) = client_version_error(
        user.has_v2_encryption(),
        client_header.client_version.as_ref(),
        client_header.device_type,
    ) else {
        return Ok(());
    };
    Err(Error::from((
        // Escaped: on a first SSO login the email comes from the provider and isn't validated yet
        format!("IP: {}. Username: {}. {error}", client_header.ip.ip, user.email.escape_debug()),
        json!({
            "error": error,
            "error_description": description,
            "ErrorModel": { "Message": description, "Object": "error" },
        }),
    ))
    .with_event(crate::error::ErrorEvent {
        event: EventType::UserFailedLogIn,
    }))
}

/// The error id and message of [`check_client_version`], `None` when the client may log in.
fn client_version_error(
    is_v2: bool,
    client_version: Option<&semver::Version>,
    device_type: i32,
) -> Option<(&'static str, &'static str)> {
    const MIN_V2_CLIENT: semver::Version = semver::Version::new(2026, 10, 1);
    const MIN_V2_DESKTOP_CLIENT: semver::Version = semver::Version::new(2026, 10, 2);

    let Some(version) = client_version else {
        return Some((
            "version_header_missing",
            "No client version header found, required to prevent encryption errors. Please confirm your client is supplying the header: \"Bitwarden-Client-Version\"",
        ));
    };
    if !is_v2 {
        return None;
    }
    // Upstream's desktop device types
    // Ref: <https://github.com/bitwarden/server/blob/15c94ac58bf361a162381749c146d254a21b2098/src/Libraries/Clients/DeviceTypes.cs#L14-L20>
    let is_desktop = matches!(
        DeviceType::from_i32(device_type),
        DeviceType::WindowsDesktop | DeviceType::MacOsDesktop | DeviceType::LinuxDesktop | DeviceType::Uwp
    );
    let min_version = if is_desktop {
        &MIN_V2_DESKTOP_CLIENT
    } else {
        &MIN_V2_CLIENT
    };
    (version < min_version).then_some(("invalid_client_version", "Please update your app to continue using Bitwarden"))
}

// Notify the user that a new device logged in.
//
// When `require_device_email` is enabled this stays awaited, so a failure to send
// the notification aborts the login. When it is disabled (the default) the email
// is best-effort and is spawned onto a background task, so a slow SMTP server can
// no longer block (and thereby time out) the login response. See #5856.
async fn send_new_device_email(
    user: &User,
    device: &Device,
    now: NaiveDateTime,
    ip: &ClientIp,
    required: bool,
) -> EmptyResult {
    if required {
        if let Err(e) =
            mail::send_new_device_logged_in(&user.email, &ip.ip.to_string(), &now, &device.name, device.atype).await
        {
            if e.is_server_error() {
                return Err(e);
            }
            error!("Error sending new device email: {e:#?}");
            err!(
                "Could not send login notification email. Please contact your administrator.",
                ErrorEvent {
                    event: EventType::UserFailedLogIn
                }
            )
        }
    } else {
        let address = user.email.clone();
        let ip = ip.ip.to_string();
        let device_name = device.name.clone();
        let device_type = device.atype;
        tokio::task::spawn(async move {
            if let Err(e) = mail::send_new_device_logged_in(&address, &ip, &now, &device_name, device_type).await {
                error!("Error sending new device email: {e:#?}");
            }
        });
    }

    Ok(())
}

// Deliver required mail before marking the device as seen. Best-effort mail waits for the save and response reads.
async fn finish_device_login<T>(
    user: &User,
    device: &mut Device,
    ip: &ClientIp,
    conn: &DbConn,
    read_response_data: impl AsyncFnOnce(&Device) -> ApiResult<T>,
) -> ApiResult<T> {
    let notify = CONFIG.mail_enabled() && device.is_new();
    if notify && CONFIG.require_device_email() {
        let response_data = read_response_data(device).await?;
        send_new_device_email(user, device, Utc::now().naive_utc(), ip, true).await?;
        device.save(true, conn).await?;
        return Ok(response_data);
    }

    device.save(true, conn).await?;
    let response_data = read_response_data(device).await?;
    if notify {
        send_new_device_email(user, device, Utc::now().naive_utc(), ip, false).await?;
    }
    Ok(response_data)
}

// Proofs stay inside this request. A user proof identifies the account by user.uuid, and the
// organization variant identifies the organization and its API key by their stored IDs.
enum IdentityProof {
    Device(Box<DeviceProof>),
    OrganizationApiKey {
        organization_id: OrganizationId,
        key_id: OrgApiKeyId,
    },
}

struct DeviceProof {
    user: User,
    device: Device,
    client_id: Option<String>,
    method: ProofMethod,
    #[allow(dead_code, reason = "pending policy integration")]
    expires_at: Option<i64>,
    second_factor: SecondFactorProof,
}

// The variant identifies the primary proof and carries any data still needed to issue the existing response.
enum ProofMethod {
    Password,
    DeviceApproval,
    Passkey(WebauthnCredential),
    Oidc(OIDCAuthenticatedUser),
    UserApiKey,
    Refresh(auth::RefreshSession),
}

#[derive(Default)]
enum SecondFactorAssurance {
    #[default]
    NotUsed,
    Verified(#[allow(dead_code, reason = "pending policy integration")] TwoFactorType),
    NotReevaluated,
}

#[derive(Default)]
struct SecondFactorProof {
    #[allow(dead_code, reason = "pending policy integration")]
    assurance: SecondFactorAssurance,
    expires_at: Option<i64>,
    remember_token: Option<String>,
}

impl SecondFactorProof {
    fn verified(method: TwoFactorType, expires_at: Option<i64>, remember_token: Option<String>) -> Self {
        Self {
            assurance: SecondFactorAssurance::Verified(method),
            expires_at,
            remember_token,
        }
    }
}

impl IdentityProof {
    fn refresh(verified: auth::VerifiedRefresh, client_id: Option<String>) -> Self {
        Self::device(
            verified.user,
            verified.device,
            client_id,
            ProofMethod::Refresh(verified.session),
            Some(verified.expires_at),
            SecondFactorProof {
                assurance: SecondFactorAssurance::NotReevaluated,
                ..SecondFactorProof::default()
            },
        )
    }

    fn device(
        user: User,
        device: Device,
        client_id: Option<String>,
        method: ProofMethod,
        expires_at: Option<i64>,
        second_factor: SecondFactorProof,
    ) -> Self {
        let expires_at = expires_at.into_iter().chain(second_factor.expires_at).min();
        Self::Device(Box::new(DeviceProof {
            user,
            device,
            client_id,
            method,
            expires_at,
            second_factor,
        }))
    }
}

async fn issue_session(proof: IdentityProof, conn: &DbConn, ip: &ClientIp) -> JsonResult {
    let DeviceProof {
        user,
        mut device,
        client_id,
        method,
        second_factor,
        ..
    } = match proof {
        IdentityProof::Device(proof) => *proof,
        IdentityProof::OrganizationApiKey {
            organization_id,
            key_id,
        } => return issue_organization_api_key(organization_id, key_id),
    };
    let (auth_tokens, sso_login, passkey) = match method {
        ProofMethod::UserApiKey => return issue_user_api_key(user, device, client_id, conn, ip).await,
        ProofMethod::Refresh(session) => {
            let auth_tokens = match session {
                auth::RefreshSession::Provider(provider) => match provider.issue(&device, &user, client_id) {
                    Ok(tokens) => tokens,
                    Err(err) => return refresh_failed(&err),
                },
                auth::RefreshSession::Native(method) => auth::AuthTokens::new(&device, &user, method.into(), client_id),
            };
            // Save to update `device.updated_at` to track usage and toggle new status
            device.save(true, conn).await?;
            return Ok(Json(json!({
                "refresh_token": auth_tokens.refresh_token(),
                "access_token": auth_tokens.access_token(),
                "expires_in": auth_tokens.expires_in(),
                "token_type": "Bearer",
                "scope": auth_tokens.scope(),
            })));
        }
        ProofMethod::Password | ProofMethod::DeviceApproval => {
            (auth::AuthTokens::new(&device, &user, AuthMethod::Password, client_id), false, None)
        }
        ProofMethod::Passkey(credential) => {
            (auth::AuthTokens::new(&device, &user, AuthMethod::Webauthn, client_id), false, Some(credential))
        }
        ProofMethod::Oidc(provider) => (
            sso::create_auth_tokens(
                &device,
                &user,
                client_id,
                provider.refresh_token,
                provider.access_token,
                provider.expires_in,
            )?,
            true,
            None,
        ),
    };

    let mut result =
        authenticated_response(&user, &mut device, auth_tokens, second_factor.remember_token, conn, ip, sso_login)
            .await?;
    if let Some(prf_option) = passkey.and_then(|credential| credential.to_login_prf_option()) {
        result.0["UserDecryptionOptions"]["WebAuthnPrfOption"] = prf_option;
    }
    Ok(result)
}

async fn authenticated_response(
    user: &User,
    device: &mut Device,
    auth_tokens: auth::AuthTokens,
    twofactor_token: Option<String>,
    conn: &DbConn,
    ip: &ClientIp,
    sso_login: bool,
) -> JsonResult {
    // register push device
    if !device.is_new() {
        // Registering the device for push is best-effort: a failure talking to the
        // push relay/identity server must not turn a successful authentication into
        // an error (see #7371). This mirrors the new-device email handling above.
        if let Err(e) = register_push_device(device, conn).await {
            error!("An error occurred while registering the device for push notifications: {e}");
        }
    }

    let (master_password_policy, user_decryption_options, account_keys) =
        finish_device_login(user, device, ip, conn, async |device| {
            let master_password_policy = identity_master_password_policy(user, conn).await?;
            let user_decryption_options =
                super::user_decryption::build_token_user_decryption_options(user, device, sso_login, conn).await?;
            let account_keys = user.try_account_keys_json(conn).await?;
            Ok((master_password_policy, user_decryption_options, account_keys))
        })
        .await?;

    let mut result = json!({
        "access_token": auth_tokens.access_token(),
        "expires_in": auth_tokens.expires_in(),
        "token_type": "Bearer",
        "refresh_token": auth_tokens.refresh_token(),
        "PrivateKey": user.private_key,
        "Kdf": user.client_kdf_type,
        "KdfIterations": user.client_kdf_iter,
        "KdfMemory": user.client_kdf_memory,
        "KdfParallelism": user.client_kdf_parallelism,
        "ForcePasswordReset": false,
        "MasterPasswordPolicy": master_password_policy,
        "scope": auth_tokens.scope(),
        "AccountKeys": account_keys,
        "UserDecryptionOptions": user_decryption_options,
    });

    if !user.akey.is_empty() {
        result["Key"] = Value::String(user.akey.clone());
    }

    if let Some(token) = twofactor_token {
        result["TwoFactorToken"] = Value::String(token);
    }

    info!("User {} logged in successfully. IP: {}", user.email, ip.ip);
    Ok(Json(result))
}

async fn verify_api_key_login(
    data: ConnectData,
    user_id: &mut Option<UserId>,
    conn: &DbConn,
    client_header: &ClientHeaders,
) -> ApiResult<IdentityProof> {
    let ip = &client_header.ip;
    // Ratelimit the login
    crate::ratelimit::check_limit_login(&ip.ip)?;

    // Validate scope
    match data.scope.as_ref() {
        Some(scope) if scope == &AuthMethod::UserApiKey.scope() => {
            // Like upstream, only the user API key logs in a device
            check_is_some(data.device_identifier.as_ref(), "device_identifier cannot be blank")?;
            check_is_some(data.device_name.as_ref(), "device_name cannot be blank")?;
            check_is_some(data.device_type.as_ref(), "device_type cannot be blank")?;

            verify_user_api_key_login(data, user_id, conn, client_header).await
        }
        Some(scope) if scope == &AuthMethod::OrgApiKey.scope() => {
            verify_organization_api_key_login(data, conn, ip).await
        }
        _ => err!("Scope not supported"),
    }
}

async fn verify_user_api_key_login(
    data: ConnectData,
    user_id: &mut Option<UserId>,
    conn: &DbConn,
    client_header: &ClientHeaders,
) -> ApiResult<IdentityProof> {
    let ip = &client_header.ip;
    // Get the user via the client_id
    let client_id = data.client_id.as_ref().unwrap();
    let Some(client_user_id) = client_id.strip_prefix("user.") else {
        err!("Malformed client_id", format!("IP: {}.", ip.ip))
    };
    let client_user_id: UserId = client_user_id.into();
    let Some(user) = User::try_find_by_uuid(&client_user_id, conn).await? else {
        err!("Invalid client_id", format!("IP: {}.", ip.ip))
    };

    // Set the user_id here to be passed back used for event logging.
    *user_id = Some(user.uuid.clone());

    // Check if the user is disabled
    if !user.enabled {
        err!(
            "This user has been disabled (API key login)",
            format!("IP: {}. Username: {}.", ip.ip, user.email),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    // Check API key. Note that API key logins bypass 2FA.
    let client_secret = data.client_secret.as_ref().unwrap();
    if !user.check_valid_api_key(client_secret) {
        err!(
            "Incorrect client_secret",
            format!("IP: {}. Username: {}.", ip.ip, user.email),
            ErrorEvent {
                event: EventType::UserFailedLogIn
            }
        )
    }

    check_client_version(&user, client_header)?;

    let device = get_device(&data, conn, &user).await?;

    Ok(IdentityProof::device(user, device, data.client_id, ProofMethod::UserApiKey, None, SecondFactorProof::default()))
}

async fn issue_user_api_key(
    user: User,
    mut device: Device,
    client_id: Option<String>,
    conn: &DbConn,
    ip: &ClientIp,
) -> JsonResult {
    // ---
    // Disabled this variable, it was used to generate the JWT
    // Because this might get used in the future, and is add by the Bitwarden Server, lets keep it, but then commented out
    // See: https://github.com/dani-garcia/vaultwarden/issues/4156
    // ---
    // let orgs = Membership::find_confirmed_by_user(&user.uuid, conn).await;
    let access_claims = auth::LoginJwtClaims::default(&device, &user, &AuthMethod::UserApiKey, client_id);

    let (user_decryption_options, account_keys) = finish_device_login(&user, &mut device, ip, conn, async |device| {
        let user_decryption_options =
            super::user_decryption::build_token_user_decryption_options(&user, device, false, conn).await?;
        let account_keys = user.try_account_keys_json(conn).await?;
        Ok((user_decryption_options, account_keys))
    })
    .await?;

    info!("User {} logged in successfully via API key. IP: {}", user.email, ip.ip);

    // Note: No refresh_token is returned. The CLI just repeats the
    // client_credentials login flow when the existing token expires.
    let result = json!({
        "access_token": access_claims.token(),
        "expires_in": access_claims.expires_in(),
        "token_type": "Bearer",
        "Key": user.akey,
        "PrivateKey": user.private_key,

        "Kdf": user.client_kdf_type,
        "KdfIterations": user.client_kdf_iter,
        "KdfMemory": user.client_kdf_memory,
        "KdfParallelism": user.client_kdf_parallelism,
        "ForcePasswordReset": false,
        "scope": AuthMethod::UserApiKey.scope(),
        "AccountKeys": account_keys,
        "UserDecryptionOptions": user_decryption_options,
    });

    Ok(Json(result))
}

async fn verify_organization_api_key_login(
    data: ConnectData,
    conn: &DbConn,
    ip: &ClientIp,
) -> ApiResult<IdentityProof> {
    // Get the org via the client_id
    let client_id = data.client_id.as_ref().unwrap();
    let Some(org_id) = client_id.strip_prefix("organization.") else {
        err!("Malformed client_id", format!("IP: {}.", ip.ip))
    };
    let org_id: OrganizationId = org_id.to_owned().into();
    let Some(org_api_key) = OrganizationApiKey::try_find_by_org_uuid(&org_id, conn).await? else {
        err!("Invalid client_id", format!("IP: {}.", ip.ip))
    };

    // Check API key.
    let client_secret = data.client_secret.as_ref().unwrap();
    if !org_api_key.check_valid_api_key(client_secret) {
        err!("Incorrect client_secret", format!("IP: {}. Organization: {}.", ip.ip, org_api_key.org_uuid))
    }

    Ok(IdentityProof::OrganizationApiKey {
        organization_id: org_api_key.org_uuid,
        key_id: org_api_key.uuid,
    })
}

fn issue_organization_api_key(organization_id: OrganizationId, key_id: OrgApiKeyId) -> JsonResult {
    let claim = generate_organization_api_key_login_claims(key_id, organization_id);
    let access_token = auth::encode_jwt(&claim);

    Ok(Json(json!({
        "access_token": access_token,
        "expires_in": 3600,
        "token_type": "Bearer",
        "scope": AuthMethod::OrgApiKey.scope(),
    })))
}

/// Retrieves an existing device or creates a new device from ConnectData and the User
async fn get_device(data: &ConnectData, conn: &DbConn, user: &User) -> ApiResult<Device> {
    // On iOS, device_type sends "iOS", on others it sends a number
    // When unknown or unable to parse, return 14, which is 'Unknown Browser'
    let device_type = util::try_parse_string(data.device_type.as_ref()).unwrap_or(14);
    let device_id = data.device_identifier.clone().expect("No device id provided");
    let device_name = data.device_name.clone().expect("No device name provided");

    if !device_id.fits_storage() {
        err!("Error saving device", "Invalid device identifier");
    }

    // Find device or create new
    if let Some(device) = Device::try_find_by_uuid_and_user(&device_id, &user.uuid, conn).await? {
        Ok(device)
    } else {
        let mut device = Device::new(device_id, user.uuid.clone(), device_name, device_type);
        // save device without updating `device.updated_at`
        device.save(false, conn).await?;
        Ok(device)
    }
}

async fn twofactor_auth(
    user: &mut User,
    data: &ConnectData,
    device: &mut Device,
    ip: &ClientIp,
    conn: &DbConn,
) -> ApiResult<SecondFactorProof> {
    let twofactors = TwoFactor::try_find_by_user(&user.uuid, conn).await?;

    // No twofactor token if twofactor is disabled
    if twofactors.is_empty() {
        enforce_2fa_policy(user, &user.uuid, device.atype, &ip.ip, false, conn).await?;
        return Ok(SecondFactorProof::default());
    }

    state::store(conn).mark_second_factor_pending(&user.uuid, &device.uuid, &device.name, device.atype, ip).await?;

    let twofactor_ids: Vec<_> = twofactors
        .iter()
        .filter_map(|tf| {
            let provider_type = TwoFactorType::from_i32(tf.atype)?;
            (tf.enabled && is_twofactor_provider_usable(&provider_type, Some(&tf.data))).then_some(tf.atype)
        })
        .collect();
    if twofactor_ids.is_empty() {
        err!("No enabled and usable two factor providers are available for this account")
    }

    let selected_id = data.two_factor_provider.unwrap_or(twofactor_ids[0]); // If we aren't given a two factor provider, assume the first one
    // Ignore Remember and RecoveryCode Types during this check, these are special
    if ![TwoFactorType::Remember as i32, TwoFactorType::RecoveryCode as i32].contains(&selected_id)
        && !twofactor_ids.contains(&selected_id)
    {
        err_json!(json_err_twofactor(&twofactor_ids, user, data, conn).await?, "Invalid two factor provider")
    }

    // Like upstream, a blank token counts as not provided
    let Some(twofactor_code) = data.two_factor_token.as_deref().filter(|t| !t.trim().is_empty()) else {
        err_json!(json_err_twofactor(&twofactor_ids, user, data, conn).await?, "2FA token not provided")
    };

    let selected_twofactor = twofactors.into_iter().find(|tf| tf.atype == selected_id && tf.enabled);

    let selected_data = selected_data(selected_twofactor);

    let Some(method) = TwoFactorType::from_i32(selected_id) else {
        err!(
            "Invalid two factor provider",
            ErrorEvent {
                event: EventType::UserFailedLogIn2fa
            }
        )
    };
    let expires_at = match method {
        TwoFactorType::Authenticator => {
            Some(authenticator::validate_totp_code_str(&user.uuid, twofactor_code, &selected_data?, ip, conn).await?)
        }
        TwoFactorType::Webauthn => {
            webauthn::validate_webauthn_login(&user.uuid, twofactor_code, conn).await?;
            None
        }
        TwoFactorType::YubiKey => {
            yubikey::validate_yubikey_login(twofactor_code, &selected_data?).await?;
            None
        }
        TwoFactorType::Duo => Some(
            duo_oidc::validate_duo_login(
                &user.email,
                twofactor_code,
                data.client_id.as_ref().unwrap(),
                data.device_identifier.as_ref().unwrap(),
                conn,
            )
            .await?,
        ),
        TwoFactorType::Email => {
            Some(email::validate_email_code_str(&user.uuid, twofactor_code, &selected_data?, &ip.ip, conn).await?)
        }
        TwoFactorType::Remember => {
            let claims = device
                .twofactor_remember
                .as_ref()
                .filter(|token| !CONFIG.disable_2fa_remember() && crypto::ct_eq(token, twofactor_code))
                .and_then(|_| auth::decode_2fa_remember(twofactor_code).ok())
                .filter(|claims| claims.sub == device.uuid && claims.user_uuid == user.uuid);
            let Some(claims) = claims else {
                // Always delete the current twofactor remember token here if it exists
                if device.twofactor_remember.is_some() {
                    device.delete_twofactor_remember();
                    // Save here because the 2FA prompt returns before issuance can save the device.
                    device.save(true, conn).await?;
                }
                err_json!(
                    json_err_twofactor(&twofactor_ids, user, data, conn).await?,
                    "2FA Remember token not provided or expired"
                )
            };
            Some(claims.exp)
        }
        TwoFactorType::RecoveryCode => {
            // Like upstream, spaces and case don't matter
            let recovery_code = twofactor_code.replace(' ', "").trim().to_lowercase();
            if !user.check_valid_recovery_code(&recovery_code) {
                err!(
                    "Two-step token is invalid. Try again.",
                    ErrorEvent {
                        event: EventType::UserFailedLogIn2fa
                    }
                )
            }

            // Enforce the organization policy before removing any factors. A failed policy
            // lookup must leave the account's second-factor requirement in place.
            enforce_2fa_policy(user, &user.uuid, device.atype, &ip.ip, true, conn).await?;

            // Clear remembered proofs before removing the last factor. Clear `device` in
            // memory too, since saving it later would restore its token.
            Device::clear_twofactor_remember_by_user(&user.uuid, conn).await?;
            device.delete_twofactor_remember();
            TwoFactor::delete_all_by_user(&user.uuid, conn).await?;

            log_user_event(EventType::UserRecovered2fa, &user.uuid, device.atype, &ip.ip, conn).await;

            if CONFIG.mail_enabled()
                && let Err(e) =
                    mail::send_recover_twofactor(&user.email, &ip.ip.to_string(), &Utc::now().naive_utc()).await
            {
                error!("Error sending two-step login recovered email: {e:#?}");
            }

            // Remove the recovery code, not needed without twofactors
            user.totp_recover = None;
            user.save(conn).await?;
            None
        }
        _ => err!(
            "Invalid two factor provider",
            ErrorEvent {
                event: EventType::UserFailedLogIn2fa
            }
        ),
    };

    state::store(conn).mark_second_factor_complete(&user.uuid, &device.uuid).await?;

    let remember = data.two_factor_remember.unwrap_or(0);
    Ok(SecondFactorProof::verified(
        method,
        expires_at,
        (!CONFIG.disable_2fa_remember() && remember == 1).then(|| device.refresh_twofactor_remember()),
    ))
}

fn selected_data(tf: Option<TwoFactor>) -> ApiResult<String> {
    tf.map(|t| t.data).map_res("Two factor doesn't exist")
}

async fn json_err_twofactor(providers: &[i32], user: &User, data: &ConnectData, conn: &DbConn) -> ApiResult<Value> {
    let user_id = &user.uuid;
    let mut result = json!({
        "error" : "invalid_grant",
        "error_description" : "Two factor required.",
        "TwoFactorProviders" : providers.iter().map(ToString::to_string).collect::<Vec<String>>(),
        "TwoFactorProviders2" : {}, // { "0" : null }
        "MasterPasswordPolicy": identity_master_password_policy(user, conn).await?,
    });

    for provider in providers {
        result["TwoFactorProviders2"][provider.to_string()] = Value::Null;

        match TwoFactorType::from_i32(*provider) {
            Some(TwoFactorType::Webauthn) if CONFIG.is_webauthn_2fa_supported() => {
                let request = webauthn::generate_webauthn_login(user_id, conn).await?;
                result["TwoFactorProviders2"][provider.to_string()] = request.0;
            }

            Some(TwoFactorType::Duo) => {
                let auth_url = duo_oidc::get_duo_auth_url(
                    &user.email,
                    data.client_id.as_ref().unwrap(),
                    data.device_identifier.as_ref().unwrap(),
                    conn,
                )
                .await?;

                result["TwoFactorProviders2"][provider.to_string()] = json!({
                    "AuthUrl": auth_url,
                });
            }

            Some(tf_type @ TwoFactorType::YubiKey) => {
                let Some(twofactor) = TwoFactor::try_find_by_user_and_type(user_id, tf_type, conn).await? else {
                    err!("No YubiKey devices registered")
                };

                let yubikey_metadata: yubikey::YubikeyMetadata = serde_json::from_str(&twofactor.data)?;

                result["TwoFactorProviders2"][provider.to_string()] = json!({
                    "Nfc": yubikey_metadata.nfc,
                });
            }

            Some(tf_type @ TwoFactorType::Email) => {
                let Some(twofactor) = TwoFactor::try_find_by_user_and_type(user_id, tf_type, conn).await? else {
                    err!("No twofactor email registered")
                };

                let email_data = email::EmailTokenData::from_json(&twofactor.data)?;
                result["TwoFactorProviders2"][provider.to_string()] = json!({
                    "Email": email::obscure_email(&email_data.email),
                });
                // The mobile apps send this back to `/two-factor/send-email-login` after an SSO login
                result["SsoEmail2faSessionToken"] =
                    Value::String(auth::two_factor::sso_email_token(user_id.clone(), user.email.clone()));
            }

            None
            | Some(
                TwoFactorType::Authenticator
                | TwoFactorType::EmailVerificationChallenge
                | TwoFactorType::OrganizationDuo
                | TwoFactorType::ProtectedActions
                | TwoFactorType::RecoveryCode
                | TwoFactorType::Remember
                | TwoFactorType::U2f
                | TwoFactorType::U2fLoginChallenge
                | TwoFactorType::U2fRegisterChallenge
                | TwoFactorType::Webauthn
                | TwoFactorType::WebauthnLoginChallenge
                | TwoFactorType::WebauthnRegisterChallenge,
            ) => { /* Nothing special to do for these providers */ }
        }
    }

    Ok(result)
}

#[post("/accounts/prelogin", data = "<data>")]
async fn post_prelogin(data: Json<PreloginData>, ip: ClientIp, conn: DbConn) -> JsonResult {
    prelogin(data, ip, conn).await
}

#[post("/accounts/prelogin/password", data = "<data>")]
async fn prelogin_password(data: Json<PreloginData>, ip: ClientIp, conn: DbConn) -> JsonResult {
    prelogin(data, ip, conn).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterVerificationData {
    email: String,
    name: Option<String>,
    // receiveMarketingEmails: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterVerificationEmailClickedData {
    email: String,
    email_verification_token: String,
}

#[derive(rocket::Responder)]
enum RegisterVerificationResponse {
    #[response(status = 204)]
    NoContent(()),
    Token(Json<String>),
    PlainToken(String),
}

// Return JSON only when the client explicitly requests it, otherwise return plain text.
fn accepts_json(accept: Option<&Accept>) -> bool {
    accept.is_some_and(|accept| accept.preferred().media_type() == &MediaType::JSON)
}

#[post("/accounts/register/send-verification-email", data = "<data>")]
async fn register_verification_email(
    data: Json<RegisterVerificationData>,
    accept: Option<&Accept>,
    ip: ClientIp,
    conn: DbConn,
) -> ApiResult<RegisterVerificationResponse> {
    crate::ratelimit::check_limit_unauthenticated(&ip.ip)?;

    let data = data.into_inner();

    // the registration can only continue if signup is allowed or there exists an invitation
    if !(CONFIG.is_signup_allowed(&data.email)
        || (!CONFIG.mail_enabled() && Invitation::find_by_mail(&data.email, &conn).await.is_some()))
    {
        err!("Registration not allowed or user already exists")
    }

    let should_send_mail = CONFIG.mail_enabled() && CONFIG.signups_verify();

    let token_claims = auth::generate_register_verify_claims(data.email.clone(), data.name.clone(), should_send_mail);
    let token = auth::encode_jwt(&token_claims);

    if should_send_mail {
        let user = User::find_by_mail(&data.email, &conn).await;
        if user.as_ref().is_some_and(|u| u.private_key.is_some()) {
            // There is still a timing side channel here in that the code
            // paths that send mail take noticeably longer than ones that don't.
            // Add a randomized sleep to mitigate this somewhat.
            use rand::{RngExt, rngs::SmallRng};
            let mut rng: SmallRng = rand::make_rng();
            let sleep_ms: u64 = rng.random_range(900..=1100);
            tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
        } else {
            mail::send_register_verify_email(&data.email, &token).await?;
        }

        Ok(RegisterVerificationResponse::NoContent(()))
    } else {
        // If email verification is not required, return the token directly
        // the clients will use this token to finish the registration
        Ok(if accepts_json(accept) {
            RegisterVerificationResponse::Token(Json(token))
        } else {
            RegisterVerificationResponse::PlainToken(token)
        })
    }
}

#[post("/accounts/register/verification-email-clicked", data = "<data>")]
async fn register_verification_email_clicked(
    data: Json<RegisterVerificationEmailClickedData>,
    conn: DbConn,
) -> EmptyResult {
    let data = data.into_inner();
    let token_valid = auth::decode_register_verify(&data.email_verification_token)
        .is_ok_and(|claims| claims.verified && claims.sub.eq_ignore_ascii_case(&data.email));
    let user_exists = User::find_by_mail(&data.email, &conn)
        .await
        .is_some_and(|user| !user.password_hash.is_empty() || user.private_key.is_some());

    if !token_valid || user_exists {
        err!("Expired link. Please restart registration or try logging in. You may already have an account")
    }

    Ok(())
}

#[post("/accounts/register/finish", data = "<data>")]
async fn register_finish(data: Json<RegisterData>, ip: ClientIp, conn: DbConn) -> JsonResult {
    crate::ratelimit::check_limit_unauthenticated(&ip.ip)?;
    register(data, conn).await
}

// https://github.com/bitwarden/jslib/blob/master/common/src/models/request/tokenRequest.ts
// https://github.com/bitwarden/mobile/blob/master/src/Core/Models/Request/TokenRequest.cs
#[derive(Debug, Clone, Default, FromForm)]
struct ConnectData {
    #[field(name = uncased("grant_type"))]
    #[field(name = uncased("granttype"))]
    grant_type: String, // refresh_token, password, client_credentials (API key)

    // Needed for grant_type="refresh_token"
    #[field(name = uncased("refresh_token"))]
    #[field(name = uncased("refreshtoken"))]
    refresh_token: Option<String>,

    // Needed for grant_type = "password" | "client_credentials"
    #[field(name = uncased("client_id"))]
    #[field(name = uncased("clientid"))]
    client_id: Option<String>, // web, cli, desktop, browser, mobile
    #[field(name = uncased("client_secret"))]
    #[field(name = uncased("clientsecret"))]
    client_secret: Option<String>,
    #[field(name = uncased("password"))]
    password: Option<String>,
    #[field(name = uncased("scope"))]
    scope: Option<String>,
    #[field(name = uncased("username"))]
    username: Option<String>,

    #[field(name = uncased("device_identifier"))]
    #[field(name = uncased("deviceidentifier"))]
    device_identifier: Option<DeviceId>,
    #[field(name = uncased("device_name"))]
    #[field(name = uncased("devicename"))]
    device_name: Option<String>,
    #[field(name = uncased("device_type"))]
    #[field(name = uncased("devicetype"))]
    device_type: Option<String>,
    #[expect(unused, reason = "Unused, mobile device push not yet supported")]
    #[field(name = uncased("device_push_token"))]
    #[field(name = uncased("devicepushtoken"))]
    device_push_token: Option<String>,

    // Needed for two-factor auth
    #[field(name = uncased("two_factor_provider"))]
    #[field(name = uncased("twofactorprovider"))]
    two_factor_provider: Option<i32>,
    #[field(name = uncased("two_factor_token"))]
    #[field(name = uncased("twofactortoken"))]
    two_factor_token: Option<String>,
    #[field(name = uncased("two_factor_remember"))]
    #[field(name = uncased("twofactorremember"))]
    two_factor_remember: Option<i32>,
    #[field(name = uncased("authrequest"))]
    auth_request: Option<AuthRequestId>,

    // Needed for authorization code
    #[field(name = uncased("code"))]
    code: Option<OIDCCode>,
    #[field(name = uncased("code_verifier"))]
    code_verifier: Option<OIDCCodeVerifier>,

    // Needed for send access
    send_id: Option<SendId>,
    password_hash_b64: Option<String>,
    email: Option<String>,
    otp: Option<String>,

    // Needed for grant_type = "webauthn", with the assertion as JSON
    #[field(name = uncased("token"))]
    token: Option<String>,
    #[field(name = uncased("device_response"))]
    #[field(name = uncased("deviceresponse"))]
    device_response: Option<String>,
}
fn check_is_some<T>(value: Option<&T>, msg: &str) -> EmptyResult {
    if value.is_none() {
        err!(msg)
    }
    Ok(())
}

#[get("/accounts/webauthn/assertion-options")]
fn get_webauthn_login_assertion_options(ip: ClientIp) -> JsonResult {
    if !webauthn_login::passkey_login_available() {
        err!("Passkey login is not available")
    }
    // Rate limited: anyone can call it, and each call signs a token
    crate::ratelimit::check_limit_unauthenticated(&ip.ip)?;
    webauthn_login::login_assertion_options()
}

#[get("/sso/prevalidate")]
fn prevalidate() -> JsonResult {
    if CONFIG.sso_enabled() {
        let sso_token = sso::encode_ssotoken_claims();
        Ok(Json(json!({
            "token": sso_token,
        })))
    } else {
        err!("SSO sign-in is not available")
    }
}

const SSO_BINDING_COOKIE: &str = "VW_SSO_BINDING";

#[get("/connect/oidc-signin?<code>&<state>", rank = 1)]
async fn oidcsignin(code: OIDCCode, state: String, cookies: &CookieJar<'_>, conn: DbConn) -> ApiResult<Redirect> {
    oidcsignin_redirect(state, code, None, cookies, &conn).await
}

// Bitwarden client appear to only care for code and state
// We save the error in the database and set the encoded state as the code to be able to retrieve them later on
// cf: https://github.com/bitwarden/clients/blob/afd36d290ce18fb0048e0575e7d5a8f78b5dbffc/libs/auth/src/angular/sso/sso.component.ts#L156
#[get("/connect/oidc-signin?<state>&<error>&<error_description>", rank = 2)]
async fn oidcsignin_error(
    state: String,
    error: String,
    error_description: Option<String>,
    cookies: &CookieJar<'_>,
    conn: DbConn,
) -> ApiResult<Redirect> {
    oidcsignin_redirect(
        state.clone(),
        state.into(),
        Some(OIDCCodeResponseError {
            error,
            error_description,
        }),
        cookies,
        &conn,
    )
    .await
}

// The state was encoded using Base64 to ensure no issue with providers.
// iss and scope parameters are needed for redirection to work on IOS.
// We pass the state as the code to get it back later on.
async fn oidcsignin_redirect(
    base64_state: String,
    code: OIDCCode,
    error: Option<OIDCCodeResponseError>,
    cookies: &CookieJar<'_>,
    conn: &DbConn,
) -> ApiResult<Redirect> {
    let state = sso::decode_state(&base64_state)?;
    let store = state::store(conn);

    let Some(mut sso_auth) = store.find_sso_by_state(&state).await? else {
        err!(format!("Cannot retrieve sso_auth for {}", state.escape_debug()))
    };

    // Browser-binding check
    // The cookie was set on /connect/authorize and must come from the same browser that initiated the flow.
    let cookie_value = cookies.get(SSO_BINDING_COOKIE).map(|c| c.value().to_owned());
    let provided_hash = cookie_value.as_deref().map(|v| crypto::sha256_hex(v.as_bytes()));
    match (sso_auth.binding_hash.as_deref(), provided_hash.as_deref()) {
        (Some(expected), Some(actual)) if crypto::ct_eq(expected, actual) => {}
        _ => err!(format!("SSO session binding mismatch for {}", state.escape_debug())),
    }
    sso_auth.code_response = Some(code.clone());
    sso_auth.code_response_error = error;
    sso_auth.updated_at = Utc::now().naive_utc();
    if !store.answer_sso(&sso_auth).await? {
        err!(format!("Cannot retrieve sso_auth for {}", state.escape_debug()))
    }

    cookies
        .remove(Cookie::build(SSO_BINDING_COOKIE).path(format!("{}/identity/connect/", CONFIG.domain_path())).build());

    let mut url = match url::Url::parse(&sso_auth.redirect_uri) {
        Ok(url) => url,
        Err(err) => err!(format!("Failed to parse redirect uri ({}): {err}", sso_auth.redirect_uri)),
    };

    url.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state)
        .append_pair("scope", &AuthMethod::Sso.scope())
        .append_pair("iss", &CONFIG.domain());

    debug!("Redirection to {url}");

    Ok(Redirect::temporary(String::from(url)))
}

#[derive(Debug, Clone, Default, FromForm)]
struct AuthorizeData {
    #[field(name = uncased("client_id"))]
    #[field(name = uncased("clientid"))]
    client_id: String,
    #[field(name = uncased("redirect_uri"))]
    #[field(name = uncased("redirecturi"))]
    redirect_uri: String,
    #[expect(unused)]
    response_type: Option<String>,
    #[expect(unused)]
    scope: Option<String>,
    state: OIDCState,
    code_challenge: OIDCCodeChallenge,
    code_challenge_method: String,
    #[expect(unused)]
    response_mode: Option<String>,
    #[expect(unused)]
    domain_hint: Option<String>,
    #[expect(unused)]
    #[field(name = uncased("ssoToken"))]
    sso_token: Option<String>,
}

// The `redirect_uri` will change depending of the client (web, android, ios ..)
#[get("/connect/authorize?<data..>")]
async fn authorize(data: AuthorizeData, cookies: &CookieJar<'_>, secure: Secure, conn: DbConn) -> ApiResult<Redirect> {
    let AuthorizeData {
        client_id,
        redirect_uri,
        state,
        code_challenge,
        code_challenge_method,
        ..
    } = data;

    if code_challenge_method != "S256" {
        err!("Unsupported code challenge method");
    }

    // Generate browser-binding token. Stored hashed in DB; raw value handed to the browser as a cookie.
    // Validated on /connect/oidc-signin
    let binding_token = data_encoding::BASE64URL_NOPAD.encode(&crypto::get_random_bytes::<32>());
    let binding_hash = crypto::sha256_hex(binding_token.as_bytes());

    let auth_url = sso::authorize_url(state, code_challenge, &client_id, &redirect_uri, Some(binding_hash), conn)
        .await
        .map_err(Error::auth_storage)?;

    cookies.add(
        Cookie::build((SSO_BINDING_COOKIE, binding_token))
            .path(format!("{}/identity/connect/", CONFIG.domain_path()))
            .max_age(rocket::time::Duration::seconds(sso::SSO_AUTH_EXPIRATION.num_seconds()))
            .same_site(SameSite::Lax) // Lax is needed because the IdP runs on a different FQDN
            .http_only(true)
            .secure(secure.https)
            .build(),
    );

    Ok(Redirect::temporary(String::from(auth_url)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(sqlite)]
    fn proof_account() -> (User, Device) {
        let user = User::new("proof@example.test", None);
        let device = Device::new("proof-device".to_owned().into(), user.uuid.clone(), "proof".into(), 9);
        (user, device)
    }

    #[cfg(sqlite)]
    #[test]
    fn proof_records_remembered_device() {
        crate::db::test_db::run(async |_| {
            let (user, device) = proof_account();
            let IdentityProof::Device(proof) = IdentityProof::device(
                user,
                device,
                None,
                ProofMethod::Password,
                None,
                SecondFactorProof::verified(TwoFactorType::Remember, Some(100), None),
            ) else {
                panic!("expected a user proof")
            };
            assert!(matches!(proof.second_factor.assurance, SecondFactorAssurance::Verified(TwoFactorType::Remember)));
        });
    }

    #[cfg(sqlite)]
    #[test]
    fn proof_uses_the_earliest_available_deadline() {
        crate::db::test_db::run(async |_| {
            for (primary, factor, expected) in [
                (Some(200), Some(100), Some(100)),
                (Some(100), Some(200), Some(100)),
                (None, Some(100), Some(100)),
                (Some(100), None, Some(100)),
                (None, None, None),
            ] {
                let (user, device) = proof_account();
                let IdentityProof::Device(proof) = IdentityProof::device(
                    user,
                    device,
                    None,
                    ProofMethod::DeviceApproval,
                    primary,
                    SecondFactorProof::verified(TwoFactorType::Remember, factor, None),
                ) else {
                    panic!("expected a user proof")
                };
                assert_eq!(proof.expires_at, expected);
            }
        });
    }

    #[cfg(sqlite)]
    #[test]
    fn refresh_proof_does_not_infer_a_second_factor() {
        crate::db::test_db::run(async |_| {
            let (user, device) = proof_account();
            let IdentityProof::Device(proof) = IdentityProof::refresh(
                auth::VerifiedRefresh {
                    user,
                    device,
                    expires_at: 100,
                    session: auth::RefreshSession::Native(auth::NativeRefreshMethod::Password),
                },
                None,
            ) else {
                panic!("expected a user proof")
            };
            assert!(matches!(proof.second_factor.assurance, SecondFactorAssurance::NotReevaluated));
            assert!(matches!(SecondFactorProof::default().assurance, SecondFactorAssurance::NotUsed));
        });
    }

    #[test]
    fn test_client_version_error() {
        let version = |v| semver::Version::parse(v).unwrap();
        let web = DeviceType::ChromeBrowser as i32;
        let desktop = DeviceType::WindowsDesktop as i32;
        // Every login needs the header
        assert_eq!(client_version_error(false, None, web).map(|e| e.0), Some("version_header_missing"));
        assert_eq!(client_version_error(true, None, desktop).map(|e| e.0), Some("version_header_missing"));
        // V1 accounts log in from any version
        assert_eq!(client_version_error(false, Some(&version("2024.1.0")), web), None);
        assert_eq!(client_version_error(false, Some(&version("2024.1.0")), desktop), None);
        // V2 accounts need 2026.10.1, and 2026.10.2 for the desktop app
        assert_eq!(
            client_version_error(true, Some(&version("2026.10.0")), web).map(|e| e.0),
            Some("invalid_client_version")
        );
        assert_eq!(client_version_error(true, Some(&version("2026.10.1")), web), None);
        assert_eq!(
            client_version_error(true, Some(&version("2026.10.1")), desktop).map(|e| e.0),
            Some("invalid_client_version")
        );
        assert_eq!(client_version_error(true, Some(&version("2026.10.2")), DeviceType::Uwp as i32), None);
        assert_eq!(client_version_error(true, Some(&version("2026.11.0")), desktop), None);
    }

    #[test]
    fn test_refresh_failed() {
        let outage = refresh_failed::<()>(&Error::new_msg("provider detail").with_code(503)).err().unwrap();
        assert_eq!(outage.get_code(), 503);
        assert!(outage.to_string().contains("try again later"));
        assert!(!outage.to_string().contains("provider detail"));

        let rejected = refresh_failed::<()>(&Error::new_msg("provider detail")).err().unwrap();
        assert_eq!(rejected.get_code(), 400);
        assert!(rejected.to_string().contains("invalid_grant"));
    }
}
