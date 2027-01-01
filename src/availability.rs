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

/// The requirements of an operation: every key in `all`, and one of those in `any` unless it is empty.
struct Case {
    id: &'static str,
    class: Class,
    all: Keys,
    any: Keys,
}

macro_rules! operations {
    ($($name:ident = $id:literal $class:ident [$($all:ident)*] $(any [$($any:ident)*])?;)*) => {
        /// A row of AVL-01, or a branch of a row that has them. The caller selects the branch from trusted state.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum Operation {
            $($name,)*
        }

        impl Operation {
            pub(crate) const ALL: &[Self] = &[$(Self::$name,)*];

            const fn case(self) -> Case {
                match self {
                    $(Self::$name => Case {
                        id: $id,
                        class: Class::$class,
                        all: Keys::of(&[$(Key::$all,)*]),
                        any: Keys::of(&[$($(Key::$any,)*)?]),
                    },)*
                }
            }
        }
    };
}

// In the order of AVL-01, to compare them side by side.
operations! {
    // Identity and accounts
    Pre = "PRE" Request [Q];
    ChalPasskey = "CHAL.passkey" Request [W F];
    ChalSso = "CHAL.sso" Request [W P];
    LoginPlain = "LOGIN.plain" Request [W];
    LoginFactor = "LOGIN.factor" Request [W F];
    LoginMail = "LOGIN.mail" Request [W M];
    LoginBoth = "LOGIN.both" Request [W F M];
    DevicePlain = "DEVICE.plain" Request [W];
    DeviceFactor = "DEVICE.factor" Request [W F];
    DeviceMail = "DEVICE.mail" Request [W M];
    DeviceBoth = "DEVICE.both" Request [W F M];
    PasskeyNormal = "PASSKEY.normal" Request [W F];
    PasskeyMail = "PASSKEY.mail" Request [W F M];
    PersonalNormal = "PERSONAL.normal" Request [W];
    PersonalMail = "PERSONAL.mail" Request [W M];
    OrgKey = "ORGKEY" Request [W];
    Start = "START" Request [W P];
    Callback = "CALLBACK" Request [W];
    SsoPlain = "SSO.plain" Request [W P];
    SsoFactor = "SSO.factor" Request [W P F];
    SsoMail = "SSO.mail" Request [W P M];
    SsoBoth = "SSO.both" Request [W P F M];
    MfaIssue = "MFA.issue" Request [W F M];
    MfaProve = "MFA.prove" Request [W F];
    Refresh = "REFRESH" Request [W];
    Federated = "FEDERATED" Request [W P];
    Request = "REQUEST" Request [W];
    Poll = "POLL" Request [Q];
    RegisterMail = "REGISTER.mail" Request [W M];
    RegisterEnroll = "REGISTER.enroll" Request [W F];
    RegisterLocal = "REGISTER.local" Request [W];
    MailSend = "MAIL.send" Request [W M];
    MailLocal = "MAIL.local" Request [W];
    ProofVerify = "PROOF.verify" Request [W F];
    ProofPassword = "PROOF.password" Request [W];
    FactorIssue = "FACTOR.issue" Request [W F M];
    FactorVerify = "FACTOR.verify" Request [W F];
    FactorRemove = "FACTOR.remove" Request [W];
    Account = "ACCOUNT" Request [W];
    Rotate = "ROTATE" Request [W];
    RelayRemote = "RELAY.remote" Request [W L];
    RelayLocal = "RELAY.local" Request [W];

    // Data and administration
    Sync = "SYNC" Request [Q];
    Read = "READ" Request [Q];
    Edit = "EDIT" Request [W];
    Compound = "COMPOUND" Request [W];
    Shared = "SHARED" Request [W];
    Import = "IMPORT" Request [W];
    OrgMail = "ORG.mail" Request [W M];
    OrgLocal = "ORG.local" Request [W];
    InviteMixed = "INVITE.mixed" Request [W];
    InviteCleanup = "INVITE.cleanup" Request [W M AW SW];
    InviteMail = "INVITE.mail" Request [W M];
    InviteLocal = "INVITE.local" Request [W];
    Recover = "RECOVER" Request [W M];
    Contact = "CONTACT" Request [W];
    View = "VIEW" Request [Q];
    EmergencyReject = "EMERGENCY.reject" Request [W];
    EmergencyMail = "EMERGENCY.mail" Request [W M];
    EmergencyLocal = "EMERGENCY.local" Request [W];
    Events = "EVENTS" Request [W];
    AdminRead = "ADMINREAD" Request [Q];
    AdminMail = "ADMIN.mail" Request [W M];
    AdminLocal = "ADMIN.local" Request [W];
    Config = "CONFIG" Managed [];
    Backup = "BACKUP" Managed [];
    Test = "TEST" Excluded [];

    // Files and Sends
    Send = "SEND" Request [W];
    RecipientIssue = "RECIPIENT.issue" Request [W M];
    RecipientCheck = "RECIPIENT.check" Request [W];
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
    ADel = "ADEL" Request [W AW];
    SDel = "SDEL" Request [W SW];
    UserDel = "USERDEL" Request [W AW SW];

    // Delivery, jobs and service endpoints
    HubOpen = "HUB.open" Upgrade [Q H];
    HubKeep = "HUB.keep" Socket [];
    AnonOpen = "ANON.open" Upgrade [Q H];
    AnonKeep = "ANON.keep" Socket [];
    Local = "LOCAL" Effect [W H];
    Bus = "BUS" Effect [W B];
    Push = "PUSH" Effect [W L];
    NoticeRequest = "NOTICE.request" Effect [W M];
    NoticeWorker = "NOTICE.worker" Effect [W J M];
    Jp = "JP" Job [W J SW];
    Jt = "JT" Job [W J AW];
    Jm = "JM" Job [W J M];
    Ja = "JA" Job [W J];
    JrMail = "JR.mail" Job [W J M];
    JrLocal = "JR.local" Job [W J];
    Jc = "JC" Job [W J];
    Alive = "ALIVE" Request [Q];
    Live = "LIVE" Liveness [];
    Ready = "READY" Readiness [];
    Info = "INFO" Request [];
    Web = "WEB" Request [X];
    IconRedirect = "ICON.redirect" Request [X];
    IconRead = "ICON.read" Request [X];
    IconFill = "ICON.fill" Request [X];
    BreachRemote = "BREACH.remote" Request [Q X];
    BreachManual = "BREACH.manual" Request [Q];
}

impl Operation {
    /// The ID in AVL-01 without its `AVL01.` prefix.
    pub(crate) const fn id(self) -> &'static str {
        self.case().id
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

/// What a replica knows at the moment of a decision.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Evidence {
    pub(crate) standing: Standing,
    pub(crate) verified: Keys,
    /// Keys of features that the deployment doesn't use. Their absence doesn't impair the replica,
    /// but they aren't verified either, so an operation that needs one is still refused.
    pub(crate) disabled: Keys,
    /// The last policy pull failed, while `C` is still verified.
    pub(crate) missed_pull: bool,
    /// An admitted peer is gone.
    pub(crate) lost_peer: bool,
}

impl Evidence {
    /// The verified keys without those that other evidence contradicts.
    const fn held(&self) -> Keys {
        let held = self.verified.without(self.disabled);
        if held.contains(Keys::of(&[Key::Q])) {
            held
        } else {
            held.without(Keys::of(&[Key::W]))
        }
    }

    /// The first state that applies, so a replica is always in exactly one.
    pub(crate) const fn mode(&self) -> Mode {
        const BOUNDED_GRANT: Keys = Keys::of(&[Key::A, Key::T]);
        const ADMISSION: Keys = Keys::of(&[Key::A, Key::T, Key::K, Key::C]);

        let held = self.held();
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
        let impaired = !held.contains(Keys::ALL.without(self.disabled).without(Keys::of(&[Key::V])));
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
    /// Whether the age permits `C` at this time. It no longer does at the cutoff itself.
    pub(crate) fn is_current(&self, now: Duration) -> bool {
        self.activation_guaranteed && now < self.expires.min(self.last_verified.saturating_add(self.max_age))
    }
}

pub(crate) trait AvailabilityPolicy {
    fn capabilities(&self) -> &'static [Capability];

    /// Decides about an operation together with the steps that it can't succeed without, such as the proof with
    /// a one-time code for deleting an account. Optional notices aren't such steps, they have their own decision.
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

        let Case {
            class,
            all,
            any,
            ..
        } = operation.case();

        if matches!(evidence.mode(), Mode::Isolated | Mode::Recovering) {
            return class.refused();
        }

        let held = evidence.held();
        let lacks_requirement = !held.contains(all)
            || (!any.is_empty() && !held.intersects(any))
            || steps.iter().any(|step| !self.evaluate(*step, &[], evidence).admits());

        match class {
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
