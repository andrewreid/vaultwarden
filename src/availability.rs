//! Decides what a replica may do while some of its dependencies fail.
//! See docs/ha/AVL-02-availability-policy.md. The operations and their requirements are those of
//! docs/ha/AVL-01-operation-matrix.md, and a test fails when the two differ.
//!
//! Nothing here reads a clock, a setting or a dependency. The caller supplies what it has verified.

use std::time::Duration;

use rocket::http::Status;

use crate::provider::Capability;

/// Something that a replica has to verify before it can rely on it, named as in AVL-01.
/// A key whose state is unknown, expired, contradictory or of another scope is not verified.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Key {
    /// Authority: this side serves, with the previous one fenced.
    A,
    /// Trusted time that bounds the grant.
    T,
    /// Deployment, signing key, origin, build and schema match.
    K,
    /// Configuration release or policy revision is current.
    C,
    /// Complete reads from the writer.
    Q,
    /// Durable commits on the writer. Implies `Q`.
    W,
    /// Readable attachments.
    AR,
    /// Readable Send files.
    SR,
    /// Proof of the exact file version of a grant without SQL.
    V,
    /// Writable and recoverable attachments.
    AW,
    /// Writable and recoverable Send files.
    SW,
    /// Scratch space for uploads.
    U,
    /// Notification bus between replicas.
    B,
    /// Local notification hub.
    H,
    /// Identity provider.
    P,
    /// The required factor and its state.
    F,
    /// Mail transport.
    M,
    /// Push relay.
    L,
    /// Job store, and after claiming a run also its claim.
    J,
    /// The auxiliary path of this operation, such as a web asset or the breach lookup.
    X,
}

impl Key {
    pub(crate) const ALL: [Self; 20] = [
        Self::A,
        Self::T,
        Self::K,
        Self::C,
        Self::Q,
        Self::W,
        Self::AR,
        Self::SR,
        Self::V,
        Self::AW,
        Self::SW,
        Self::U,
        Self::B,
        Self::H,
        Self::P,
        Self::F,
        Self::M,
        Self::L,
        Self::J,
        Self::X,
    ];
}

/// A set of keys.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Keys(u32);

impl Keys {
    pub(crate) const ALL: Self = Self::of(&Key::ALL);

    pub(crate) const fn of(keys: &[Key]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < keys.len() {
            bits |= 1 << keys[i] as u32;
            i += 1;
        }
        Self(bits)
    }

    pub(crate) const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    const fn contains(self, other: Self) -> bool {
        other.without(self).is_empty()
    }

    const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// What kind of work an operation is. This determines its outcomes, the requirements only choose between them.
#[derive(Clone, Copy)]
enum Class {
    Request,
    /// A new connection to a hub.
    Upgrade,
    /// An established connection to a hub.
    Socket,
    /// An optional effect of other work. Losing it never undoes that work.
    Effect,
    Job,
    /// An action that a managed deployment doesn't offer.
    Managed,
    /// A route that isn't part of an HA build.
    Excluded,
    Liveness,
    Readiness,
}

impl Class {
    /// The outcome on a replica that is admitted and has all that the operation needs.
    const fn admitted(self) -> Outcome {
        match self {
            Self::Request | Self::Upgrade | Self::Socket | Self::Effect | Self::Liveness => Outcome::Allow,
            Self::Job => Outcome::Run,
            Self::Managed | Self::Excluded => Outcome::Unsupported,
            Self::Readiness => Outcome::Report,
        }
    }

    /// The outcome on a replica that isn't admitted, and of an operation that lacks a requirement.
    /// AVL-01 has the same outcome for an isolated and a recovering replica in every row.
    const fn refused(self) -> Outcome {
        match self {
            Self::Request | Self::Upgrade | Self::Managed => Outcome::TempError,
            Self::Socket => Outcome::Close,
            Self::Effect => Outcome::Skip,
            Self::Job => Outcome::Defer,
            Self::Excluded => Outcome::Unsupported,
            Self::Liveness => Outcome::Allow,
            Self::Readiness => Outcome::Report,
        }
    }
}

/// A selector that decides which branch of a login applies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fact {
    Required,
    /// Established from trusted state. A failed lookup is `Unresolved`.
    NotRequired,
    Unresolved,
}

impl<E> From<Result<bool, E>> for Fact {
    fn from(required: Result<bool, E>) -> Self {
        match required {
            Ok(true) => Self::Required,
            Ok(false) => Self::NotRequired,
            Err(_) => Self::Unresolved,
        }
    }
}

/// The branch of a login that its facts selected. Only the functions of `Operation` that take these facts can create
/// it, and nothing outside of this module can see or exchange the branch in it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Login(LoginBranch);

impl Login {
    const fn case(self) -> Case {
        self.0.case()
    }
}

/// How the user proves that they may do one of the actions that accept a password or a one-time code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Proof {
    /// This action has no such proof, like a change of the profile or the deletion of a user by an admin.
    NotRequired,
    Password,
    OneTimeCode,
    Unresolved,
}

impl Proof {
    const fn step(self) -> Option<Operation> {
        match self {
            Self::NotRequired => None,
            Self::Password => Some(Operation::ProofPassword),
            Self::OneTimeCode => Some(Operation::ProofVerify),
            Self::Unresolved => Some(Operation::Unresolved(Unresolved::Proof)),
        }
    }
}

/// The requirements of an operation: every key in `all`, and one of those in `any` unless it is empty.
struct Case {
    id: &'static str,
    class: Class,
    all: Keys,
    any: Keys,
}

macro_rules! table {
    (
        $(#[$meta:meta])*
        $visibility:vis enum $table:ident $(+ $other:ident)* {$(
            $name:ident $(($choice:ident))? = $id:literal $class:ident [$($all:ident)*] $(any [$($any:ident)*])?
            $(when $selector:literal)?;
        )*}
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        $visibility enum $table {
            $($(#[doc = $selector])? $name $(($choice))?,)*
            $($other($other),)*
        }

        impl $table {
            /// Every row with its selector, without a proof where it has a choice.
            #[cfg(test)]
            const ALL: &[(Self, Option<&str>)] = &[$((
                Self::$name $(($choice::NotRequired))?,
                selector(&[$($selector)?]),
            ),)*];

            const fn case(self) -> Case {
                match self {
                    $(Self::$name { .. } => Case {
                        id: $id,
                        class: Class::$class,
                        all: Keys::of(&[$(Key::$all,)*]),
                        any: Keys::of(&[$($(Key::$any,)*)?]),
                    },)*
                    $(Self::$other(other) => other.case(),)*
                }
            }
        }
    };
}

#[cfg(test)]
const fn selector(selector: &[&'static str]) -> Option<&'static str> {
    match selector {
        [selector] => Some(*selector),
        _ => None,
    }
}

// The tables are in the order of AVL-01, to compare them side by side.

table! {
    /// The branches of LOGIN, DEVICE, PASSKEY, PERSONAL and SSO.
    enum LoginBranch {
        LoginPlain = "LOGIN.plain" Request [W]
            when "Neither factor nor mail";
        LoginFactor = "LOGIN.factor" Request [W F]
            when "Factor only";
        LoginMail = "LOGIN.mail" Request [W M]
            when "Mail only";
        LoginBoth = "LOGIN.both" Request [W F M]
            when "Factor and mail";
        DevicePlain = "DEVICE.plain" Request [W]
            when "Neither factor nor mail";
        DeviceFactor = "DEVICE.factor" Request [W F]
            when "Factor only";
        DeviceMail = "DEVICE.mail" Request [W M]
            when "Mail only";
        DeviceBoth = "DEVICE.both" Request [W F M]
            when "Factor and mail";
        PasskeyNormal = "PASSKEY.normal" Request [W F]
            when "No required device mail";
        PasskeyMail = "PASSKEY.mail" Request [W F M]
            when "Required device mail";
        PersonalNormal = "PERSONAL.normal" Request [W]
            when "No required device mail";
        PersonalMail = "PERSONAL.mail" Request [W M]
            when "Required device mail";
        SsoPlain = "SSO.plain" Request [W P]
            when "Neither factor nor mail";
        SsoFactor = "SSO.factor" Request [W P F]
            when "Factor only";
        SsoMail = "SSO.mail" Request [W P M]
            when "Mail only";
        SsoBoth = "SSO.both" Request [W P F M]
            when "Factor and mail";
    }
}

table! {
    /// The rows with branches, to refuse one of which the branch is unknown.
    /// The hubs aren't here, as a connection is known to be new or established.
    pub(crate) enum Unresolved {
        Chal = "CHAL.unresolved" Request [];
        Login = "LOGIN.unresolved" Request [];
        Device = "DEVICE.unresolved" Request [];
        Passkey = "PASSKEY.unresolved" Request [];
        Personal = "PERSONAL.unresolved" Request [];
        Sso = "SSO.unresolved" Request [];
        Mfa = "MFA.unresolved" Request [];
        Register = "REGISTER.unresolved" Request [];
        Mail = "MAIL.unresolved" Request [];
        Proof = "PROOF.unresolved" Request [];
        Factor = "FACTOR.unresolved" Request [];
        Relay = "RELAY.unresolved" Request [];
        Org = "ORG.unresolved" Request [];
        Invite = "INVITE.unresolved" Request [];
        Emergency = "EMERGENCY.unresolved" Request [];
        Admin = "ADMIN.unresolved" Request [];
        Recipient = "RECIPIENT.unresolved" Request [];
        Notice = "NOTICE.unresolved" Effect [];
        Jr = "JR.unresolved" Job [];
        Icon = "ICON.unresolved" Request [];
        Breach = "BREACH.unresolved" Request [];
    }
}

table! {
    /// A row of AVL-01, or a branch of a row that has them. The caller selects the branch from trusted state.
    /// `Unresolved` is for a row whose branch can't be determined, and always refused.
    pub(crate) enum Operation + Login + Unresolved {
        // Identity and accounts
        Pre = "PRE" Request [Q];
        ChalPasskey = "CHAL.passkey" Request [W F]
            when "Passkey assertion options";
        ChalSso = "CHAL.sso" Request [W P]
            when "SSO prevalidation";
        OrgKey = "ORGKEY" Request [W];
        Start = "START" Request [W P];
        Callback = "CALLBACK" Request [W];
        MfaIssue = "MFA.issue" Request [W F M]
            when "Send email login code";
        MfaProve = "MFA.prove" Request [W F]
            when "All other prompts or checks, including a previously issued email code";
        Refresh = "REFRESH" Request [W];
        Federated = "FEDERATED" Request [W P];
        Request = "REQUEST" Request [W];
        Poll = "POLL" Request [Q];
        RegisterMail = "REGISTER.mail" Request [W M]
            when "Mail-enabled verification request with signup verification, or mail-enabled initial password or JIT completion";
        RegisterEnroll = "REGISTER.enroll" Request [W F]
            when "Registration finish with mandatory factor activation";
        RegisterLocal = "REGISTER.local" Request [W]
            when "All other registration paths, including finish with only optional welcome mail";
        MailSend = "MAIL.send" Request [W M]
            when "Mail-enabled address change token, verification, deletion link, hint or protected OTP request";
        MailLocal = "MAIL.local" Request [W]
            when "Intentionally local address token or displayed hint with mail disabled";
        ProofVerify = "PROOF.verify" Request [W F]
            when "Protected OTP validation or passkey options with either proof method";
        ProofPassword = "PROOF.password" Request [W]
            when "Other protected lookups with password, including standalone password check";
        FactorIssue = "FACTOR.issue" Request [W F M]
            when "Send enrollment email code";
        FactorVerify = "FACTOR.verify" Request [W F]
            when "All other challenge generation, activation, credential creation or update, or credential deletion with protected OTP";
        FactorRemove = "FACTOR.remove" Request [W]
            when "Disable or delete with independently valid management token or password";
        Account(Proof) = "ACCOUNT" Request [W];
        Rotate = "ROTATE" Request [W];
        RelayRemote = "RELAY.remote" Request [W L]
            when "Enabled push registration on a push device with nonempty token, or enabled clear with stored relay ID";
        RelayLocal = "RELAY.local" Request [W]
            when "All other accepted registration or clearing paths, including a configured no-op";

        // Data and administration
        Sync = "SYNC" Request [Q];
        Read = "READ" Request [Q];
        Edit = "EDIT" Request [W];
        Compound = "COMPOUND" Request [W];
        Shared = "SHARED" Request [W];
        Import = "IMPORT" Request [W];
        OrgMail = "ORG.mail" Request [W M]
            when "Mail enabled and reinvite, accept or confirm, including bulk variants";
        OrgLocal(Proof) = "ORG.local" Request [W]
            when "Every other ORG action, including revoke, leave, demote, remove and policy enforcement";
        InviteMixed = "INVITE.mixed" Request [W]
            when "Directory import combines access removal with mailed invitations, under the post-commit rule below";
        InviteCleanup = "INVITE.cleanup" Request [W M AW SW]
            when "Mailed invitation with possible new-user deletion on failure";
        InviteMail = "INVITE.mail" Request [W M]
            when "Mailed invitation with account cascade excluded through commit";
        InviteLocal = "INVITE.local" Request [W]
            when "No mailed invitations, including directory revocation or overwrite alone";
        Recover = "RECOVER" Request [W M];
        Contact = "CONTACT" Request [W];
        View = "VIEW" Request [Q];
        EmergencyReject = "EMERGENCY.reject" Request [W]
            when "Reject initiated or approved recovery, with or without mail";
        EmergencyMail = "EMERGENCY.mail" Request [W M]
            when "Mail enabled and invite, reinvite, accept, confirm, initiate or approve";
        EmergencyLocal = "EMERGENCY.local" Request [W]
            when "Edit, remove, takeover password change, or any remaining non-mail transition except rejection";
        Events = "EVENTS" Request [W];
        AdminRead = "ADMINREAD" Request [Q];
        AdminMail = "ADMIN.mail" Request [W M]
            when "Mail-enabled invite, resend or SMTP test";
        AdminLocal = "ADMIN.local" Request [W]
            when "All other ADMIN actions, including disable, deauthorize, remove factor or unlink";
        Config = "CONFIG" Managed [];
        Backup = "BACKUP" Managed [];
        Test = "TEST" Excluded [];

        // Files and Sends
        Send = "SEND" Request [W];
        RecipientIssue = "RECIPIENT.issue" Request [W M]
            when "Send recipient needs a fresh email code issued";
        RecipientCheck = "RECIPIENT.check" Request [W]
            when "Other Send token paths, including password, checking an existing code or waiting within resend suppression";
        Text = "TEXT" Request [W];
        Meta = "META" Request [W];
        ARes = "ARES" Request [W AW];
        SRes = "SRES" Request [W SW];
        AUp = "AUP" Request [W AW AR U];
        SUp = "SUP" Request [W SW SR U];
        AGrant = "AGRANT" Request [W AR];
        SGrant = "SGRANT" Request [W SR];
        ABytes = "ABYTES" Request [AR] any [Q V];
        SBytes = "SBYTES" Request [SR] any [Q V];
        ADel(Proof) = "ADEL" Request [W AW];
        SDel = "SDEL" Request [W SW];
        UserDel(Proof) = "USERDEL" Request [W AW SW];

        // Delivery, jobs and service endpoints
        HubOpen = "HUB.open" Upgrade [Q H]
            when "New authenticated upgrade";
        HubKeep = "HUB.keep" Socket []
            when "Existing authenticated transport";
        AnonOpen = "ANON.open" Upgrade [Q H]
            when "New anonymous upgrade";
        AnonKeep = "ANON.keep" Socket []
            when "Existing anonymous transport";
        Local = "LOCAL" Effect [W H];
        Bus = "BUS" Effect [W B];
        Push = "PUSH" Effect [W L];
        NoticeRequest = "NOTICE.request" Effect [W M]
            when "Optional notice from a request";
        NoticeWorker = "NOTICE.worker" Effect [W J M]
            when "Optional notice from a worker with current claim";
        Jp = "JP" Job [W J SW];
        Jt = "JT" Job [W J AW];
        Jm = "JM" Job [W J M];
        Ja = "JA" Job [W J];
        JrMail = "JR.mail" Job [W J M]
            when "Reminder job with mail enabled";
        JrLocal = "JR.local" Job [W J]
            when "Reminder date handling with mail intentionally disabled";
        Jc = "JC" Job [W J];
        Alive = "ALIVE" Request [Q];
        Live = "LIVE" Liveness [];
        Ready = "READY" Readiness [];
        Info = "INFO" Request [];
        Web = "WEB" Request [X];
        IconRedirect = "ICON.redirect" Request [X]
            when "External handler, X checks redirect configuration";
        IconRead = "ICON.read" Request [X]
            when "Internal hit or definitive local miss without cache changes, X checks cache read";
        IconFill = "ICON.fill" Request [X]
            when "Any internal fetch, fill or removal, X checks the selected fetch and cache operations";
        BreachRemote = "BREACH.remote" Request [Q X]
            when "HIBP API key configured";
        BreachManual = "BREACH.manual" Request [Q]
            when "No HIBP key configured";
    }
}

impl Operation {
    /// The ID in AVL-01 without its `AVL01.` prefix.
    pub(crate) const fn id(self) -> &'static str {
        self.case().id
    }

    /// A password login. `device_mail` is the mail that a session for a new device can require.
    pub(crate) const fn login(factor: Fact, device_mail: Fact) -> Self {
        const BRANCHES: [LoginBranch; 4] =
            [LoginBranch::LoginPlain, LoginBranch::LoginFactor, LoginBranch::LoginMail, LoginBranch::LoginBoth];
        Self::select(Unresolved::Login, factor, device_mail, BRANCHES)
    }

    /// A login that another device approved.
    pub(crate) const fn device(factor: Fact, device_mail: Fact) -> Self {
        const BRANCHES: [LoginBranch; 4] =
            [LoginBranch::DevicePlain, LoginBranch::DeviceFactor, LoginBranch::DeviceMail, LoginBranch::DeviceBoth];
        Self::select(Unresolved::Device, factor, device_mail, BRANCHES)
    }

    /// An SSO login. `mail` also covers a changed address at the provider.
    pub(crate) const fn sso(factor: Fact, mail: Fact) -> Self {
        const BRANCHES: [LoginBranch; 4] =
            [LoginBranch::SsoPlain, LoginBranch::SsoFactor, LoginBranch::SsoMail, LoginBranch::SsoBoth];
        Self::select(Unresolved::Sso, factor, mail, BRANCHES)
    }

    /// A passkey login, which always needs the factor state.
    pub(crate) const fn passkey(device_mail: Fact) -> Self {
        match device_mail {
            Fact::NotRequired => Self::Login(Login(LoginBranch::PasskeyNormal)),
            Fact::Required => Self::Login(Login(LoginBranch::PasskeyMail)),
            Fact::Unresolved => Self::Unresolved(Unresolved::Passkey),
        }
    }

    /// A login with a personal API key, which has no factor.
    pub(crate) const fn personal(device_mail: Fact) -> Self {
        match device_mail {
            Fact::NotRequired => Self::Login(Login(LoginBranch::PersonalNormal)),
            Fact::Required => Self::Login(Login(LoginBranch::PersonalMail)),
            Fact::Unresolved => Self::Unresolved(Unresolved::Personal),
        }
    }

    const fn select(
        row: Unresolved,
        factor: Fact,
        mail: Fact,
        [plain, with_factor, with_mail, with_both]: [LoginBranch; 4],
    ) -> Self {
        let branch = match (factor, mail) {
            (Fact::Unresolved, _) | (_, Fact::Unresolved) => return Self::Unresolved(row),
            (Fact::NotRequired, Fact::NotRequired) => plain,
            (Fact::Required, Fact::NotRequired) => with_factor,
            (Fact::NotRequired, Fact::Required) => with_mail,
            (Fact::Required, Fact::Required) => with_both,
        };
        Self::Login(Login(branch))
    }

    /// Whether these keys are all that the operation and its proof need.
    fn is_satisfied(self, held: Keys) -> bool {
        let case = self.case();
        let proof = match self {
            Self::Unresolved(_) => return false,
            Self::Account(proof) | Self::OrgLocal(proof) | Self::ADel(proof) | Self::UserDel(proof) => proof.step(),
            _ => None,
        };
        held.contains(case.all)
            && (case.any.is_empty() || held.intersects(case.any))
            && proof.is_none_or(|proof| proof.is_satisfied(held))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    /// Attempt the operation. Its own checks can still reject it.
    Allow,
    /// Do the due work of a job.
    Run,
    /// Answer with the capabilities of this replica, including those that it lacks.
    Report,
    /// Connect or stay connected, but expect to miss notifications.
    Degraded,
    /// Fail as a service, never as a rejected credential or an empty result.
    TempError,
    /// This deployment never offers the operation.
    Unsupported,
    /// Leave the work of a job for later.
    Defer,
    /// Drop an optional effect for good.
    Skip,
    /// Disconnect.
    Close,
}

impl Outcome {
    /// Whether the operation may be attempted.
    pub(crate) const fn admits(self) -> bool {
        matches!(self, Self::Allow | Self::Run | Self::Report | Self::Degraded)
    }

    /// The status that AVL-01 proposes for a request with this outcome, if the outcome decides the response.
    /// Clients log out and can erase their data on 401, 403 and `invalid_grant`, which needs status 400.
    pub(crate) const fn status(self) -> Option<Status> {
        match self {
            Self::TempError => Some(Status::ServiceUnavailable),
            Self::Unsupported => Some(Status::BadRequest),
            _ => None,
        }
    }
}

/// The admission of this replica by the controller, as far as it has been observed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Standing {
    /// A fence is in force. Stays until an explicit release, whatever else is verified again.
    Fenced,
    /// Without a grant since the start or since the release of a fence.
    Ungranted,
    /// Holds a grant, but doesn't serve yet or not anymore.
    Granted,
    /// Holds a grant and serves.
    Admitted,
}

/// The state of a replica. AVL-01 also has offline, which only an observer outside of the replica can see.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mode {
    Online,
    Degraded,
    Isolated,
    Recovering,
}

/// Something that a deployment or a replica can be configured without. Nothing else can be, as every profile needs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Feature {
    /// `SSO_ENABLED`
    Sso,
    /// An SMTP server or `USE_SENDMAIL`
    Mail,
    /// `PUSH_ENABLED`
    Push,
    /// `JOB_POLL_INTERVAL_MS`, which is 0 on a replica that leaves the jobs to others
    Jobs,
    /// `ENABLE_WEBSOCKET`
    WebSocket,
}

impl Feature {
    const fn key(self) -> Key {
        match self {
            Self::Sso => Key::P,
            Self::Mail => Key::M,
            Self::Push => Key::L,
            Self::Jobs => Key::J,
            Self::WebSocket => Key::H,
        }
    }
}

/// What a replica knows at the moment of a decision.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Evidence {
    standing: Standing,
    held: Keys,
    unused: Keys,
    missed_pull: bool,
    lost_peer: bool,
}

impl Evidence {
    /// Takes the keys that are verified. What contradicts other evidence doesn't count: `W` without `Q`, and the key of
    /// an unused feature. Such a key doesn't impair the replica, but an operation that needs it is still refused.
    pub(crate) fn new(standing: Standing, verified: Keys, unused: &[Feature]) -> Self {
        let unused = Keys::of(&unused.iter().map(|feature| feature.key()).collect::<Vec<_>>());
        let held = verified.without(unused);
        Self {
            standing,
            held: if held.contains(Keys::of(&[Key::Q])) {
                held
            } else {
                held.without(Keys::of(&[Key::W]))
            },
            unused,
            missed_pull: false,
            lost_peer: false,
        }
    }

    /// The last pull of a distributed policy failed. Without a current age this loses `C`, whatever was verified before.
    pub(crate) fn with_missed_pull(self, age: &PolicyAge, now: Duration) -> Self {
        Self {
            missed_pull: true,
            ..self.with_policy_age(age, now)
        }
    }

    pub(crate) fn with_policy_age(self, age: &PolicyAge, now: Duration) -> Self {
        Self {
            held: if age.is_current(now) {
                self.held
            } else {
                self.held.without(Keys::of(&[Key::C]))
            },
            ..self
        }
    }

    /// An admitted peer is gone.
    pub(crate) const fn with_lost_peer(self) -> Self {
        Self {
            lost_peer: true,
            ..self
        }
    }

    /// The first state that applies, so a replica is always in exactly one.
    pub(crate) const fn mode(&self) -> Mode {
        const BOUNDED_GRANT: Keys = Keys::of(&[Key::A, Key::T]);
        const ADMISSION: Keys = Keys::of(&[Key::A, Key::T, Key::K, Key::C]);

        let held = self.held;
        let lost_grant = match self.standing {
            Standing::Fenced => true,
            Standing::Ungranted => false,
            Standing::Granted | Standing::Admitted => !held.contains(BOUNDED_GRANT),
        };
        if lost_grant {
            return Mode::Isolated;
        }
        if !matches!(self.standing, Standing::Admitted) || !held.contains(ADMISSION) {
            return Mode::Recovering;
        }

        // `V` only replaces `Q`
        let impaired = !held.contains(Keys::ALL.without(self.unused).without(Keys::of(&[Key::V])));
        if impaired || self.missed_pull || self.lost_peer {
            return Mode::Degraded;
        }
        Mode::Online
    }
}

/// How long a distributed policy stays valid without being verified again. All times are of one trusted clock.
/// The allowed age is part of the selected profile, as no value is approved yet.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PolicyAge {
    pub(crate) expires: Duration,
    pub(crate) last_verified: Duration,
    pub(crate) max_age: Duration,
    /// No other policy can become active before this replica has prepared it or is drained.
    pub(crate) activation_guaranteed: bool,
}

impl PolicyAge {
    /// Whether the age permits `C` at this time. It no longer does at the cutoff itself, nor if the policy was verified in
    /// the future, as then the times aren't of one clock.
    pub(crate) fn is_current(&self, now: Duration) -> bool {
        self.activation_guaranteed
            && self.last_verified <= now
            && now < self.expires.min(self.last_verified.saturating_add(self.max_age))
    }
}

pub(crate) trait AvailabilityPolicy {
    fn capabilities(&self) -> &'static [Capability];

    /// Decides about an operation together with the other steps that it can't succeed without, in any order. The proof
    /// is part of the operation. Optional notices aren't steps, they have their own decision.
    fn evaluate(&self, operation: Operation, steps: &[Operation], evidence: &Evidence) -> Outcome;
}

/// The policy of AVL-01.
pub(crate) struct Verified;

impl AvailabilityPolicy for Verified {
    fn capabilities(&self) -> &'static [Capability] {
        &[]
    }

    fn evaluate(&self, operation: Operation, steps: &[Operation], evidence: &Evidence) -> Outcome {
        const DELIVERY: Keys = Keys::of(&[Key::B, Key::W]);
        const SOCKET: Keys = Keys::of(&[Key::Q, Key::H, Key::B, Key::W]);

        let class = operation.case().class;
        if matches!(evidence.mode(), Mode::Isolated | Mode::Recovering) {
            return class.refused();
        }

        let held = evidence.held;
        let lacks_requirement =
            !operation.is_satisfied(held) || steps.iter().any(|step| !self.evaluate(*step, &[], evidence).admits());

        match class {
            // These don't depend on anything else
            Class::Managed | Class::Excluded | Class::Liveness | Class::Readiness => class.admitted(),
            // An established connection outlives the outage
            Class::Socket if lacks_requirement || !held.contains(SOCKET) => Outcome::Degraded,
            _ if lacks_requirement => class.refused(),
            Class::Upgrade if !held.contains(DELIVERY) => Outcome::Degraded,
            _ => class.admitted(),
        }
    }
}

/// Whether operations depend on a policy.
#[derive(Default)]
pub(crate) enum Availability<P> {
    /// There is no policy to ask. Everything runs as it always did, during an outage as well.
    #[default]
    Standalone,
    Policy(P),
}

impl<P: AvailabilityPolicy> Availability<P> {
    /// `None` means that there was no decision. Evidence is only collected for a policy.
    pub(crate) fn decide(
        &self,
        operation: Operation,
        steps: &[Operation],
        evidence: impl FnOnce() -> Evidence,
    ) -> Option<Outcome> {
        match self {
            Self::Standalone => None,
            Self::Policy(policy) => Some(policy.evaluate(operation, steps, &evidence())),
        }
    }
}

#[cfg(test)]
mod tests;
