//! Compares the operations with docs/ha/AVL-01-operation-matrix.md and runs its vectors.
//! The expectations come from the document or are written out here, never from the tables under test.

use std::{cell::Cell, collections::BTreeSet};

use super::*;

const MATRIX: &str = include_str!("../../docs/ha/AVL-01-operation-matrix.md");

const OPERATIONS: &str = "| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |";
const BRANCHES: &str = "| Branch ID | Selector | Keys | On loss |";
const KEYS: &str = "| Key | True only on this evidence | On loss |";
const MODES: &str = "| ID | State | Entry and exit |";
const COMPOSITIONS: &str = "| Operation | Protected actions | Password | One-time code | Without this proof |";
const VECTOR_TABLE: &str = "| Vector ID | Missing keys or transition | Snapshots | Expected cells |";

/// Every table of the document in order. An unknown one could be an operation table that nothing compares.
const TABLES: [&str; 15] = [
    MODES,
    KEYS,
    OPERATIONS,
    OPERATIONS,
    OPERATIONS,
    OPERATIONS,
    BRANCHES,
    COMPOSITIONS,
    BRANCHES,
    // Sources and observations, which aren't compared
    "| File | Declarations | Line to row |",
    "| Read or check | Effect and source |",
    "| Read or check | Effect and source |",
    "| Client key | Effect of the outcome |",
    "| Scope | S today and evidence | Target owner |",
    VECTOR_TABLE,
];

struct Table {
    header: &'static str,
    rows: Vec<Vec<&'static str>>,
}

fn tables() -> Vec<Table> {
    let mut tables: Vec<Table> = Vec::new();
    let mut inside = false;
    for line in MATRIX.lines().map(str::trim) {
        if !line.starts_with('|') {
            inside = false;
        } else if !inside {
            inside = true;
            tables.push(Table {
                header: line,
                rows: Vec::new(),
            });
        } else if !line.starts_with("| ---") {
            let table = tables.last_mut().unwrap();
            let row: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
            assert_eq!(row.len(), table.header.matches('|').count() - 1, "{line}");
            table.rows.push(row);
        }
    }
    tables
}

/// The rows of all tables with this header.
fn table(header: &str) -> Vec<Vec<&'static str>> {
    tables().into_iter().filter(|table| table.header == header).flat_map(|table| table.rows).collect()
}

fn key(name: &str) -> Key {
    Key::ALL.into_iter().find(|key| format!("{key:?}") == name).unwrap_or_else(|| panic!("unknown key {name}"))
}

fn keys(names: &str) -> Keys {
    Keys::of(&names.split_whitespace().map(key).collect::<Vec<_>>())
}

fn only(key: Key) -> Keys {
    Keys::of(&[key])
}

/// The 109 operations with their selectors.
fn table_under_test() -> impl Iterator<Item = (Operation, Option<&'static str>)> {
    let logins = LoginBranch::ALL.iter().map(|(branch, selector)| (Operation::Login(Login(*branch)), *selector));
    logins.chain(Operation::ALL.iter().copied())
}

fn operations() -> impl Iterator<Item = Operation> {
    table_under_test().map(|(operation, _)| operation)
}

fn operation(id: &str) -> Operation {
    let unresolved = Unresolved::ALL.iter().map(|(row, _)| Operation::Unresolved(*row));
    operations().chain(unresolved).find(|op| op.id() == id).unwrap_or_else(|| panic!("unknown operation {id}"))
}

/// The operation with this proof, if it is one of the four that have a choice.
fn with_proof(operation: Operation, proof: Proof) -> Option<Operation> {
    match operation {
        Operation::Account(_) => Some(Operation::Account(proof)),
        Operation::OrgLocal(_) => Some(Operation::OrgLocal(proof)),
        Operation::ADel(_) => Some(Operation::ADel(proof)),
        Operation::UserDel(_) => Some(Operation::UserDel(proof)),
        _ => None,
    }
}

fn word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Allow => "allow",
        Outcome::Run => "run",
        Outcome::Report => "report",
        Outcome::Degraded => "degraded",
        Outcome::TempError => "temp_error",
        Outcome::Unsupported => "unsupported",
        Outcome::Defer => "defer",
        Outcome::Skip => "skip",
        Outcome::Close => "close",
    }
}

fn letter(mode: Mode) -> &'static str {
    match mode {
        Mode::Online => "N",
        Mode::Degraded => "D",
        Mode::Isolated => "I",
        Mode::Recovering => "R",
    }
}

const STANDINGS: [Standing; 4] = [Standing::Fenced, Standing::Ungranted, Standing::Granted, Standing::Admitted];

fn without(standing: Standing, missing: Keys) -> Evidence {
    Evidence::new(standing, Keys::ALL.without(missing), &[])
}

/// An admitted replica that lacks these keys.
fn lost(names: &str) -> Evidence {
    without(Standing::Admitted, keys(names))
}

fn decide(id: &str, evidence: &Evidence) -> &'static str {
    word(Verified.evaluate(operation(id), &[], evidence))
}

/// Every set of these keys.
fn subsets(of: Keys) -> impl Iterator<Item = Keys> {
    let members: Vec<_> = Key::ALL.into_iter().filter(|key| of.contains(only(*key))).collect();
    (0_u32..1 << members.len()).map(move |bits| {
        let chosen: Vec<_> = (0..members.len()).filter(|i| bits & (1 << i) != 0).map(|i| members[i]).collect();
        Keys::of(&chosen)
    })
}

/// Every set of up to this many keys, whether they matter to an operation or not.
fn losses(up_to: u32) -> Vec<Keys> {
    (0_u32..1 << Key::ALL.len()).filter(|bits| bits.count_ones() <= up_to).map(Keys).collect()
}

/// An operation as the document has it, with the words of its cells.
struct Documented {
    id: String,
    selector: Option<&'static str>,
    required: &'static str,
    all: Keys,
    any: Keys,
    standalone: &'static str,
    online: &'static str,
    degraded: &'static str,
    isolated: &'static str,
    recovering: &'static str,
    offline: &'static str,
    on_loss: &'static str,
}

impl Documented {
    fn lacks_requirement(&self, gone: Keys) -> bool {
        self.all.intersects(gone) || (!self.any.is_empty() && gone.contains(self.any))
    }

    /// The exact word that the rules of the document lead to, for the operation with these steps.
    fn expected(&self, steps: &[&Self], standing: Standing, lost: Keys) -> &'static str {
        const GRANT: Keys = Keys::of(&[Key::A, Key::T]);
        const GATE: Keys = Keys::of(&[Key::A, Key::T, Key::K, Key::C]);
        const SOCKET: Keys = Keys::of(&[Key::Q, Key::H, Key::B, Key::W]);
        const DELIVERY: Keys = Keys::of(&[Key::B, Key::W]);

        let gone = if lost.contains(only(Key::Q)) {
            Keys(lost.0 | only(Key::W).0)
        } else {
            lost
        };
        let holder = matches!(standing, Standing::Granted | Standing::Admitted);
        if standing == Standing::Fenced || (holder && gone.intersects(GRANT)) {
            return self.isolated;
        }
        if standing != Standing::Admitted || gone.intersects(GATE) {
            return self.recovering;
        }
        if self.degraded != "check" {
            return self.degraded;
        }
        // An operation that is never offered can't be a step that succeeds
        let missing = self.lacks_requirement(gone)
            || steps.iter().any(|step| step.lacks_requirement(gone) || step.degraded == "unsupported");
        let open = ["HUB.open", "ANON.open"].contains(&self.id.as_str());
        if self.is_kept() && (missing || gone.intersects(SOCKET)) {
            "degraded"
        } else if missing {
            self.on_loss
        } else if open && gone.intersects(DELIVERY) {
            "degraded"
        } else {
            self.online
        }
    }

    fn is_kept(&self) -> bool {
        ["HUB.keep", "ANON.keep"].contains(&self.id.as_str())
    }
}

fn documented() -> Vec<Documented> {
    let branches = table(BRANCHES);
    let mut operations = Vec::new();

    for row in table(OPERATIONS) {
        let [id, _, required, standalone, online, degraded, isolated, recovering, offline, _] = row[..] else {
            unreachable!()
        };
        let mut add = |id: &str, selector, required: &'static str, on_loss| {
            let (all, any) = match required.split_once(" (") {
                _ if ["0", "excluded", "report"].contains(&required) => ("", String::new()),
                Some((all, any)) => (all, any.strip_suffix(')').unwrap().replace(" or ", " ")),
                None => (required, String::new()),
            };
            // The exception for established connections in `rule.sockets`
            let close = |cell| {
                if matches!(id, "HUB.keep" | "ANON.keep") {
                    "close"
                } else {
                    cell
                }
            };
            operations.push(Documented {
                id: id.to_owned(),
                selector,
                required,
                all: keys(all),
                any: keys(&any),
                standalone,
                online,
                degraded,
                isolated: close(isolated),
                recovering: close(recovering),
                offline,
                on_loss,
            });
        };

        if required == "branch" {
            let prefix = format!("{id}.");
            let own: Vec<_> = branches.iter().filter(|branch| branch[0].starts_with(&prefix)).collect();
            assert!(own.len() > 1, "{id} has {} branches", own.len());
            for branch in own {
                add(branch[0], Some(branch[1]), branch[2], branch[3]);
            }
        } else {
            // `rule.check` derives the outcome from the kind of row, which shows in the cell of an unadmitted replica
            add(id, None, required, isolated);
        }
    }
    operations
}

/// The documented operations next to those under test.
fn compared() -> Vec<(Documented, Operation)> {
    let documented = documented();
    let mut implemented: Vec<_> = operations().map(Operation::id).collect();
    let mut ids: Vec<_> = documented.iter().map(|doc| doc.id.as_str()).collect();
    implemented.sort_unstable();
    ids.sort_unstable();
    assert_eq!(ids, implemented);

    documented
        .into_iter()
        .map(|doc| {
            let operation = operation(&doc.id);
            (doc, operation)
        })
        .collect()
}

// The document and the tables

#[test]
fn the_document_has_the_known_structure() {
    assert_eq!(tables().iter().map(|table| table.header).collect::<Vec<_>>(), TABLES);

    let decision_table = MATRIX.split("\n## ").find(|section| section.starts_with("Decision table")).unwrap();
    let rules: Vec<_> = decision_table
        .lines()
        .filter(|line| line.starts_with(|c: char| c.is_ascii_digit()))
        .map(|line| line.splitn(3, "**").take(2).collect::<String>())
        .collect();
    assert_eq!(
        rules,
        [
            "1. `rule.standalone` Standalone",
            "2. `rule.column` Read the column.",
            "3. `rule.check` Resolve `check` in D.",
            "4. `rule.sockets` Sockets.",
            "5. `rule.effect` Choose by effect before dispatch.",
            "6. `rule.protocol` Protocol checks remain mandatory.",
        ]
    );
}

#[test]
fn keys_and_modes_match_the_document() {
    let documented: Vec<_> = table(KEYS).iter().flat_map(|row| row[0].split(", ")).collect();
    assert_eq!(documented, Key::ALL.map(|key| format!("{key:?}")));
    for (position, key) in Key::ALL.into_iter().enumerate() {
        assert_eq!(key as usize, position, "{key:?} is missing from or misplaced in Key::ALL");
    }

    let documented: Vec<_> = table(MODES).iter().map(|row| (row[0], row[1])).collect();
    assert_eq!(
        documented,
        [
            ("O", "Offline"),
            (letter(Mode::Isolated), "Isolated"),
            (letter(Mode::Recovering), "Recovering"),
            (letter(Mode::Degraded), "Degraded"),
            (letter(Mode::Online), "Online"),
        ]
    );
}

#[test]
fn operations_match_the_document() {
    for (doc, op) in &compared() {
        let id = op.id();
        let case = op.case();
        let (_, selector) = table_under_test().find(|(other, _)| other == op).unwrap();
        let name = format!("{op:?}").to_uppercase();
        assert!(
            name.split(['(', ')']).any(|part| part == id.replace('.', "").to_uppercase()),
            "{name} has the ID {id}"
        );
        assert_eq!(doc.selector, selector, "selector of {id}");
        assert_eq!((case.all, case.any), (doc.all, doc.any), "requirements of {id}");

        // The cells for N, D, I and R, and the loss of a key
        let cells = match case.class {
            Class::Request | Class::Upgrade => ["allow", "check", "temp_error", "temp_error", "temp_error"],
            Class::Socket => ["allow", "check", "close", "close", "Use socket rule"],
            Class::Effect => ["allow", "check", "skip", "skip", "skip"],
            Class::Job => ["run", "check", "defer", "defer", "defer"],
            Class::Managed => ["unsupported", "unsupported", "temp_error", "temp_error", "temp_error"],
            Class::Excluded => ["unsupported"; 5],
            Class::Liveness => ["allow"; 5],
            Class::Readiness => ["report"; 5],
        };
        assert_eq!([doc.online, doc.degraded, doc.isolated, doc.recovering, doc.on_loss], cells, "{id}");
        if doc.all.is_empty() && doc.any.is_empty() {
            let literal = match case.class {
                Class::Managed | Class::Excluded => "excluded",
                Class::Readiness => "report",
                _ => "0",
            };
            assert_eq!(doc.required, literal, "{id}");
        }

        // Nothing is lost, but the replica is in each of its modes
        for (evidence, mode, expected) in [
            (lost(""), Mode::Online, doc.online),
            (lost("").with_lost_peer(), Mode::Degraded, doc.online),
            (without(Standing::Fenced, keys("")), Mode::Isolated, doc.isolated),
            (without(Standing::Ungranted, keys("A")), Mode::Recovering, doc.recovering),
        ] {
            assert_eq!(evidence.mode(), mode);
            assert_eq!(decide(id, &evidence), expected, "AVL01.{id}.{}", letter(mode));
        }

        // Not decisions of the policy
        let absent = ["BUS", "LIVE", "READY"].contains(&id);
        let standalone = if absent {
            "absent"
        } else {
            "legacy"
        };
        assert_eq!((doc.standalone, doc.offline), (standalone, "unreachable"), "{id}");
    }

    // No branch of an unknown row, and the totals that the document states
    let rows = table(OPERATIONS);
    let conditional = rows.iter().filter(|row| row[2] == "branch").count();
    let branches = table(BRANCHES).len();
    assert_eq!((rows.len(), conditional, branches, operations().count()), (74, 23, 58, 109));
    assert_eq!(rows.len() - conditional + branches, operations().count());
    assert!(MATRIX.contains("The 74 rows give 370 HA cells and 74 standalone controls. Expanding 23 conditional rows into 58 branches gives 109 distinct operation cases, or 436 local HA decisions across N, D, I and R before injecting faults."));
}

#[test]
fn compositions_match_the_document() {
    let mut documented = BTreeSet::new();
    for row in table(COMPOSITIONS) {
        let [id, _, password, code, _] = row[..] else {
            unreachable!()
        };
        documented.insert(id);
        let operation = operation(id);
        for (cell, proof) in [(password, Proof::Password), (code, Proof::OneTimeCode)] {
            assert_eq!(cell, format!("{id} + {}", proof.step().unwrap().id()));
            assert!(with_proof(operation, proof).is_some(), "{id} has no choice of a proof");
        }
    }
    let implemented = operations().filter(|op| with_proof(*op, Proof::Password).is_some()).map(Operation::id).collect();
    assert_eq!(documented, implemented);

    // Every conditional row can be unresolved, except the hubs, where a connection is either new or established
    let rows: BTreeSet<_> = table(OPERATIONS)
        .iter()
        .filter(|row| row[2] == "branch" && !["HUB", "ANON"].contains(&row[0]))
        .map(|row| (format!("{}.unresolved", row[0]), row[6]))
        .collect();
    let implemented = Unresolved::ALL
        .iter()
        .map(|(row, _)| Operation::Unresolved(*row).id())
        .map(|id| (id.to_owned(), decide(id, &lost("").with_lost_peer())))
        .collect();
    assert_eq!(rows, implemented);
}

// The vectors

struct Vector {
    id: &'static str,
    condition: &'static str,
    /// The situations to run, in the notation of the document.
    snapshots: &'static str,
    expected: &'static [(&'static str, Outcome)],
}

const VECTORS: [Vector; 32] = [
    Vector {
        id: "bus",
        condition: "B",
        snapshots: "admitted -B",
        expected: &[
            ("EDIT.D SHARED.D SYNC.D LOCAL.D PUSH.D POLL.D ABYTES.D SBYTES.D", Outcome::Allow),
            ("BUS.D", Outcome::Skip),
            ("HUB.open.D ANON.open.D HUB.keep.D", Outcome::Degraded),
            ("JC.D", Outcome::Run),
        ],
    },
    Vector {
        id: "provider",
        condition: "P",
        snapshots: "admitted -P",
        expected: &[
            (
                "LOGIN.factor.D DEVICE.plain.D PASSKEY.normal.D PERSONAL.normal.D ORGKEY.D CHAL.passkey.D REFRESH.D SYNC.D CALLBACK.D",
                Outcome::Allow,
            ),
            ("START.D SSO.plain.D FEDERATED.D CHAL.sso.D", Outcome::TempError),
        ],
    },
    Vector {
        id: "factor",
        condition: "F",
        snapshots: "admitted -F",
        expected: &[
            ("LOGIN.factor.D DEVICE.factor.D SSO.factor.D PASSKEY.normal.D MFA.prove.D", Outcome::TempError),
            ("LOGIN.plain.D DEVICE.plain.D SSO.plain.D PERSONAL.normal.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "mail",
        condition: "M",
        snapshots: "admitted -M",
        expected: &[
            (
                "LOGIN.mail.D LOGIN.both.D MFA.issue.D RECOVER.D EMERGENCY.mail.D INVITE.mail.D INVITE.cleanup.D",
                Outcome::TempError,
            ),
            (
                "MFA.prove.D RECIPIENT.check.D EMERGENCY.reject.D INVITE.local.D INVITE.mixed.D ACCOUNT.D",
                Outcome::Allow,
            ),
            ("JA.D JR.local.D", Outcome::Run),
            ("JM.D JR.mail.D", Outcome::Defer),
            ("NOTICE.request.D NOTICE.worker.D", Outcome::Skip),
        ],
    },
    Vector {
        id: "session-mail",
        condition: "M",
        snapshots: "admitted -M",
        expected: &[
            ("DEVICE.mail.D DEVICE.both.D PASSKEY.mail.D PERSONAL.mail.D SSO.mail.D SSO.both.D", Outcome::TempError),
            ("DEVICE.factor.D PERSONAL.normal.D SSO.factor.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "account-mail",
        condition: "M",
        snapshots: "admitted -M",
        expected: &[
            ("REGISTER.mail.D MAIL.send.D", Outcome::TempError),
            ("REGISTER.local.D REGISTER.enroll.D MAIL.local.D PROOF.verify.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "enrollment",
        condition: "F",
        snapshots: "admitted -F",
        expected: &[
            ("REGISTER.enroll.D PROOF.verify.D FACTOR.verify.D", Outcome::TempError),
            ("REGISTER.local.D PROOF.password.D FACTOR.remove.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "removal",
        condition: "M",
        snapshots: "admitted -M",
        expected: &[
            ("ORG.local.D FACTOR.remove.D ADMIN.local.D USERDEL.D EMERGENCY.local.D", Outcome::Allow),
            ("ORG.mail.D FACTOR.issue.D ADMIN.mail.D RECIPIENT.issue.D", Outcome::TempError),
        ],
    },
    Vector {
        id: "relay",
        condition: "L",
        snapshots: "admitted -L",
        expected: &[
            ("RELAY.remote.D", Outcome::TempError),
            ("PUSH.D", Outcome::Skip),
            ("RELAY.local.D EDIT.D LOGIN.plain.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "blocked",
        condition: "W only",
        snapshots: "admitted -W",
        expected: &[
            ("SYNC.D POLL.D ABYTES.D SBYTES.D ICON.fill.D", Outcome::Allow),
            ("HUB.open.D ANON.keep.D", Outcome::Degraded),
            ("AGRANT.D SGRANT.D LOGIN.plain.D CONTACT.D PROOF.password.D META.D REFRESH.D", Outcome::TempError),
            ("JP.D", Outcome::Defer),
            ("PUSH.D", Outcome::Skip),
        ],
    },
    Vector {
        id: "pool",
        condition: "Q with V",
        snapshots: "admitted -Q, admitted -Q -W",
        expected: &[
            ("ALIVE.D SYNC.D HUB.open.D ANON.open.D", Outcome::TempError),
            ("HUB.keep.D ANON.keep.D", Outcome::Degraded),
            ("LOCAL.D", Outcome::Skip),
            ("ABYTES.D SBYTES.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "binding",
        condition: "Q and V",
        snapshots: "admitted -Q -V",
        expected: &[("ABYTES.D SBYTES.D", Outcome::TempError)],
    },
    Vector {
        id: "mapping",
        condition: "B and V, Q verifies the exact grant version",
        snapshots: "admitted -B -V",
        expected: &[("ABYTES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "local-hub",
        condition: "H for both hubs",
        snapshots: "admitted -H",
        expected: &[
            ("HUB.open.D ANON.open.D", Outcome::TempError),
            ("HUB.keep.D ANON.keep.D", Outcome::Degraded),
            ("LOCAL.D", Outcome::Skip),
            ("EDIT.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "scratch",
        condition: "U",
        snapshots: "admitted -U",
        expected: &[("AUP.D SUP.D", Outcome::TempError), ("ARES.D SRES.D ABYTES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "auxiliary",
        condition: "X for each tested path",
        snapshots: "admitted -X",
        expected: &[
            ("ICON.fill.D ICON.read.D ICON.redirect.D WEB.D BREACH.remote.D", Outcome::TempError),
            ("BREACH.manual.D SYNC.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "attachment-copy",
        condition: "AW",
        snapshots: "admitted -AW",
        expected: &[
            ("ARES.D AUP.D ADEL.D USERDEL.D INVITE.cleanup.D", Outcome::TempError),
            ("JT.D", Outcome::Defer),
            ("AGRANT.D ABYTES.D SRES.D SYNC.D INVITE.mail.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "attachment-read",
        condition: "AR",
        snapshots: "admitted -AR",
        expected: &[("AGRANT.D ABYTES.D AUP.D", Outcome::TempError), ("ARES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "send-copy",
        condition: "SW",
        snapshots: "admitted -SW",
        expected: &[
            ("SRES.D SUP.D SDEL.D USERDEL.D", Outcome::TempError),
            ("JP.D", Outcome::Defer),
            ("SGRANT.D SBYTES.D ARES.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "combined",
        condition: "B, SW and SR",
        snapshots: "admitted -B -SW -SR",
        expected: &[
            ("EDIT.D META.D AGRANT.D", Outcome::Allow),
            ("SGRANT.D SBYTES.D", Outcome::TempError),
            ("HUB.open.D", Outcome::Degraded),
            ("JP.D", Outcome::Defer),
        ],
    },
    Vector {
        id: "claim",
        condition: "J, including stale generation",
        snapshots: "admitted -J",
        expected: &[
            ("JP.D JT.D JM.D JA.D JR.mail.D JC.D", Outcome::Defer),
            ("NOTICE.worker.D", Outcome::Skip),
            ("EDIT.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "peer",
        condition: "Peer lost, copies and other keys intact",
        snapshots: "admitted peer",
        expected: &[("EDIT.D SYNC.D", Outcome::Allow), ("JC.D", Outcome::Run)],
    },
    Vector {
        id: "before",
        condition: "Missed pull, just before cutoff under A3",
        snapshots: "admitted pull before:expiry, admitted pull before:age, admitted pull before:tie",
        expected: &[("SYNC.D LOGIN.plain.D EDIT.D", Outcome::Allow), ("JP.D", Outcome::Run)],
    },
    Vector {
        id: "cutoff",
        condition: "At cutoff, C fails",
        snapshots: "admitted pull at:expiry, admitted pull at:age, admitted pull at:tie",
        expected: &[
            ("SYNC.R LOGIN.plain.R EDIT.R", Outcome::TempError),
            ("JP.R", Outcome::Defer),
            ("HUB.keep.R", Outcome::Close),
        ],
    },
    Vector {
        id: "after",
        condition: "After cutoff without re-entry, even on restart",
        snapshots: "admitted pull after:expiry, admitted pull after:age, admitted pull after:tie, granted pull after:expiry, granted pull after:age, granted pull after:tie, ungranted pull after:expiry, ungranted pull after:age, ungranted pull after:tie",
        expected: &[
            ("SYNC.R LOGIN.plain.R EDIT.R", Outcome::TempError),
            ("JP.R", Outcome::Defer),
            ("LIVE.R", Outcome::Allow),
        ],
    },
    Vector {
        id: "superseded",
        condition: "Before cutoff but A3 no longer assured",
        snapshots: "admitted before:tie unassured",
        expected: &[("SYNC.R", Outcome::TempError), ("JC.R", Outcome::Defer)],
    },
    Vector {
        id: "identity",
        condition: "K fails while in D, immediately enter R",
        snapshots: "admitted -K, admitted -K -B",
        expected: &[
            ("SYNC.R ADMIN.local.R ALIVE.R", Outcome::TempError),
            ("ANON.keep.R", Outcome::Close),
            ("JP.R", Outcome::Defer),
            ("LIVE.R", Outcome::Allow),
            ("READY.R", Outcome::Report),
        ],
    },
    Vector {
        id: "isolation",
        condition: "A lost or T unbounded on a grant holder",
        snapshots: "admitted -A, admitted -T, granted -A, granted -T, fenced, fenced -K -C, admitted -A -K -C, admitted -A -F -X",
        expected: &[
            ("SYNC.I ABYTES.I ADMIN.local.I ALIVE.I", Outcome::TempError),
            ("HUB.keep.I ANON.keep.I", Outcome::Close),
            ("JP.I", Outcome::Defer),
            ("NOTICE.request.I", Outcome::Skip),
            ("LIVE.I", Outcome::Allow),
            ("READY.I", Outcome::Report),
        ],
    },
    Vector {
        id: "standby",
        condition: "Never granted, no positive fence",
        snapshots: "ungranted -A, ungranted -A -T",
        expected: &[
            ("ALIVE.R", Outcome::TempError),
            ("LIVE.R", Outcome::Allow),
            ("READY.R", Outcome::Report),
            ("JC.R", Outcome::Defer),
        ],
    },
    Vector {
        id: "unresolved",
        condition: "Peer lost, branch or proof unknown, all keys intact",
        snapshots: "admitted peer",
        expected: &[
            (
                "LOGIN.unresolved.D DEVICE.unresolved.D SSO.unresolved.D PASSKEY.unresolved.D PERSONAL.unresolved.D MFA.unresolved.D INVITE.unresolved.D USERDEL+PROOF.unresolved.D",
                Outcome::TempError,
            ),
            ("JR.unresolved.D", Outcome::Defer),
            ("NOTICE.unresolved.D", Outcome::Skip),
            ("USERDEL+PROOF.verify.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "later-code",
        condition: "F, needed by a step",
        snapshots: "admitted -F",
        expected: &[
            (
                "ACCOUNT+PROOF.verify.D USERDEL+READ+PROOF.verify.D USERDEL+PROOF.verify+READ.D ADEL+PROOF.verify.D ORG.local+PROOF.verify.D",
                Outcome::TempError,
            ),
            (
                "ACCOUNT+PROOF.password.D USERDEL+READ+PROOF.password.D ADEL+PROOF.password.D ORG.local+PROOF.password.D",
                Outcome::Allow,
            ),
        ],
    },
    Vector {
        id: "later-mail",
        condition: "M, needed by a step",
        snapshots: "admitted -M",
        expected: &[
            ("SSO.factor+READ+MFA.issue.D SSO.factor+MFA.issue+READ.D", Outcome::TempError),
            ("SSO.factor+READ+MFA.prove.D USERDEL+READ+PROOF.verify.D", Outcome::Allow),
        ],
    },
];

/// A time before, at or after the cutoff, which one of the two deadlines sets or both at once.
fn policy_age(time: &str, assured: bool) -> (PolicyAge, Duration) {
    let cutoff = Duration::from_mins(10);
    let later = cutoff + Duration::from_secs(1);
    let max_age = Duration::from_mins(3);
    let instant = Duration::from_nanos(1);

    let (position, deadline) = time.split_once(':').unwrap();
    let (expires, too_old) = match deadline {
        "expiry" => (cutoff, later),
        "age" => (later, cutoff),
        "tie" => (cutoff, cutoff),
        _ => panic!("unknown deadline {deadline}"),
    };
    let now = match position {
        "before" => cutoff.checked_sub(instant).unwrap(),
        "at" => cutoff,
        "after" => cutoff + instant,
        _ => panic!("unknown time {position}"),
    };
    let age = PolicyAge {
        expires,
        last_verified: too_old.checked_sub(max_age).unwrap(),
        max_age,
        activation_guaranteed: assured,
    };
    (age, now)
}

/// Builds the evidence that a snapshot describes. `snapshots_mean_what_they_say` has the evidence of each.
fn snapshot(text: &str) -> Evidence {
    let (standing, facts) = text.split_once(' ').unwrap_or((text, ""));
    let standing = match standing {
        "admitted" => Standing::Admitted,
        "granted" => Standing::Granted,
        "ungranted" => Standing::Ungranted,
        "fenced" => Standing::Fenced,
        _ => panic!("unknown standing in {text:?}"),
    };
    let facts: Vec<_> = facts.split_whitespace().collect();
    let missing: Vec<_> = facts.iter().filter_map(|fact| fact.strip_prefix('-')).collect();
    let (pull, peer) = (facts.contains(&"pull"), facts.contains(&"peer"));
    let time = facts.iter().find(|fact| fact.contains(':'));
    let assured = !facts.contains(&"unassured");
    let words = [pull, peer, time.is_some(), !assured].into_iter().filter(|word| *word).count();
    assert_eq!(missing.len() + words, facts.len(), "unknown fact in {text:?}");

    let mut evidence = without(standing, keys(&missing.join(" ")));
    if peer {
        evidence = evidence.with_lost_peer();
    }
    if let Some(time) = time {
        let (age, now) = policy_age(time, assured);
        evidence = if pull {
            evidence.with_missed_pull(&age, now)
        } else {
            evidence.with_policy_age(&age, now)
        };
    }
    evidence
}

/// The calls that a cell such as `USERDEL+READ+PROOF.verify` stands for. A proof belongs to the operation if that has the
/// choice. The same as a mere step has to have the same outcome.
fn calls(cell: &str) -> Vec<(Operation, Vec<Operation>)> {
    let mut parts = cell.split('+').map(operation);
    let outer = parts.next().unwrap();
    let steps: Vec<_> = parts.collect();
    let mut calls = vec![(outer, steps.clone())];
    for (i, step) in steps.iter().enumerate() {
        let proof = match step.id() {
            "PROOF.password" => Proof::Password,
            "PROOF.verify" => Proof::OneTimeCode,
            "PROOF.unresolved" => Proof::Unresolved,
            _ => continue,
        };
        let mut others = steps.clone();
        others.remove(i);
        calls.push((with_proof(outer, proof).unwrap(), others));
    }
    calls
}

/// Runs a vector and returns how many outcomes it has, and how many decisions these took.
fn run_vector(policy: &impl AvailabilityPolicy, vector: &Vector) -> (usize, usize) {
    let snapshots: Vec<_> = vector.snapshots.split(", ").map(snapshot).collect();
    let mut outcomes = 0;
    let mut decisions = 0;
    for (cells, expected) in vector.expected {
        for cell in cells.split(' ') {
            let (ids, mode) = cell.rsplit_once('.').unwrap();
            let before = decisions;
            for evidence in &snapshots {
                let name = format!("AVL01.case.{} AVL01.{cell} with {evidence:?}", vector.id);
                assert_eq!(letter(evidence.mode()), mode, "{name}");
                for (operation, steps) in calls(ids) {
                    assert_eq!(policy.evaluate(operation, &steps, evidence), *expected, "{name}");
                }
                decisions += 1;
            }
            assert_ne!(decisions, before, "AVL01.case.{} AVL01.{cell} has no evidence", vector.id);
            outcomes += 1;
        }
    }
    (outcomes, decisions)
}

fn run_named(id: &str) {
    run_vector(&Verified, VECTORS.iter().find(|vector| vector.id == id).unwrap());
}

/// The evidence of every snapshot, written out, so that a mistake in `snapshot` can't confirm itself.
#[test]
fn snapshots_mean_what_they_say() {
    type Meaning = (&'static str, Standing, &'static [Key], Mode, bool, bool);
    const MEANINGS: &[Meaning] = &[
        // Snapshot, standing, every key that isn't held, mode, missed pull, lost peer
        ("admitted -B", Standing::Admitted, &[Key::B], Mode::Degraded, false, false),
        ("admitted -P", Standing::Admitted, &[Key::P], Mode::Degraded, false, false),
        ("admitted -F", Standing::Admitted, &[Key::F], Mode::Degraded, false, false),
        ("admitted -M", Standing::Admitted, &[Key::M], Mode::Degraded, false, false),
        ("admitted -L", Standing::Admitted, &[Key::L], Mode::Degraded, false, false),
        ("admitted -W", Standing::Admitted, &[Key::W], Mode::Degraded, false, false),
        ("admitted -H", Standing::Admitted, &[Key::H], Mode::Degraded, false, false),
        ("admitted -U", Standing::Admitted, &[Key::U], Mode::Degraded, false, false),
        ("admitted -X", Standing::Admitted, &[Key::X], Mode::Degraded, false, false),
        ("admitted -AW", Standing::Admitted, &[Key::AW], Mode::Degraded, false, false),
        ("admitted -AR", Standing::Admitted, &[Key::AR], Mode::Degraded, false, false),
        ("admitted -SW", Standing::Admitted, &[Key::SW], Mode::Degraded, false, false),
        ("admitted -J", Standing::Admitted, &[Key::J], Mode::Degraded, false, false),
        ("admitted -Q", Standing::Admitted, &[Key::Q, Key::W], Mode::Degraded, false, false),
        ("admitted -Q -W", Standing::Admitted, &[Key::Q, Key::W], Mode::Degraded, false, false),
        ("admitted -Q -V", Standing::Admitted, &[Key::Q, Key::W, Key::V], Mode::Degraded, false, false),
        ("admitted -B -V", Standing::Admitted, &[Key::B, Key::V], Mode::Degraded, false, false),
        ("admitted -B -SW -SR", Standing::Admitted, &[Key::B, Key::SW, Key::SR], Mode::Degraded, false, false),
        ("admitted peer", Standing::Admitted, &[], Mode::Degraded, false, true),
        ("admitted pull before:expiry", Standing::Admitted, &[], Mode::Degraded, true, false),
        ("admitted pull before:age", Standing::Admitted, &[], Mode::Degraded, true, false),
        ("admitted pull before:tie", Standing::Admitted, &[], Mode::Degraded, true, false),
        ("admitted pull at:expiry", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("admitted pull at:age", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("admitted pull at:tie", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("admitted pull after:expiry", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("admitted pull after:age", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("admitted pull after:tie", Standing::Admitted, &[Key::C], Mode::Recovering, true, false),
        ("granted pull after:expiry", Standing::Granted, &[Key::C], Mode::Recovering, true, false),
        ("granted pull after:age", Standing::Granted, &[Key::C], Mode::Recovering, true, false),
        ("granted pull after:tie", Standing::Granted, &[Key::C], Mode::Recovering, true, false),
        ("ungranted pull after:expiry", Standing::Ungranted, &[Key::C], Mode::Recovering, true, false),
        ("ungranted pull after:age", Standing::Ungranted, &[Key::C], Mode::Recovering, true, false),
        ("ungranted pull after:tie", Standing::Ungranted, &[Key::C], Mode::Recovering, true, false),
        ("admitted before:tie unassured", Standing::Admitted, &[Key::C], Mode::Recovering, false, false),
        ("admitted -K", Standing::Admitted, &[Key::K], Mode::Recovering, false, false),
        ("admitted -K -B", Standing::Admitted, &[Key::K, Key::B], Mode::Recovering, false, false),
        ("admitted -A", Standing::Admitted, &[Key::A], Mode::Isolated, false, false),
        ("admitted -T", Standing::Admitted, &[Key::T], Mode::Isolated, false, false),
        ("granted -A", Standing::Granted, &[Key::A], Mode::Isolated, false, false),
        ("granted -T", Standing::Granted, &[Key::T], Mode::Isolated, false, false),
        ("fenced", Standing::Fenced, &[], Mode::Isolated, false, false),
        ("fenced -K -C", Standing::Fenced, &[Key::K, Key::C], Mode::Isolated, false, false),
        ("admitted -A -K -C", Standing::Admitted, &[Key::A, Key::K, Key::C], Mode::Isolated, false, false),
        ("admitted -A -F -X", Standing::Admitted, &[Key::A, Key::F, Key::X], Mode::Isolated, false, false),
        ("ungranted -A", Standing::Ungranted, &[Key::A], Mode::Recovering, false, false),
        ("ungranted -A -T", Standing::Ungranted, &[Key::A, Key::T], Mode::Recovering, false, false),
    ];

    let used: BTreeSet<_> = VECTORS.iter().flat_map(|vector| vector.snapshots.split(", ")).collect();
    assert_eq!(used, MEANINGS.iter().map(|meaning| meaning.0).collect());

    for (text, standing, missing, mode, missed_pull, lost_peer) in MEANINGS {
        let evidence = snapshot(text);
        for key in Key::ALL {
            assert_eq!(evidence.held.contains(only(key)), !missing.contains(&key), "{key:?} in {text:?}");
        }
        assert_eq!(evidence.unused, Keys::default(), "{text:?}");
        assert_eq!(evidence.standing, *standing, "{text:?}");
        assert_eq!(evidence.mode(), *mode, "{text:?}");
        assert_eq!((evidence.missed_pull, evidence.lost_peer), (*missed_pull, *lost_peer), "{text:?}");
    }
}

/// The times of the snapshots around the cutoff, which is at 10 minutes.
#[test]
fn snapshots_surround_the_cutoff() {
    let cutoff = Duration::from_secs(600);
    for (deadline, expires, last_verified) in [("expiry", 600, 421), ("age", 601, 420), ("tie", 600, 420)] {
        for (position, now, current) in [
            ("before", Duration::new(599, 999_999_999), true),
            ("at", cutoff, false),
            ("after", Duration::new(600, 1), false),
        ] {
            let time = format!("{position}:{deadline}");
            let (age, at) = policy_age(&time, true);
            assert_eq!(at, now, "{time}");
            assert_eq!(age.expires, Duration::from_secs(expires), "{time}");
            assert_eq!(age.last_verified, Duration::from_secs(last_verified), "{time}");
            assert_eq!(age.max_age, Duration::from_secs(180), "{time}");
            assert_eq!(age.is_current(at), current, "{time}");
            assert!(!policy_age(&time, false).0.is_current(at), "{time} unassured");
        }
    }
}

#[test]
fn vectors_match_the_document() {
    let documented = table(VECTOR_TABLE);
    assert_eq!(documented.len(), VECTORS.len());

    for (row, vector) in documented.iter().zip(&VECTORS) {
        // The whole cell, so that nothing in it is overlooked
        let expected: Vec<_> =
            vector.expected.iter().map(|(cells, outcome)| format!("`{cells} = {}`", word(*outcome))).collect();
        let snapshots = format!("`{}`", vector.snapshots);
        assert_eq!(row[..], [vector.id, vector.condition, &snapshots, &expected.join(", ")]);

        // While admitted, a snapshot only loses what the condition names
        let named: BTreeSet<_> = vector.condition.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        for snapshot in vector.snapshots.split(", ").filter(|_| vector.expected[0].0.rsplit('.').next() == Some("D")) {
            for key in snapshot.split(' ').filter_map(|fact| fact.strip_prefix('-')) {
                assert!(named.contains(key) || (key == "W" && named.contains("Q")), "{} loses {key}", vector.id);
            }
        }
    }
}

#[test]
fn every_vector_has_its_outcomes() {
    let (mut outcomes, mut decisions) = (0, 0);
    for vector in &VECTORS {
        let counts = run_vector(&Verified, vector);
        outcomes += counts.0;
        decisions += counts.1;
    }
    assert_eq!((outcomes, decisions), (240, 388));
}

// Dependencies that fail

/// Loses every one, two and three keys for each operation and standing, whether the operation needs them or not.
#[test]
fn each_loss_has_its_exact_outcome() {
    let losses = losses(3);
    assert_eq!(losses.len(), 1 + 20 + 190 + 1140);

    for (doc, op) in compared() {
        for standing in STANDINGS {
            for loss in &losses {
                let outcome = Verified.evaluate(op, &[], &without(standing, *loss));
                let expected = doc.expected(&[], standing, *loss);
                assert_eq!(word(outcome), expected, "{} {standing:?} without {loss:?}", doc.id);
            }
        }
    }
}

/// Two or more keys at once, with outcomes that don't come from the document.
#[test]
fn combined_losses() {
    for (ids, lost_keys, expected) in [
        ("NOTICE.worker", "J M", "skip"),
        ("NOTICE.worker", "W J M", "skip"),
        ("NOTICE.request", "B M", "skip"),
        ("PUSH", "B L", "skip"),
        ("LOCAL BUS", "B H", "skip"),
        ("LOCAL PUSH", "B M", "allow"),
        ("JM JR.mail", "J M", "defer"),
        ("JP JT", "AW SW", "defer"),
        ("JA JR.local JC", "B M", "run"),
        ("EMERGENCY.reject EDIT SHARED ORG.local FACTOR.remove ADMIN.local", "B M", "allow"),
        ("EMERGENCY.reject EDIT ACCOUNT REFRESH", "P F", "allow"),
        ("EDIT ROTATE IMPORT SEND", "AW SW", "allow"),
        ("EMERGENCY.mail RECOVER", "B M", "temp_error"),
        ("LOGIN.plain PERSONAL.normal ORGKEY", "F P", "allow"),
        ("LOGIN.plain DEVICE.plain", "B M", "allow"),
        ("LOGIN.factor DEVICE.both PASSKEY.normal SSO.factor", "F P", "temp_error"),
        ("LOGIN.both SSO.both", "F M", "temp_error"),
        ("SYNC READ", "W B", "allow"),
        ("SYNC EDIT", "Q M", "temp_error"),
        ("ABYTES", "W V", "allow"),
        ("ABYTES SBYTES", "Q V", "temp_error"),
        ("ABYTES", "AR Q", "temp_error"),
        ("SBYTES", "AR Q", "allow"),
        ("HUB.open ANON.open", "B W", "degraded"),
        ("HUB.open ANON.open", "B H", "temp_error"),
        ("HUB.open ANON.open", "M L", "allow"),
        ("HUB.keep ANON.keep", "Q H", "degraded"),
        ("HUB.keep ANON.keep", "M L", "allow"),
        ("USERDEL", "B M", "allow"),
        ("USERDEL", "AW SW", "temp_error"),
    ] {
        for id in ids.split(' ') {
            assert_eq!(decide(id, &lost(lost_keys)), expected, "{id} without {lost_keys}");
        }
    }

    for id in ["ACCOUNT", "ORG.local", "ADEL", "USERDEL"] {
        for lost_keys in ["F P", "F M", "F B", "F X", "F J L"] {
            for (call, steps) in calls(&format!("{id}+PROOF.verify")) {
                let outcome = Verified.evaluate(call, &steps, &lost(lost_keys));
                assert_eq!(outcome, Outcome::TempError, "{call:?} {steps:?} without {lost_keys}");
            }
            for (call, steps) in calls(&format!("{id}+PROOF.password")) {
                let outcome = Verified.evaluate(call, &steps, &lost(lost_keys));
                assert_eq!(outcome, Outcome::Allow, "{call:?} {steps:?} without {lost_keys}");
            }
        }
    }

    // Further losses don't turn isolation into recovery
    for lost_keys in ["A F X", "T F X", "A K C", "A T K C Q W AR SR V AW SW U B H P F M L J X"] {
        assert_eq!(lost(lost_keys).mode(), Mode::Isolated, "{lost_keys}");
        assert_eq!(decide("HUB.keep", &lost(lost_keys)), "close", "{lost_keys}");
    }
    assert_eq!(without(Standing::Fenced, keys("F X")).mode(), Mode::Isolated);
}

/// The rows that no vector of AVL-01 names, with outcomes that don't come from the document.
#[test]
fn rows_without_a_vector() {
    const READS: [&str; 4] = ["PRE", "READ", "VIEW", "ADMINREAD"];
    const WRITES: [&str; 7] = ["REQUEST", "ROTATE", "COMPOUND", "IMPORT", "EVENTS", "SEND", "TEXT"];
    const UNSUPPORTED: [&str; 3] = ["CONFIG", "BACKUP", "TEST"];

    // As a step alone it would have no outcome of its own
    let named: BTreeSet<_> = VECTORS
        .iter()
        .flat_map(|vector| vector.expected)
        .flat_map(|(cells, _)| cells.split(' '))
        .map(|cell| cell.rsplit_once('.').unwrap().0.split('+').next().unwrap())
        .collect();
    let unnamed: BTreeSet<_> = operations().map(Operation::id).filter(|id| !named.contains(id)).collect();
    let covered = READS.into_iter().chain(WRITES).chain(UNSUPPORTED).chain(["INFO"]).collect();
    assert_eq!(unnamed, covered);

    for id in READS {
        assert_eq!(decide(id, &lost("Q")), "temp_error", "{id}");
        assert_eq!(decide(id, &lost("W")), "allow", "{id}");
    }
    for id in WRITES {
        assert_eq!(decide(id, &lost("Q")), "temp_error", "{id}");
        assert_eq!(decide(id, &lost("W")), "temp_error", "{id}");
    }
    // All of the other dependencies together
    let others = lost("AR SR V AW SW U B H P F M L J X");
    for id in READS.into_iter().chain(WRITES) {
        assert_eq!(decide(id, &others), "allow", "{id}");
    }
    let everything = lost("Q W AR SR V AW SW U B H P F M L J X");
    assert_eq!(decide("INFO", &everything), "allow");
    for id in UNSUPPORTED {
        assert_eq!(decide(id, &everything), "unsupported", "{id}");
    }
    for evidence in [lost("A"), lost("K")] {
        for id in READS.into_iter().chain(WRITES).chain(["INFO", "CONFIG", "BACKUP"]) {
            assert_eq!(decide(id, &evidence), "temp_error", "{id}");
        }
        assert_eq!(decide("TEST", &evidence), "unsupported");
    }
}

// Selectors, proofs and steps

#[test]
fn facts_select_the_login_branch() {
    use Fact::{NotRequired, Required, Unresolved};

    for (factor, mail, branch) in [
        (NotRequired, NotRequired, "plain"),
        (Required, NotRequired, "factor"),
        (NotRequired, Required, "mail"),
        (Required, Required, "both"),
        (Unresolved, NotRequired, "unresolved"),
        (Unresolved, Required, "unresolved"),
        (Unresolved, Unresolved, "unresolved"),
        (NotRequired, Unresolved, "unresolved"),
        (Required, Unresolved, "unresolved"),
    ] {
        assert_eq!(Operation::login(factor, mail).id(), format!("LOGIN.{branch}"));
        assert_eq!(Operation::device(factor, mail).id(), format!("DEVICE.{branch}"));
        assert_eq!(Operation::sso(factor, mail).id(), format!("SSO.{branch}"));
    }
    for (mail, branch) in [(NotRequired, "normal"), (Required, "mail"), (Unresolved, "unresolved")] {
        assert_eq!(Operation::passkey(mail).id(), format!("PASSKEY.{branch}"));
        assert_eq!(Operation::personal(mail).id(), format!("PERSONAL.{branch}"));
    }

    // A lookup that failed isn't the answer that nothing is required
    assert_eq!([Ok(true), Ok(false), Err("timeout")].map(Fact::from), [Required, NotRequired, Unresolved]);
}

#[test]
fn an_unknown_branch_is_always_refused() {
    for (row, _) in Unresolved::ALL {
        for standing in STANDINGS {
            for loss in losses(1) {
                let outcome = Verified.evaluate(Operation::Unresolved(*row), &[], &without(standing, loss));
                let expected = match row {
                    Unresolved::Jr => Outcome::Defer,
                    Unresolved::Notice => Outcome::Skip,
                    _ => Outcome::TempError,
                };
                assert_eq!(outcome, expected, "{row:?} {standing:?} without {loss:?}");
            }
        }
    }
    for operation in [Operation::Account, Operation::OrgLocal, Operation::ADel, Operation::UserDel] {
        let outcome = Verified.evaluate(operation(Proof::Unresolved), &[], &lost(""));
        assert_eq!(outcome, Outcome::TempError, "{:?}", operation(Proof::Unresolved));
    }
}

#[test]
fn a_code_needs_the_factor_state() {
    for operation in [Operation::Account, Operation::OrgLocal, Operation::ADel, Operation::UserDel] {
        let decide = |proof, missing| word(Verified.evaluate(operation(proof), &[], &lost(missing)));
        let id = operation(Proof::OneTimeCode).id();
        assert_eq!(decide(Proof::OneTimeCode, "F"), "temp_error", "{id}");
        for proof in [Proof::Password, Proof::NotRequired] {
            assert_eq!(decide(proof, "F"), "allow", "{id} with {proof:?}");
        }
        for proof in [Proof::OneTimeCode, Proof::Password, Proof::NotRequired] {
            assert_eq!(decide(proof, "W"), "temp_error", "{id} with {proof:?}");
            assert_eq!(decide(proof, "B P M L J"), "allow", "{id} with {proof:?}");
        }
    }
}

/// Every pair of an operation and a step, and a harmless step before or after the one that matters.
#[test]
fn every_step_counts_in_any_order() {
    let compared = compared();
    let (harmless_doc, harmless) = compared.iter().find(|(doc, _)| doc.id == "INFO").unwrap();
    let mut losses = losses(1);
    losses.extend(["F P", "F M", "B M", "J M", "Q V", "F X"].map(keys));

    for (outer_doc, outer) in &compared {
        for (step_doc, step) in &compared {
            for loss in &losses {
                let evidence = without(Standing::Admitted, *loss);
                let expected = outer_doc.expected(&[step_doc, harmless_doc], Standing::Admitted, *loss);
                for steps in [&[*step][..], &[*harmless, *step], &[*step, *harmless]] {
                    let outcome = word(Verified.evaluate(*outer, steps, &evidence));
                    assert_eq!(outcome, expected, "{outer:?} with {steps:?} without {loss:?}");
                }
            }
        }
    }
}

/// A step that fails refuses what it is part of, whether others succeed before or after it.
#[test]
fn a_later_step_that_fails_refuses_the_operation() {
    let sso = Operation::sso(Fact::Required, Fact::NotRequired);
    let user_deletion = Operation::UserDel(Proof::NotRequired);
    for (operation, failing, missing) in [
        (sso, Operation::MfaIssue, "M"),
        (sso, Operation::MfaProve, "F"),
        (user_deletion, Operation::ProofVerify, "F"),
        (user_deletion, Operation::Unresolved(Unresolved::Proof), ""),
        (Operation::Shared, Operation::ARes, "AW"),
    ] {
        for steps in [[Operation::Read, failing], [failing, Operation::Read]] {
            let outcome = Verified.evaluate(operation, &steps, &lost(missing));
            assert_eq!(outcome, Outcome::TempError, "{operation:?} with {steps:?} without {missing}");
        }
    }
    let proven = [Operation::Read, Operation::MfaProve];
    assert_eq!(Verified.evaluate(sso, &proven, &lost("M")), Outcome::Allow);
}

// The three rules of AVL-02

/// `AVL01.case.bus` and `AVL01.case.combined`
#[test]
fn bus_outage_permits_durable_writes() {
    run_named("bus");
    run_named("combined");

    for id in ["EDIT", "SHARED", "COMPOUND", "IMPORT", "ROTATE", "ACCOUNT", "ORG.local", "SEND", "AUP", "REFRESH"] {
        assert_eq!(decide(id, &lost("B")), "allow", "{id}");
    }
    // Only the remote hint itself is lost, and the hubs say that they can miss one
    let affected: Vec<_> = operations()
        .filter(|op| Verified.evaluate(*op, &[], &lost("B")) != Verified.evaluate(*op, &[], &lost("")))
        .map(Operation::id)
        .collect();
    assert_eq!(affected, ["HUB.open", "HUB.keep", "ANON.open", "ANON.keep", "BUS"]);
}

/// `AVL01.case.provider`
#[test]
fn identity_provider_outage_preserves_native_use() {
    run_named("provider");

    let affected: Vec<_> = operations()
        .filter(|op| Verified.evaluate(*op, &[], &lost("P")) != Verified.evaluate(*op, &[], &lost("")))
        .map(Operation::id)
        .collect();
    assert_eq!(affected, ["SSO.plain", "SSO.factor", "SSO.mail", "SSO.both", "CHAL.sso", "START", "FEDERATED"]);

    // The outage doesn't replace a factor either
    assert_eq!(decide("LOGIN.factor", &lost("P F")), "temp_error");
}

/// `AVL01.case.factor`, `AVL01.case.mail` and `AVL01.case.enrollment`
#[test]
fn missing_required_factor_blocks_the_login() {
    for id in ["factor", "mail", "enrollment", "unresolved", "later-code", "later-mail"] {
        run_named(id);
    }

    // Written out, as a list from the tables would forget an operation that lost its requirement
    for id in [
        "CHAL.passkey",
        "LOGIN.factor",
        "LOGIN.both",
        "DEVICE.factor",
        "DEVICE.both",
        "PASSKEY.normal",
        "PASSKEY.mail",
        "SSO.factor",
        "SSO.both",
        "MFA.issue",
        "MFA.prove",
        "REGISTER.enroll",
        "PROOF.verify",
        "FACTOR.issue",
        "FACTOR.verify",
    ] {
        for others in subsets(keys("A K Q W V B H P M L J X")) {
            let evidence = without(Standing::Admitted, Keys(others.0 | only(Key::F).0));
            assert_eq!(decide(id, &evidence), "temp_error", "{id} without F and {others:?}");
        }
    }
    // The code can be sent by mail only, but one that was sent before is still good
    assert_eq!(decide("MFA.issue", &lost("M")), "temp_error");
    assert_eq!(decide("MFA.prove", &lost("M")), "allow");
}

// Properties of the whole table

/// A client logs out and can erase its data on 401, 403 and `invalid_grant`, which is a 400.
#[test]
fn no_outage_looks_like_a_rejection() {
    for (outcome, status) in [
        (Outcome::Allow, None),
        (Outcome::Run, None),
        (Outcome::Report, None),
        (Outcome::Degraded, None),
        (Outcome::TempError, Some(503)),
        (Outcome::Unsupported, Some(400)),
        (Outcome::Defer, None),
        (Outcome::Skip, None),
        (Outcome::Close, None),
    ] {
        assert_eq!(outcome.status().map(|status| status.code), status, "{outcome:?}");
    }

    // Terminal because of the deployment, not because of an outage. None of these issues a token.
    let unsupported: BTreeSet<_> = operations()
        .filter(|op| {
            STANDINGS.iter().any(|standing| {
                losses(2).iter().any(|loss| {
                    Verified.evaluate(*op, &[], &without(*standing, *loss)).status() == Some(Status::BadRequest)
                })
            })
        })
        .map(Operation::id)
        .collect();
    assert_eq!(unsupported, BTreeSet::from(["CONFIG", "BACKUP", "TEST"]));
}

/// Nothing that removes or denies access waits for mail. Recovery replaces access and has to announce it.
#[test]
fn only_new_access_and_notices_need_mail() {
    let needs_mail: Vec<_> = documented()
        .into_iter()
        .filter(|doc| decide(&doc.id, &lost("M")) != decide(&doc.id, &lost("")))
        .map(|doc| doc.id)
        .collect();
    assert_eq!(
        needs_mail,
        [
            "LOGIN.mail",
            "LOGIN.both",
            "DEVICE.mail",
            "DEVICE.both",
            "PASSKEY.mail",
            "PERSONAL.mail",
            "SSO.mail",
            "SSO.both",
            "MFA.issue",
            "REGISTER.mail",
            "MAIL.send",
            "FACTOR.issue",
            "ORG.mail",
            "INVITE.cleanup",
            "INVITE.mail",
            "RECOVER",
            "EMERGENCY.mail",
            "ADMIN.mail",
            "RECIPIENT.issue",
            "NOTICE.request",
            "NOTICE.worker",
            "JM",
            "JR.mail",
        ]
    );

    for id in [
        "EMERGENCY.reject",
        "EMERGENCY.local",
        "ORG.local",
        "INVITE.mixed",
        "INVITE.local",
        "ADMIN.local",
        "FACTOR.remove",
        "ACCOUNT",
        "REQUEST",
        "RELAY.local",
        "CONTACT",
        "SEND",
        "ADEL",
        "SDEL",
        "USERDEL",
    ] {
        assert_eq!(decide(id, &lost("M")), "allow", "{id}");
    }
    // The notice is lost, the rejection that it is about isn't
    assert_eq!(decide("NOTICE.request", &lost("M")), "skip");
}

/// Compares the mode with the entry conditions of AVL-01, each of which stands on its own here.
#[test]
fn modes_are_mutually_exclusive() {
    const GRANT: Keys = Keys::of(&[Key::A, Key::T]);
    const GATE: Keys = Keys::of(&[Key::A, Key::T, Key::K, Key::C]);

    let unused: [&[Feature]; 4] = [&[], &[Feature::Sso], &[Feature::Mail, Feature::Push], &[Feature::Jobs]];
    for missing in losses(4) {
        for standing in STANDINGS {
            for unused in unused {
                let evidence = Evidence::new(standing, Keys::ALL.without(missing), unused);
                let fenced = standing == Standing::Fenced;
                let holder = matches!(standing, Standing::Granted | Standing::Admitted);
                let admitted = standing == Standing::Admitted;
                let bounded = !missing.intersects(GRANT);
                let gated = !missing.intersects(GATE);
                let features = Keys::of(&unused.iter().map(|feature| feature.key()).collect::<Vec<_>>());
                let impaired = !missing.without(features).without(only(Key::V)).is_empty();

                let applies = [
                    (Mode::Isolated, fenced || (holder && !bounded)),
                    (Mode::Recovering, standing == Standing::Ungranted || (holder && bounded && !(admitted && gated))),
                    (Mode::Degraded, admitted && gated && impaired),
                    (Mode::Online, admitted && gated && !impaired),
                ];
                let modes: Vec<_> = applies.iter().filter(|(_, applies)| *applies).map(|(mode, _)| *mode).collect();
                assert_eq!(modes, [evidence.mode()], "{evidence:?}");

                // A lost peer only matters to a replica that is online
                let peer = match evidence.mode() {
                    Mode::Online => Mode::Degraded,
                    mode => mode,
                };
                assert_eq!(evidence.with_lost_peer().mode(), peer, "{evidence:?}");
            }
        }
    }

    // The outcomes alone can't tell these two apart, but only one of them has to wait for a release
    assert_eq!(without(Standing::Fenced, keys("")).mode(), Mode::Isolated);
    assert_eq!(without(Standing::Granted, keys("")).mode(), Mode::Recovering);
}

// Evidence

#[test]
fn an_unused_feature_neither_impairs_nor_permits() {
    for (feature, key, operation) in [
        (Feature::Sso, "P", "START"),
        (Feature::Mail, "M", "ADMIN.mail"),
        (Feature::Push, "L", "RELAY.remote"),
        (Feature::Jobs, "J", "JC"),
        (Feature::WebSocket, "H", "HUB.open"),
    ] {
        // Whether its key is verified or not
        for evidence in [
            Evidence::new(Standing::Admitted, Keys::ALL.without(keys(key)), &[feature]),
            Evidence::new(Standing::Admitted, Keys::ALL, &[feature]),
        ] {
            assert_eq!(evidence.mode(), Mode::Online, "{feature:?}");
            assert_eq!(decide("EDIT", &evidence), "allow", "{feature:?}");
            // Choosing this operation is a mistake of the caller
            assert!(!Verified.evaluate(self::operation(operation), &[], &evidence).admits(), "{feature:?}");
        }
    }
}

#[test]
fn a_policy_age_needs_a_consistent_clock() {
    let minute = Duration::from_mins(1);
    let age = PolicyAge {
        expires: minute * 10,
        last_verified: minute * 5,
        max_age: minute * 3,
        activation_guaranteed: true,
    };
    for (now, current) in [(0, false), (4, false), (5, true), (7, true), (8, false), (10, false)] {
        assert_eq!(age.is_current(minute * now), current, "after {now} minutes");
    }
    // The age alone never makes up for a release that isn't verified
    assert_eq!(lost("C").with_policy_age(&age, minute * 5).mode(), Mode::Recovering);
    assert_eq!(lost("").with_policy_age(&age, minute * 5).mode(), Mode::Online);
    assert_eq!(lost("").with_missed_pull(&age, minute * 5).mode(), Mode::Degraded);
    assert_eq!(lost("").with_missed_pull(&age, minute * 4).mode(), Mode::Recovering);

    let endless = PolicyAge {
        max_age: Duration::MAX,
        ..age
    };
    assert!(endless.is_current(minute * 9));
    assert!(!endless.is_current(minute * 10));
}

// Standalone

struct Counting<'a>(&'a Cell<usize>);

impl AvailabilityPolicy for Counting<'_> {
    fn capabilities(&self) -> &'static [Capability] {
        &[]
    }

    fn evaluate(&self, operation: Operation, steps: &[Operation], evidence: &Evidence) -> Outcome {
        self.0.set(self.0.get() + 1);
        Verified.evaluate(operation, steps, evidence)
    }
}

/// Not even an outage makes a standalone server ask. A decision to allow everything would not be the same.
#[test]
fn standalone_consults_no_policy() {
    let consultations = Cell::new(0);
    let observations = Cell::new(0);
    let observe = || {
        observations.set(observations.get() + 1);
        without(Standing::Ungranted, keys("A T K C Q W AR SR V AW SW U B H P F M L J X"))
    };

    let run_all = |availability: &Availability<Counting<'_>>| {
        operations().filter_map(|op| availability.decide(op, &[Operation::ProofVerify], observe)).count()
    };

    assert_eq!(run_all(&Availability::default()), 0);
    assert_eq!((consultations.get(), observations.get()), (0, 0));

    // The same calls do reach a policy, if there is one
    assert_eq!(run_all(&Availability::Policy(Counting(&consultations))), 109);
    assert_eq!((consultations.get(), observations.get()), (109, 109));
}

#[test]
fn declares_no_capability_yet() {
    assert_eq!(Verified.capabilities(), []);
}
