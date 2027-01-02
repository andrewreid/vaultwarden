//
// Error generator macro
//
use std::error::Error as StdError;

use crate::db::models::EventType;
use crate::http_client::CustomHttpClientError;
use serde::ser::{Serialize, SerializeStruct, Serializer};

macro_rules! make_error {
    ( $( $name:ident ( $ty:ty ): $src_fn:expr, $usr_msg_fun:expr ),+ $(,)? ) => {
        const BAD_REQUEST: u16 = 400;

        pub enum ErrorKind { $($name( $ty )),+ }

        #[derive(Debug)]
        pub struct ErrorEvent { pub event: EventType }
        pub struct Error { message: String, kind: ErrorKind, code: u16, event: Option<ErrorEvent>, silent: bool }

        $(impl From<$ty> for Error {
            fn from(err: $ty) -> Self { Error::from((stringify!($name), err)) }
        })+
        $(impl<S: Into<String>> From<(S, $ty)> for Error {
            fn from(val: (S, $ty)) -> Self {
                Error { message: val.0.into(), kind: ErrorKind::$name(val.1), code: BAD_REQUEST, event: None, silent: false }
            }
        })+
        impl StdError for Error {
            fn source(&self) -> Option<&(dyn StdError + 'static)> {
                match &self.kind {$( ErrorKind::$name(e) => $src_fn(e), )+}
            }
        }
        impl std::fmt::Display for Error {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match &self.kind {$(
                   ErrorKind::$name(e) => f.write_str(&$usr_msg_fun(e, &self.message)),
                )+}
            }
        }
    };
}

use diesel::ConnectionError as DieselConErr;
use diesel::r2d2::Error as R2d2Err;
use diesel::r2d2::PoolError as R2d2PoolErr;
use diesel::result::Error as DieselErr;
use handlebars::RenderError as HbErr;
use jsonwebtoken::errors::Error as JwtErr;
use lettre::address::AddressError as AddrErr;
use lettre::error::Error as LettreErr;
use lettre::transport::smtp::Error as SmtpErr;
use opendal::Error as OpenDALErr;
use regex::Error as RegexErr;
use reqwest::Error as ReqErr;
use rocket::error::Error as RocketErr;
use serde_json::{Error as SerdeErr, Value};
use std::io::Error as IoErr;
use std::time::SystemTimeError as TimeErr;
use webauthn_rs::prelude::WebauthnError as WebauthnErr;
use yubico_ng::error::YubicoError as YubiErr;

#[derive(Serialize)]
pub struct Empty {}

pub struct Compact {}

// Error struct
// Contains a String error message, meant for the user and an enum variant, with an error of different types.
//
// After the variant itself, there are two expressions. The first one indicates whether the error contains a source error (that we pretty print).
// The second one contains the function used to obtain the response sent to the client
make_error! {
    // Just an empty error
    Empty(Empty):     no_source, serialize,
    // Used to represent err! calls
    Simple(String):  no_source,  api_error,
    Compact(Compact):  no_source,  compact_api_error,

    // Used in our custom http client to handle non-global IPs and blocked domains
    CustomHttpClient(CustomHttpClientError): has_source, api_error,

    // Used for special return values, like 2FA errors
    Json(Value):           no_source,  serialize,
    Db(DieselErr):         has_source, api_error,
    R2d2(R2d2Err):         has_source, api_error,
    R2d2Pool(R2d2PoolErr): has_source, api_error,
    Serde(SerdeErr):       has_source, api_error,
    JWt(JwtErr):           has_source, api_error,
    Handlebars(HbErr):     has_source, api_error,

    Io(IoErr):       has_source, api_error,
    Time(TimeErr):   has_source, api_error,
    Req(ReqErr):     has_source, api_error,
    Regex(RegexErr): has_source, api_error,
    Yubico(YubiErr): has_source, api_error,

    Lettre(LettreErr): has_source, api_error,
    Address(AddrErr):  has_source, api_error,
    Smtp(SmtpErr):     has_source, api_error,
    Rocket(RocketErr): has_source, api_error,

    AwsLcUnspecified(aws_lc_rs::error::Unspecified):    has_source, api_error,
    RsaError(rsa::Error):                               has_source, api_error,
    RsaPkcs1Error(rsa::pkcs1::Error):                   has_source, api_error,
    RsaPkcs8Error(rsa::pkcs8::Error):                   has_source, api_error,
    SpkiError(spki::Error):                             has_source, api_error,

    DieselCon(DieselConErr): has_source, api_error,
    Webauthn(WebauthnErr):   has_source, api_error,

    OpenDAL(OpenDALErr): has_source, api_error,
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.source() {
            Some(e) => write!(f, "{}.\n[CAUSE] {:#?}", self.message, e),
            None => match self.kind {
                ErrorKind::Empty(_) => Ok(()),
                ErrorKind::Simple(ref s) => {
                    if &self.message == s {
                        write!(f, "{}", self.message)
                    } else {
                        write!(f, "{}. {}", self.message, s)
                    }
                }
                ErrorKind::Json(_) => write!(f, "{}", self.message),
                _ => unreachable!(),
            },
        }
    }
}

impl Error {
    pub fn new<M: Into<String>, N: Into<String>>(usr_msg: M, log_msg: N) -> Self {
        (usr_msg, log_msg.into()).into()
    }

    pub fn new_msg<M: Into<String> + Clone>(usr_msg: M) -> Self {
        (usr_msg.clone(), usr_msg.into()).into()
    }

    #[must_use]
    pub fn empty() -> Self {
        Empty {}.into()
    }

    #[must_use]
    pub fn with_msg<M: Into<String>>(mut self, msg: M) -> Self {
        self.message = msg.into();
        self
    }

    #[must_use]
    pub fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.kind = kind;
        self
    }

    #[must_use]
    pub const fn with_code(mut self, code: u16) -> Self {
        self.code = code;
        self
    }

    pub const fn get_code(&self) -> u16 {
        self.code
    }

    pub const fn is_server_error(&self) -> bool {
        matches!(self.code, 500..=599)
    }

    /// Preserve typed database failures at authentication boundaries.
    pub(crate) fn auth_storage(error: impl Into<Self>) -> Self {
        let error = error.into();
        let status = match &error.kind {
            ErrorKind::Db(DieselErr::DatabaseError(kind, info)) => {
                #[cfg(mysql)]
                let mysql = crate::db::ACTIVE_DB_TYPE.get() == Some(&crate::db::DbConnType::Mysql);
                #[cfg(not(mysql))]
                let mysql = false;
                #[cfg(postgresql)]
                let postgresql = crate::db::ACTIVE_DB_TYPE.get() == Some(&crate::db::DbConnType::Postgresql);
                #[cfg(not(postgresql))]
                let postgresql = false;
                storage_error_status(*kind, info.sqlstate(), mysql, postgresql, info.message())
            }
            ErrorKind::Db(
                DieselErr::BrokenTransactionManager
                | DieselErr::RollbackErrorOnCommit {
                    ..
                },
            )
            | ErrorKind::R2d2(_)
            | ErrorKind::R2d2Pool(_) => Status::ServiceUnavailable,
            ErrorKind::Db(DieselErr::NotFound) => return error,
            ErrorKind::Db(_) => Status::InternalServerError,
            _ => return error,
        };
        error.with_code(status.code)
    }

    #[must_use]
    pub fn with_event(mut self, event: ErrorEvent) -> Self {
        self.event = Some(event);
        self
    }

    pub fn get_event(&self) -> &Option<ErrorEvent> {
        &self.event
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub fn silent(mut self) -> Self {
        self.silent = true;
        self
    }

    #[must_use]
    pub fn with_silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }
}

// Diesel does not expose the MySQL-family native error number. Match English
// diagnostic prefixes so quoted values in unrelated errors cannot trigger a retry.
const MYSQL_RETRYABLE_PREFIXES: &[&str] = &[
    "Lost connection to MySQL server during query",
    "Lost connection to MySQL server at ",
    "Lost connection to server during query",
    "MySQL server has gone away",
    "Server has gone away",
    "Connection reset by peer",
    "Lock wait timeout exceeded",
    "Deadlock found when trying to get lock",
    "Server shutdown in progress",
    "Query execution was interrupted",
    "The MySQL server is running with the --read-only option",
    "The MySQL server is running with the --super-read-only option",
    "The MariaDB server is running with the --read-only option",
    "Disk full",
    "Record has changed since last read",
    "Prepared statement needs to be re-prepared",
];

fn storage_error_status(
    kind: diesel::result::DatabaseErrorKind,
    sqlstate: Option<diesel::result::SqlState>,
    mysql: bool,
    postgresql: bool,
    message: &str,
) -> Status {
    use diesel::result::DatabaseErrorKind as Kind;
    let retryable = match kind {
        Kind::ClosedConnection | Kind::SerializationFailure | Kind::ReadOnlyTransaction => true,
        // libpq has no SQLSTATE once the connection is gone. Diesel also uses
        // UnableToSendCommand for protocol/input errors, so do not retry the kind alone.
        Kind::UnableToSendCommand => {
            postgresql
                && sqlstate.is_none()
                && (message == "no connection to the server\n"
                    || message.starts_with("server closed the connection unexpectedly\n")
                    || message == "SSL error: unexpected eof while reading\n")
        }
        Kind::Unknown => match sqlstate {
            Some(code)
                if matches!(code.class().as_str(), "08" | "40" | "53" | "57" | "58")
                    || matches!(code.as_str(), "55P03" | "70100" | "HYT00" | "HYT01") =>
            {
                true
            }
            // SQLite does not expose an extended result code through Diesel.
            None if !mysql => true,
            // Generic MySQL states do not establish a temporary failure.
            code if mysql && code.is_none_or(|code| matches!(code.as_str(), "HY000" | "S1000")) => {
                MYSQL_RETRYABLE_PREFIXES.iter().any(|prefix| message.starts_with(prefix))
            }
            _ => false,
        },
        _ => false,
    };
    if retryable {
        Status::ServiceUnavailable
    } else {
        Status::InternalServerError
    }
}

#[cfg(test)]
mod storage_error_tests {
    use super::*;
    use diesel::result::DatabaseErrorKind as Kind;

    #[test]
    fn classifies_driver_errors() {
        for code in ["08006", "40P01", "53000", "57014", "58030", "70100", "55P03"] {
            assert_eq!(
                storage_error_status(Kind::Unknown, Some(code.parse().unwrap()), false, true, ""),
                Status::ServiceUnavailable,
                "{code}"
            );
        }
        for code in ["42P01", "42S02", "23505", "22001", "22021", "HY000"] {
            assert_eq!(
                storage_error_status(Kind::Unknown, Some(code.parse().unwrap()), false, true, ""),
                Status::InternalServerError,
                "{code}"
            );
        }
    }

    #[test]
    fn recognizes_dead_postgres_connection() {
        let messages = [
            "no connection to the server\n",
            "server closed the connection unexpectedly\n\tThis probably means the server terminated abnormally\n\tbefore or while processing the request.\n",
            "SSL error: unexpected eof while reading\n",
        ];
        for message in messages {
            assert_eq!(
                storage_error_status(Kind::UnableToSendCommand, None, false, true, message),
                Status::ServiceUnavailable
            );
            // Both other backends keep their previous response, even for identical diagnostic text.
            for mysql in [false, true] {
                assert_eq!(
                    storage_error_status(Kind::UnableToSendCommand, None, mysql, false, message),
                    Status::InternalServerError
                );
            }
            for state in ["08006", "22001", "42601", "HY000"] {
                assert_eq!(
                    storage_error_status(Kind::UnableToSendCommand, Some(state.parse().unwrap()), false, true, message),
                    Status::InternalServerError
                );
            }
            for kind in [Kind::UniqueViolation, Kind::ForeignKeyViolation, Kind::NotNullViolation, Kind::CheckViolation]
            {
                assert_eq!(storage_error_status(kind, None, false, true, message), Status::InternalServerError);
            }
        }
        let repeated = messages[1].repeat(2);
        assert_eq!(
            storage_error_status(Kind::UnableToSendCommand, None, false, true, &repeated),
            Status::ServiceUnavailable
        );
        for state in [None, Some("57P01".parse().unwrap())] {
            assert_eq!(
                storage_error_status(Kind::ClosedConnection, state, false, true, ""),
                Status::ServiceUnavailable
            );
        }
    }

    #[test]
    fn does_not_confuse_protocol_or_input_errors_with_a_dead_connection() {
        for message in [
            "",
            "number of parameters must be between 0 and 65535\n",
            "another command is already in progress\n",
            "SQLite functions cannot take more than 127 parameters",
            "no connection to the server",
            "no connection to the server\ninvalid command",
            "invalid input: no connection to the server\n",
            "No connection to the server\n",
            "server closed the connection unexpectedly",
            "invalid input: server closed the connection unexpectedly\n",
            "server closed the connection unexpectedly: invalid input\n",
            "SSL error: unexpected eof while reading",
            "SSL error: unexpected eof while reading\ninvalid command",
            "invalid input: SSL error: unexpected eof while reading\n",
            "SSL error: certificate verify failed\n",
        ] {
            assert_eq!(
                storage_error_status(Kind::UnableToSendCommand, None, false, true, message),
                Status::InternalServerError,
                "{message:?}"
            );
        }
    }

    #[test]
    fn recognizes_each_mysql_retryable_prefix() {
        let generic = Some("HY000".parse().unwrap());
        let cases = [
            "Lost connection to MySQL server during query",
            "Lost connection to MySQL server at 'reading authorization packet', system error: 54",
            "Lost connection to server during query",
            "MySQL server has gone away",
            "Server has gone away",
            "Connection reset by peer",
            "Lock wait timeout exceeded; try restarting transaction",
            "Deadlock found when trying to get lock; try restarting transaction",
            "Server shutdown in progress",
            "Query execution was interrupted",
            "The MySQL server is running with the --read-only option so it cannot execute this statement",
            "The MySQL server is running with the --super-read-only option so it cannot execute this statement",
            "The MariaDB server is running with the --read-only option so it cannot execute this statement",
            "Disk full (/tmp/fixture); waiting for someone to free some space",
            "Record has changed since last read in table 'devices'",
            "Prepared statement needs to be re-prepared",
        ];
        for message in cases {
            assert_eq!(
                storage_error_status(Kind::Unknown, generic, true, false, message),
                Status::ServiceUnavailable,
                "{message}"
            );
            assert_eq!(
                storage_error_status(Kind::Unknown, None, true, false, message),
                Status::ServiceUnavailable,
                "{message}"
            );
            assert_eq!(
                storage_error_status(Kind::UniqueViolation, generic, true, false, message),
                Status::InternalServerError,
                "{message}"
            );
        }
        for prefix in MYSQL_RETRYABLE_PREFIXES {
            assert!(cases.iter().any(|message| message.starts_with(prefix)), "{prefix}");
        }
    }

    #[test]
    fn rejects_permanent_mysql_errors_with_generic_state() {
        for message in [
            "Conversion from collation utf8mb4_0900_ai_ci into latin1_swedish_ci impossible for parameter",
            "Illegal mix of collations (latin1_swedish_ci,IMPLICIT) and (utf8mb4_general_ci,COERCIBLE)",
            "Incorrect string value: 'Disk full' for column 'name' at row 1",
            "Unknown error",
        ] {
            for state in [Some("HY000".parse().unwrap()), None] {
                assert_eq!(
                    storage_error_status(Kind::Unknown, state, true, false, message),
                    Status::InternalServerError,
                    "{message}"
                );
            }
        }
    }
}

pub trait MapResult<S> {
    fn map_res(self, msg: &str) -> Result<S, Error>;
}

impl<S, E: Into<Error>> MapResult<S> for Result<S, E> {
    fn map_res(self, msg: &str) -> Result<S, Error> {
        self.map_err(|e| e.into().with_msg(msg))
    }
}

impl<E: Into<Error>> MapResult<()> for Result<usize, E> {
    fn map_res(self, msg: &str) -> Result<(), Error> {
        self.and(Ok(())).map_res(msg)
    }
}

impl<S> MapResult<S> for Option<S> {
    fn map_res(self, msg: &str) -> Result<S, Error> {
        self.ok_or_else(|| Error::new(msg, ""))
    }
}

const fn has_source<T>(e: T) -> Option<T> {
    Some(e)
}
fn no_source<T, S>(_: T) -> Option<S> {
    None
}

fn serialize(e: &impl Serialize, _msg: &str) -> String {
    serde_json::to_string(e).unwrap()
}

/// This will serialize the default ApiErrorResponse
/// It will add the needed fields which are mostly empty or have multiple copies of the message
/// This is more efficient than having a larger struct and use the Serialize derive
/// It also prevents using `json!()` calls to create the final output
impl Serialize for ApiErrorResponse<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(serde::Serialize)]
        struct ErrorModel<'a> {
            message: &'a str,
            object: &'static str,
        }

        let mut state = serializer.serialize_struct("ApiErrorResponse", 9)?;

        state.serialize_field("message", self.0.message)?;

        let validation_errors = std::collections::HashMap::from([("", vec![self.0.message])]);
        state.serialize_field("validationErrors", &validation_errors)?;

        let error_model = ErrorModel {
            message: self.0.message,
            object: "error",
        };
        state.serialize_field("errorModel", &error_model)?;

        state.serialize_field("error", "")?;
        state.serialize_field("error_description", "")?;
        state.serialize_field("exceptionMessage", &None::<()>)?;
        state.serialize_field("exceptionStackTrace", &None::<()>)?;
        state.serialize_field("innerExceptionMessage", &None::<()>)?;
        state.serialize_field("object", "error")?;

        state.end()
    }
}

/// This will serialize the smaller CompactApiErrorResponse
/// It will add the needed fields which are mostly empty
/// This is more efficient than having a larger struct and use the Serialize derive
/// It also prevents using `json!()` calls to create the final output
impl Serialize for CompactApiErrorResponse<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("CompactApiErrorResponse", 6)?;

        state.serialize_field("message", self.0.message)?;
        state.serialize_field("validationErrors", &None::<()>)?;
        state.serialize_field("exceptionMessage", &None::<()>)?;
        state.serialize_field("exceptionStackTrace", &None::<()>)?;
        state.serialize_field("innerExceptionMessage", &None::<()>)?;
        state.serialize_field("object", "error")?;

        state.end()
    }
}

/// Main API Error struct template
/// This struct which we can be used by both ApiErrorResponse and CompactApiErrorResponse
/// is small and doesn't contain unneeded empty fields. This is more memory efficient, but also less code to compile
struct ApiErrorMsg<'a> {
    message: &'a str,
}
/// Default API Error response struct
/// The custom serialization adds all other needed fields
struct ApiErrorResponse<'a>(ApiErrorMsg<'a>);
/// Compact API Error response struct used for some newer error responses
/// The custom serialization adds all other needed fields
struct CompactApiErrorResponse<'a>(ApiErrorMsg<'a>);

fn api_error(_: &impl std::any::Any, msg: &str) -> String {
    let response = ApiErrorMsg {
        message: msg,
    };
    serde_json::to_string(&ApiErrorResponse(response)).unwrap()
}

fn compact_api_error(_: &impl std::any::Any, msg: &str) -> String {
    let response = ApiErrorMsg {
        message: msg,
    };
    serde_json::to_string(&CompactApiErrorResponse(response)).unwrap()
}

//
// Rocket responder impl
//
use std::io::Cursor;

use rocket::{
    http::{ContentType, Status},
    request::Request,
    response::{self, Responder, Response},
};

impl Responder<'_, 'static> for Error {
    fn respond_to(self, _: &Request<'_>) -> response::Result<'static> {
        if !self.silent {
            match self.kind {
                ErrorKind::Empty(_) | ErrorKind::Simple(_) | ErrorKind::Compact(_) => {} // Don't print the error in this situation
                _ => error!(target: "error", "{self:#?}"),
            }
        }

        let code = Status::from_code(self.code).unwrap_or(Status::BadRequest);
        if code == Status::ServiceUnavailable {
            return unavailable_response();
        }
        let body = self.to_string();
        Response::build().status(code).header(ContentType::JSON).sized_body(Some(body.len()), Cursor::new(body)).ok()
    }
}

// Rocket discards request-guard errors' bodies. Use the same response for the
// pool, authentication guards, and dependency failures returned by handlers.
#[catch(503)]
pub(crate) fn service_unavailable() -> Error {
    Error::new_msg("Authentication dependency unavailable").with_code(Status::ServiceUnavailable.code)
}

fn unavailable_response() -> response::Result<'static> {
    const BODY: &str = r#"{"error":"temporarily_unavailable"}"#;
    Response::build()
        .status(Status::ServiceUnavailable)
        .header(ContentType::JSON)
        .raw_header("Retry-After", "5")
        .raw_header("Cache-Control", "no-cache, no-store, max-age=0")
        .sized_body(Some(BODY.len()), Cursor::new(BODY))
        .ok()
}

//
// Error return macros
//
#[macro_export]
macro_rules! err {
    ($kind:ident, $msg:expr) => {{
        let msg = $msg;
        error!("{msg}");
        return Err($crate::error::Error::new_msg(msg).with_kind($crate::error::ErrorKind::$kind($crate::error::$kind {})));
    }};
    ($msg:expr) => {{
        let msg = $msg;
        error!("{msg}");
        return Err($crate::error::Error::new_msg(msg));
    }};
    ($msg:expr, ErrorEvent $err_event:tt) => {{
        let msg = $msg;
        error!("{msg}");
        return Err($crate::error::Error::new_msg(msg).with_event($crate::error::ErrorEvent $err_event));
    }};
    ($usr_msg:expr, $log_value:expr) => {{
        let usr_msg = $usr_msg;
        let log_value = $log_value;
        error!("{usr_msg}. {log_value}");
        return Err($crate::error::Error::new(usr_msg, log_value));
    }};
    ($usr_msg:expr, $log_value:expr, ErrorEvent $err_event:tt) => {{
        let usr_msg = $usr_msg;
        let log_value = $log_value;
        error!("{usr_msg}. {log_value}");
        return Err($crate::error::Error::new(usr_msg, log_value).with_event($crate::error::ErrorEvent $err_event));
    }};
}

#[macro_export]
macro_rules! err_silent {
    ($msg:expr) => {{
        return Err($crate::error::Error::new_msg($msg));
    }};
    ($msg:expr, ErrorEvent $err_event:tt) => {{
        return Err($crate::error::Error::new_msg($msg).with_event($crate::error::ErrorEvent $err_event));
    }};
    ($usr_msg:expr, $log_value:expr) => {{
        return Err($crate::error::Error::new($usr_msg, $log_value));
    }};
    ($usr_msg:expr, $log_value:expr, ErrorEvent $err_event:tt) => {{
        return Err($crate::error::Error::new($usr_msg, $log_value).with_event($crate::error::ErrorEvent $err_event));
    }};
}

#[macro_export]
macro_rules! err_code {
    ($msg:expr, $err_code:expr) => {{
        let msg = $msg;
        error!("{msg}");
        return Err($crate::error::Error::new_msg(msg).with_code($err_code));
    }};
    ($usr_msg:expr, $log_value:expr, $err_code:expr) => {{
        let usr_msg = $usr_msg;
        let log_value = $log_value;
        error!("{usr_msg}. {log_value}");
        return Err($crate::error::Error::new(usr_msg, log_value).with_code($err_code));
    }};
}

#[macro_export]
macro_rules! err_discard {
    ($msg:expr, $data:expr) => {{
        std::io::copy(&mut $data.open(), &mut std::io::sink()).ok();
        return Err($crate::error::Error::new_msg($msg));
    }};
    ($usr_msg:expr, $log_value:expr, $data:expr) => {{
        std::io::copy(&mut $data.open(), &mut std::io::sink()).ok();
        return Err($crate::error::Error::new($usr_msg, $log_value));
    }};
}

#[macro_export]
macro_rules! err_json {
    ($expr:expr, $log_value:expr) => {{
        return Err(($log_value, $expr).into());
    }};
    ($expr:expr, $log_value:expr, $err_event:expr, ErrorEvent) => {{
        return Err(($log_value, $expr).into().with_event($err_event));
    }};
}

#[macro_export]
macro_rules! err_handler {
    ($expr:expr) => {{
        error!(target: "auth", "Unauthorized Error: {}", $expr);
        return ::rocket::request::Outcome::Error((::rocket::http::Status::Unauthorized, $expr));
    }};
    ($usr_msg:expr, $log_value:expr) => {{
        let usr_msg = $usr_msg;
        let log_value = $log_value;
        error!(target: "auth", "Unauthorized Error: {usr_msg}. {log_value}");
        return ::rocket::request::Outcome::Error((::rocket::http::Status::Unauthorized, usr_msg));
    }};
}
