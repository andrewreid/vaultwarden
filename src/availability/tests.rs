//! Compares the operations with docs/ha/AVL-01-operation-matrix.md and runs its vectors.
//! The expectations for a lost key come from the document, not from the tables under test.

use std::{cell::Cell, collections::BTreeSet};

use super::*;

const MATRIX: &str = include_str!("../../docs/ha/AVL-01-operation-matrix.md");

const OPERATIONS: &str = "| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |";
const BRANCHES: &str = "| Branch ID | Selector | Keys | On loss |";
const KEYS: &str = "| Key | True only on this evidence | On loss |";
const MODES: &str = "| ID | State | Entry and exit |";
const VECTOR_TABLE: &str = "| Vector ID | Missing keys or transition | Expected cells |";

/// The cells of all tables with this header.
fn table(header: &str) -> Vec<Vec<&'static str>> {
    let mut rows = Vec::new();
    let mut inside = false;
    for line in MATRIX.lines() {
        if line == header {
            inside = true;
        } else if !line.starts_with('|') {
            inside = false;
        } else if inside && !line.starts_with("| ---") {
            let row: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
            assert_eq!(row.len(), header.matches('|').count() - 1, "{line}");
            rows.push(row);
        }
    }
    rows
}

fn key(name: &str) -> Key {
    Key::ALL.into_iter().find(|key| format!("{key:?}") == name).unwrap_or_else(|| panic!("unknown key {name}"))
}

fn keys(names: &str) -> Keys {
    Keys::of(&names.split_whitespace().map(key).collect::<Vec<_>>())
}

fn operation(id: &str) -> Operation {
    Operation::ALL.iter().copied().find(|op| op.id() == id).unwrap_or_else(|| panic!("unknown operation {id}"))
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

/// An operation as the document has it, with the words of its cells.
struct Documented {
    id: String,
    all: Keys,
    any: Keys,
    /// The requirements if they aren't keys.
    literal: Option<&'static str>,
    standalone: &'static str,
    online: &'static str,
    degraded: &'static str,
    isolated: &'static str,
    recovering: &'static str,
    offline: &'static str,
    on_loss: &'static str,
}

impl Documented {
    fn needs_nothing(&self) -> bool {
        self.all == Keys::default() && self.any == Keys::default()
    }

    /// The expected word on an admitted replica that has lost only this key.
    fn without(&self, lost: Key) -> &'static str {
        let gone = match lost {
            Key::A | Key::T => return self.isolated,
            Key::K | Key::C => return self.recovering,
            Key::Q => keys("Q W"),
            _ => Keys::of(&[lost]),
        };
        // Rule 4
        match self.id.as_str() {
            "HUB.keep" | "ANON.keep" if keys("Q H B W").intersects(gone) => return "degraded",
            "HUB.open" | "ANON.open" if matches!(lost, Key::B | Key::W) => return "degraded",
            _ => {}
        }
        // Rule 3
        if self.degraded != "check" {
            self.degraded
        } else if self.all.intersects(gone) || (!self.any.is_empty() && gone.contains(self.any)) {
            self.on_loss
        } else {
            self.online
        }
    }
}

fn documented() -> Vec<Documented> {
    let branches = table(BRANCHES);
    let mut operations = Vec::new();

    for row in table(OPERATIONS) {
        let [id, _, required, standalone, online, degraded, isolated, recovering, offline, _] = row[..] else {
            unreachable!()
        };
        let mut add = |id: &str, required: &'static str, on_loss: &'static str| {
            let literal = ["0", "excluded", "report"].contains(&required).then_some(required);
            let (all, any) = match required.split_once(" (") {
                _ if literal.is_some() => ("", String::new()),
                Some((all, any)) => (all, any.strip_suffix(')').unwrap().replace(" or ", " ")),
                None => (required, String::new()),
            };
            // Rule 4 has the exception for established connections
            let keep = matches!(id, "HUB.keep" | "ANON.keep");
            operations.push(Documented {
                id: id.to_owned(),
                all: keys(all),
                any: keys(&any),
                literal,
                standalone,
                online,
                degraded,
                isolated: if keep {
                    "close"
                } else {
                    isolated
                },
                recovering: if keep {
                    "close"
                } else {
                    recovering
                },
                offline,
                on_loss,
            });
        };

        if required == "branch" {
            let prefix = format!("{id}.");
            let count = operations_of(&branches, &prefix).map(|b| add(b[0], b[2], b[3])).count();
            assert!(count > 1, "{id} has {count} branches");
        } else {
            // Rule 3 derives the outcome from the kind of row, which shows in the cell of an unadmitted replica
            add(id, required, isolated);
        }
    }
    operations
}

fn operations_of<'a>(
    branches: &'a [Vec<&'static str>],
    prefix: &'a str,
) -> impl Iterator<Item = &'a Vec<&'static str>> {
    branches.iter().filter(move |branch| branch[0].starts_with(prefix))
}

/// An admitted replica that lacks these keys.
fn lost(names: &str) -> Evidence {
    Evidence {
        standing: Standing::Admitted,
        verified: Keys::ALL.without(keys(names)),
        disabled: Keys::default(),
        missed_pull: false,
        lost_peer: false,
    }
}

fn standing(standing: Standing, missing: &str) -> Evidence {
    Evidence {
        standing,
        ..lost(missing)
    }
}

fn decide(id: &str, evidence: &Evidence) -> &'static str {
    word(Verified.evaluate(operation(id), &[], evidence))
}

/// Every set of these keys.
fn subsets(of: Keys) -> impl Iterator<Item = Keys> {
    let members: Vec<_> = Key::ALL.into_iter().filter(|key| of.contains(Keys::of(&[*key]))).collect();
    (0_u32..1 << members.len()).map(move |bits| {
        let chosen: Vec<_> = (0..members.len()).filter(|i| bits & (1 << i) != 0).map(|i| members[i]).collect();
        Keys::of(&chosen)
    })
}

const STANDINGS: [Standing; 4] = [Standing::Fenced, Standing::Ungranted, Standing::Granted, Standing::Admitted];

/// Every standing with every set of the keys that can matter to the operation. It has the other ones.
fn relevant_evidence(operation: Operation) -> impl Iterator<Item = Evidence> {
    let Case {
        all,
        any,
        ..
    } = operation.case();
    let irrelevant = Keys::ALL.without(keys("A T K C Q W V B H")).without(all).without(any);
    subsets(Keys::ALL.without(irrelevant)).flat_map(|missing| {
        STANDINGS.map(|standing| Evidence {
            standing,
            verified: Keys::ALL.without(missing),
            ..lost("")
        })
    })
}

// The document and the tables

#[test]
fn keys_and_modes_match_the_document() {
    let documented: Vec<_> = table(KEYS).iter().flat_map(|row| row[0].split(", ")).collect();
    assert_eq!(documented, Key::ALL.map(|key| format!("{key:?}")));
    for (position, key) in Key::ALL.into_iter().enumerate() {
        assert_eq!(key as usize, position, "{key:?} is missing from or misplaced in Key::ALL");
    }

    let documented: BTreeSet<_> = table(MODES).iter().map(|row| (row[0], row[1])).collect();
    let mut implemented: BTreeSet<_> = [
        (Mode::Online, "Online"),
        (Mode::Degraded, "Degraded"),
        (Mode::Isolated, "Isolated"),
        (Mode::Recovering, "Recovering"),
    ]
    .map(|(mode, name)| (letter(mode), name))
    .into();
    implemented.insert(("O", "Offline"));
    assert_eq!(documented, implemented);
}

#[test]
fn operations_match_the_document() {
    let documented = documented();

    let ids: Vec<_> = documented.iter().map(|doc| doc.id.as_str()).collect();
    let implemented: Vec<_> = Operation::ALL.iter().map(|op| op.id()).collect();
    assert_eq!(ids, implemented);

    for (doc, op) in documented.iter().zip(Operation::ALL) {
        let id = op.id();
        let case = op.case();
        assert_eq!(format!("{op:?}").to_uppercase(), id.replace('.', "").to_uppercase());
        assert_eq!((case.all, case.any), (doc.all, doc.any), "requirements of {id}");

        // Nothing is lost, but the replica is in each of its modes
        let degraded = Evidence {
            lost_peer: true,
            ..lost("")
        };
        for (evidence, mode, expected) in [
            (lost(""), Mode::Online, doc.online),
            (
                degraded,
                Mode::Degraded,
                if doc.degraded == "check" {
                    doc.online
                } else {
                    doc.degraded
                },
            ),
            (standing(Standing::Fenced, ""), Mode::Isolated, doc.isolated),
            (standing(Standing::Ungranted, "A"), Mode::Recovering, doc.recovering),
        ] {
            assert_eq!(evidence.mode(), mode);
            assert_eq!(decide(id, &evidence), expected, "AVL01.{id}.{}", letter(mode));
        }

        // Without keys the document says why, and a `check` has something to check unless it needs nothing
        match doc.literal {
            Some("excluded") => assert_eq!(doc.online, "unsupported", "{id}"),
            Some("report") => assert_eq!(doc.online, "report", "{id}"),
            Some(_) => assert_eq!(doc.online, "allow", "{id}"),
            None => assert!(doc.degraded == "check" && !doc.needs_nothing(), "{id}"),
        }
        assert_eq!(doc.offline, "unreachable", "{id}");
        let absent = ["BUS", "LIVE", "READY"].contains(&id);
        assert_eq!(
            doc.standalone,
            if absent {
                "absent"
            } else {
                "legacy"
            },
            "{id}"
        );
    }

    // No branch of an unknown row, and the totals that the document states
    let rows = table(OPERATIONS);
    let conditional = rows.iter().filter(|row| row[2] == "branch").count();
    let branches = table(BRANCHES).len();
    assert_eq!((rows.len(), conditional, branches, documented.len()), (74, 23, 58, 109));
    assert_eq!(rows.len() - conditional + branches, documented.len());
    assert!(MATRIX.contains("The 74 rows give 370 HA cells and 74 standalone controls. Expanding 23 conditional rows into 58 branches gives 109 distinct operation cases, or 436 local HA decisions across N, D, I and R before injecting faults."));
}

// The vectors

struct Vector {
    id: &'static str,
    condition: &'static str,
    /// Every situation that the condition describes.
    evidence: fn() -> Vec<Evidence>,
    expected: &'static [(&'static str, Outcome)],
}

/// A missed pull at an offset in nanoseconds from the cutoff, which each of the two deadlines sets and both at once.
fn around_cutoff(standing: Standing, offset: i64) -> Vec<Evidence> {
    let cutoff = Duration::from_mins(10);
    let now = Duration::from_nanos(cutoff.as_nanos().try_into().map(|ns: u64| ns.strict_add_signed(offset)).unwrap());
    let later = Duration::from_secs(1);
    let max_age = Duration::from_mins(3);

    [(cutoff, cutoff + later), (cutoff + later, cutoff), (cutoff, cutoff)]
        .map(|(expires, too_old)| {
            let age = PolicyAge {
                expires,
                last_verified: too_old.checked_sub(max_age).unwrap(),
                max_age,
                activation_guaranteed: true,
            };
            Evidence {
                standing,
                missed_pull: true,
                ..lost(if age.is_current(now) {
                    ""
                } else {
                    "C"
                })
            }
        })
        .into()
}

const VECTORS: [Vector; 29] = [
    Vector {
        id: "bus",
        condition: "B",
        evidence: || vec![lost("B")],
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
        evidence: || vec![lost("P")],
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
        evidence: || vec![lost("F")],
        expected: &[
            ("LOGIN.factor.D DEVICE.factor.D SSO.factor.D PASSKEY.normal.D MFA.prove.D", Outcome::TempError),
            ("LOGIN.plain.D DEVICE.plain.D SSO.plain.D PERSONAL.normal.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "mail",
        condition: "M",
        evidence: || vec![lost("M")],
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
        evidence: || vec![lost("M")],
        expected: &[
            ("DEVICE.mail.D DEVICE.both.D PASSKEY.mail.D PERSONAL.mail.D SSO.mail.D SSO.both.D", Outcome::TempError),
            ("DEVICE.factor.D PERSONAL.normal.D SSO.factor.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "account-mail",
        condition: "M",
        evidence: || vec![lost("M")],
        expected: &[
            ("REGISTER.mail.D MAIL.send.D", Outcome::TempError),
            ("REGISTER.local.D REGISTER.enroll.D MAIL.local.D PROOF.verify.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "enrollment",
        condition: "F",
        evidence: || vec![lost("F")],
        expected: &[
            ("REGISTER.enroll.D PROOF.verify.D FACTOR.verify.D", Outcome::TempError),
            ("REGISTER.local.D PROOF.password.D FACTOR.remove.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "removal",
        condition: "M",
        evidence: || vec![lost("M")],
        expected: &[
            ("ORG.local.D FACTOR.remove.D ADMIN.local.D USERDEL.D EMERGENCY.local.D", Outcome::Allow),
            ("ORG.mail.D FACTOR.issue.D ADMIN.mail.D RECIPIENT.issue.D", Outcome::TempError),
        ],
    },
    Vector {
        id: "relay",
        condition: "L",
        evidence: || vec![lost("L")],
        expected: &[
            ("RELAY.remote.D", Outcome::TempError),
            ("PUSH.D", Outcome::Skip),
            ("RELAY.local.D EDIT.D LOGIN.plain.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "blocked",
        condition: "W only",
        evidence: || vec![lost("W")],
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
        // Losing Q loses W as well, even if the evidence still claims W
        evidence: || vec![lost("Q"), lost("Q W")],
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
        evidence: || vec![lost("Q V")],
        expected: &[("ABYTES.D SBYTES.D", Outcome::TempError)],
    },
    Vector {
        id: "mapping",
        condition: "B and V, Q verifies the exact grant version",
        evidence: || vec![lost("B V")],
        expected: &[("ABYTES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "local-hub",
        condition: "H for both hubs",
        evidence: || vec![lost("H")],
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
        evidence: || vec![lost("U")],
        expected: &[("AUP.D SUP.D", Outcome::TempError), ("ARES.D SRES.D ABYTES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "auxiliary",
        condition: "X for each tested path",
        evidence: || vec![lost("X")],
        expected: &[
            ("ICON.fill.D ICON.read.D ICON.redirect.D WEB.D BREACH.remote.D", Outcome::TempError),
            ("BREACH.manual.D SYNC.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "attachment-copy",
        condition: "AW",
        evidence: || vec![lost("AW")],
        expected: &[
            ("ARES.D AUP.D ADEL.D USERDEL.D INVITE.cleanup.D", Outcome::TempError),
            ("JT.D", Outcome::Defer),
            ("AGRANT.D ABYTES.D SRES.D SYNC.D INVITE.mail.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "attachment-read",
        condition: "AR",
        evidence: || vec![lost("AR")],
        expected: &[("AGRANT.D ABYTES.D AUP.D", Outcome::TempError), ("ARES.D SBYTES.D", Outcome::Allow)],
    },
    Vector {
        id: "send-copy",
        condition: "SW",
        evidence: || vec![lost("SW")],
        expected: &[
            ("SRES.D SUP.D SDEL.D USERDEL.D", Outcome::TempError),
            ("JP.D", Outcome::Defer),
            ("SGRANT.D SBYTES.D ARES.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "combined",
        condition: "B, SW and SR",
        evidence: || vec![lost("B SW SR")],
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
        // The job store verifies the generation, a stale one is a missing key here
        evidence: || vec![lost("J")],
        expected: &[
            ("JP.D JT.D JM.D JA.D JR.mail.D JC.D", Outcome::Defer),
            ("NOTICE.worker.D", Outcome::Skip),
            ("EDIT.D", Outcome::Allow),
        ],
    },
    Vector {
        id: "peer",
        condition: "Peer lost, copies and other keys intact",
        evidence: || {
            vec![Evidence {
                lost_peer: true,
                ..lost("")
            }]
        },
        expected: &[("EDIT.D SYNC.D", Outcome::Allow), ("JC.D", Outcome::Run)],
    },
    Vector {
        id: "before",
        condition: "Missed pull, just before cutoff under A3",
        evidence: || around_cutoff(Standing::Admitted, -1),
        expected: &[("SYNC.D LOGIN.plain.D EDIT.D", Outcome::Allow), ("JP.D", Outcome::Run)],
    },
    Vector {
        id: "cutoff",
        condition: "At cutoff, C fails",
        evidence: || around_cutoff(Standing::Admitted, 0),
        expected: &[
            ("SYNC.R LOGIN.plain.R EDIT.R", Outcome::TempError),
            ("JP.R", Outcome::Defer),
            ("HUB.keep.R", Outcome::Close),
        ],
    },
    Vector {
        id: "after",
        condition: "After cutoff without re-entry, even on restart",
        evidence: || {
            [Standing::Admitted, Standing::Granted, Standing::Ungranted]
                .into_iter()
                .flat_map(|standing| around_cutoff(standing, 1))
                .collect()
        },
        expected: &[
            ("SYNC.R LOGIN.plain.R EDIT.R", Outcome::TempError),
            ("JP.R", Outcome::Defer),
            ("LIVE.R", Outcome::Allow),
        ],
    },
    Vector {
        id: "superseded",
        condition: "Before cutoff but A3 no longer assured",
        evidence: || {
            let age = PolicyAge {
                expires: Duration::from_mins(2),
                last_verified: Duration::ZERO,
                max_age: Duration::from_mins(2),
                activation_guaranteed: false,
            };
            assert!(!age.is_current(Duration::from_mins(1)));
            vec![lost("C")]
        },
        expected: &[("SYNC.R", Outcome::TempError), ("JC.R", Outcome::Defer)],
    },
    Vector {
        id: "identity",
        condition: "K fails while in D, immediately enter R",
        evidence: || vec![lost("K"), lost("K B")],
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
        evidence: || {
            vec![
                lost("A"),
                lost("T"),
                standing(Standing::Granted, "A"),
                standing(Standing::Granted, "T"),
                // The fence outlives the loss, and wins over the reasons for recovery
                standing(Standing::Fenced, ""),
                standing(Standing::Fenced, "K C"),
                lost("A K C"),
            ]
        },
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
        evidence: || vec![standing(Standing::Ungranted, "A"), standing(Standing::Ungranted, "A T")],
        expected: &[
            ("ALIVE.R", Outcome::TempError),
            ("LIVE.R", Outcome::Allow),
            ("READY.R", Outcome::Report),
            ("JC.R", Outcome::Defer),
        ],
    },
];

fn vector(id: &str) -> &'static Vector {
    VECTORS.iter().find(|vector| vector.id == id).unwrap_or_else(|| panic!("unknown vector {id}"))
}

/// Runs a vector and returns how many outcomes it has.
fn run_vector(policy: &impl AvailabilityPolicy, vector: &Vector) -> usize {
    let mut outcomes = 0;
    for (cells, expected) in vector.expected {
        for cell in cells.split(' ') {
            let (id, mode) = cell.rsplit_once('.').unwrap();
            for evidence in (vector.evidence)() {
                let name = format!("AVL01.case.{} AVL01.{cell} with {evidence:?}", vector.id);
                assert_eq!(letter(evidence.mode()), mode, "{name}");
                assert_eq!(policy.evaluate(operation(id), &[], &evidence), *expected, "{name}");
            }
            outcomes += 1;
        }
    }
    outcomes
}

#[test]
fn vectors_match_the_document() {
    let documented = table(VECTOR_TABLE);
    assert_eq!(documented.len(), VECTORS.len());

    for (row, vector) in documented.iter().zip(&VECTORS) {
        assert_eq!((row[0], row[1]), (vector.id, vector.condition));
        let expected: Vec<_> =
            row[2].split('`').skip(1).step_by(2).map(|group| group.split_once(" = ").unwrap()).collect();
        let implemented: Vec<_> = vector.expected.iter().map(|(cells, outcome)| (*cells, word(*outcome))).collect();
        assert_eq!(expected, implemented, "AVL01.case.{}", vector.id);
    }
}

#[test]
fn every_vector_has_its_outcomes() {
    let outcomes: usize = VECTORS.iter().map(|vector| run_vector(&Verified, vector)).sum();
    assert_eq!(outcomes, 216);
}

// Dependencies that fail on their own

/// Loses each key alone for each operation, whether it needs the key or not.
#[test]
fn each_key_fails_alone() {
    for doc in documented() {
        for lost_key in Key::ALL {
            let evidence = lost(&format!("{lost_key:?}"));
            let name = format!("AVL01.{}.{}.{lost_key:?}", doc.id, letter(evidence.mode()));
            // V doesn't impair a replica that has Q
            let mode = match lost_key {
                Key::A | Key::T => Mode::Isolated,
                Key::K | Key::C => Mode::Recovering,
                Key::V => Mode::Online,
                _ => Mode::Degraded,
            };
            assert_eq!(evidence.mode(), mode, "{name}");
            assert_eq!(decide(&doc.id, &evidence), doc.without(lost_key), "{name}");

            // Every key that the document requires is a veto
            if doc.all.contains(Keys::of(&[lost_key])) {
                assert!(!Verified.evaluate(operation(&doc.id), &[], &evidence).admits(), "{name}");
            }
        }
    }
}

/// The rows that no vector of AVL-01 names, with outcomes that don't come from the document.
#[test]
fn rows_without_a_vector() {
    const READS: [&str; 4] = ["PRE", "READ", "VIEW", "ADMINREAD"];
    const WRITES: [&str; 7] = ["REQUEST", "ROTATE", "COMPOUND", "IMPORT", "EVENTS", "SEND", "TEXT"];
    const UNSUPPORTED: [&str; 3] = ["CONFIG", "BACKUP", "TEST"];

    let named: BTreeSet<_> = VECTORS
        .iter()
        .flat_map(|vector| vector.expected)
        .flat_map(|(cells, _)| cells.split(' '))
        .map(|cell| cell.rsplit_once('.').unwrap().0)
        .collect();
    let unnamed: BTreeSet<_> = Operation::ALL.iter().map(|op| op.id()).filter(|id| !named.contains(id)).collect();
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

// Steps that an operation can't succeed without, rule 5 of AVL-01

#[test]
fn proof_with_a_code_needs_the_factor_state() {
    // Session reset, account deletion, purge and organization deletion, all of which accept a one-time code
    for id in ["ACCOUNT", "USERDEL", "ADEL", "ORG.local"] {
        for proof in [Operation::ProofVerify, Operation::FactorVerify] {
            let with_code = |missing| word(Verified.evaluate(operation(id), &[proof], &lost(missing)));
            assert_eq!(with_code("F"), "temp_error", "{id} with {proof:?}");
            assert_eq!(with_code("W"), "temp_error", "{id} with {proof:?}");
            for independent in ["", "M", "B", "P", "L", "J", "B P M L J"] {
                assert_eq!(with_code(independent), "allow", "{id} with {proof:?} and without {independent}");
            }
        }
        // The password proves the same without a factor
        let with_password = Verified.evaluate(operation(id), &[Operation::ProofPassword], &lost("F"));
        assert_eq!(word(with_password), "allow", "{id}");
        assert_eq!(decide(id, &lost("F")), "allow", "{id}");
    }
}

#[test]
fn a_step_adds_its_requirements() {
    let keyless = |op: &Operation| op.case().all.is_empty();

    for outer in Operation::ALL {
        for step in Operation::ALL {
            for lost_key in Key::ALL {
                let evidence = lost(&format!("{lost_key:?}"));
                let alone = Verified.evaluate(*outer, &[], &evidence);
                let step_alone = Verified.evaluate(*step, &[], &evidence);
                let together = Verified.evaluate(*outer, &[*step], &evidence);
                let name = format!("{} with {} and without {lost_key:?}", outer.id(), step.id());

                if step_alone.admits() {
                    assert_eq!(together, alone, "{name}");
                } else if !keyless(outer) {
                    assert!(!together.admits(), "{name}");
                }
                // A connection stays, and the probes always answer
                if keyless(outer) && alone.admits() && !matches!(outer, Operation::Info) {
                    assert!(together.admits(), "{name}");
                }
            }
        }
    }

    // A login with its challenge, and any of several steps
    let login = [Operation::ProofPassword, Operation::MfaProve];
    assert_eq!(Verified.evaluate(Operation::LoginFactor, &login, &lost("F")), Outcome::TempError);
    assert_eq!(Verified.evaluate(Operation::LoginFactor, &login, &lost("B P M")), Outcome::Allow);
    assert_eq!(Verified.evaluate(Operation::Shared, &[Operation::Compound], &lost("W")), Outcome::TempError);
}

// The three rules of AVL-02

/// `AVL01.case.bus` and `AVL01.case.combined`
#[test]
fn bus_outage_permits_durable_writes() {
    run_vector(&Verified, vector("bus"));
    run_vector(&Verified, vector("combined"));

    for id in ["EDIT", "SHARED", "COMPOUND", "IMPORT", "ROTATE", "ACCOUNT", "ORG.local", "SEND", "AUP", "REFRESH"] {
        assert_eq!(decide(id, &lost("B")), "allow", "{id}");
    }
    // Only the remote hint itself is lost, and the hubs say that they can miss one
    let affected: Vec<_> = Operation::ALL
        .iter()
        .filter(|op| Verified.evaluate(**op, &[], &lost("B")) != Verified.evaluate(**op, &[], &lost("")))
        .map(|op| op.id())
        .collect();
    assert_eq!(affected, ["HUB.open", "HUB.keep", "ANON.open", "ANON.keep", "BUS"]);
}

/// `AVL01.case.provider`
#[test]
fn identity_provider_outage_preserves_native_use() {
    run_vector(&Verified, vector("provider"));

    let refused: Vec<_> = Operation::ALL
        .iter()
        .filter(|op| !Verified.evaluate(**op, &[], &lost("P")).admits() && op.case().all.contains(keys("W")))
        .map(|op| op.id())
        .collect();
    assert_eq!(refused, ["CHAL.sso", "START", "SSO.plain", "SSO.factor", "SSO.mail", "SSO.both", "FEDERATED"]);

    // The outage doesn't replace a factor either
    assert_eq!(decide("LOGIN.factor", &lost("P F")), "temp_error");
}

/// `AVL01.case.factor`, `AVL01.case.mail` and `AVL01.case.enrollment`
#[test]
fn missing_required_factor_blocks_the_login() {
    for id in ["factor", "mail", "enrollment"] {
        run_vector(&Verified, vector(id));
    }

    for id in [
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
    ] {
        for evidence in relevant_evidence(operation(id)) {
            if !evidence.verified.contains(keys("F")) {
                assert_ne!(decide(id, &evidence), "allow", "{id} with {evidence:?}");
            }
        }
    }
    // The code can be sent by mail only, but one that was sent before is still good
    assert_eq!(decide("MFA.issue", &lost("M")), "temp_error");
    assert_eq!(decide("MFA.prove", &lost("M")), "allow");
}

// Properties of the whole table

/// A client logs out and can erase its data on these responses.
#[test]
fn no_outage_looks_like_a_rejection() {
    for op in Operation::ALL {
        let never_offered = ["CONFIG", "BACKUP", "TEST"].contains(&op.id());
        for evidence in relevant_evidence(*op) {
            let outcome = Verified.evaluate(*op, &[], &evidence);
            match outcome.status().map(|status| status.code) {
                None | Some(503) => {}
                // Terminal because of the deployment, not because of an outage. None of these issues a token.
                Some(400) => assert!(never_offered, "{} with {evidence:?}", op.id()),
                status => panic!("{} has status {status:?} with {evidence:?}", op.id()),
            }
        }
    }
    assert_eq!(Outcome::TempError.status(), Some(Status::ServiceUnavailable));
}

/// Nothing that removes or denies access waits for mail. Recovery replaces access and has to announce it.
#[test]
fn only_new_access_and_notices_need_mail() {
    let needs_mail: Vec<_> =
        Operation::ALL.iter().filter(|op| op.case().all.contains(keys("M"))).map(|op| op.id()).collect();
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
    let check = |evidence: &Evidence| {
        let has = |names| evidence.verified.without(evidence.disabled).contains(keys(names));
        let fenced = evidence.standing == Standing::Fenced;
        let holder = matches!(evidence.standing, Standing::Granted | Standing::Admitted);
        let admitted = evidence.standing == Standing::Admitted;
        let gated = has("A T K C");
        let impaired = Key::ALL.into_iter().any(|key| {
            let key = Keys::of(&[key]);
            key != keys("V") && !evidence.verified.contains(key) && !evidence.disabled.contains(key)
        });
        let condition = impaired || evidence.missed_pull || evidence.lost_peer;

        let applies = [
            (Mode::Isolated, fenced || (holder && !has("A T"))),
            (Mode::Recovering, !fenced && ((!admitted && (!holder || has("A T"))) || (has("A T") && !gated))),
            (Mode::Degraded, admitted && gated && condition),
            (Mode::Online, admitted && gated && !condition),
        ];
        let modes: Vec<_> = applies.iter().filter(|(_, applies)| *applies).map(|(mode, _)| *mode).collect();
        assert_eq!(modes, [evidence.mode()], "{evidence:?}");
    };

    let disabled = ["", "P", "M L", "V"].map(keys);
    for missing in subsets(keys("A T K C Q W V B AW M L")) {
        for standing in STANDINGS {
            for disabled in disabled {
                for (missed_pull, lost_peer) in [(false, false), (true, false), (false, true), (true, true)] {
                    check(&Evidence {
                        standing,
                        verified: Keys::ALL.without(missing),
                        disabled,
                        missed_pull,
                        lost_peer,
                    });
                }
            }
        }
    }

    // The outcomes alone can't tell these two apart, but only one of them has to wait for a release
    assert_eq!(standing(Standing::Fenced, "").mode(), Mode::Isolated);
    assert_eq!(standing(Standing::Granted, "").mode(), Mode::Recovering);
}

/// Covers every combination that can matter. An operation is admitted exactly if the replica serves and nothing is missing.
#[test]
fn decisions_are_total_and_deterministic() {
    for op in Operation::ALL {
        let Case {
            all,
            any,
            ..
        } = op.case();
        for evidence in relevant_evidence(*op) {
            let outcome = Verified.evaluate(*op, &[], &evidence);
            assert_eq!(outcome, Verified.evaluate(*op, &[], &evidence.clone()));

            let serving = matches!(evidence.mode(), Mode::Online | Mode::Degraded);
            let verified = evidence.verified;
            let complete = verified.contains(all)
                && (any.is_empty() || verified.intersects(any))
                && (verified.contains(keys("Q")) || !all.contains(keys("W")));
            let keyless = all.is_empty() && any.is_empty();
            if outcome.admits() && !keyless {
                assert!(serving && complete, "{} with {evidence:?}", op.id());
            }
            if serving && complete && !["CONFIG", "BACKUP", "TEST"].contains(&op.id()) {
                assert!(outcome.admits(), "{} with {evidence:?}", op.id());
            }
        }
    }
}

// Features that the deployment doesn't use

#[test]
fn a_disabled_feature_neither_impairs_nor_permits() {
    let without_push = Evidence {
        disabled: keys("L"),
        ..lost("L")
    };
    assert_eq!(without_push.mode(), Mode::Online);
    assert_eq!(decide("RELAY.local", &without_push), "allow");
    // Choosing this branch is a mistake of the caller
    assert_eq!(decide("RELAY.remote", &without_push), "temp_error");

    // A contradiction isn't evidence
    let contradictory = Evidence {
        disabled: keys("L"),
        ..lost("")
    };
    assert_eq!(decide("RELAY.remote", &contradictory), "temp_error");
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
        standing(Standing::Ungranted, "A T K C Q W AR SR V AW SW U B H P F M L J X")
    };

    let run_all = |availability: &Availability<Counting<'_>>| {
        Operation::ALL.iter().filter_map(|op| availability.decide(*op, &[Operation::ProofVerify], observe)).count()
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
