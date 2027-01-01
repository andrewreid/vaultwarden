# AVL-02 AvailabilityPolicy

`AvailabilityPolicy` decides what a replica may do with the evidence that it has. It is the matrix of
[AVL-01](AVL-01-operation-matrix.md) in Rust, and a test fails when the two differ. Work package
[AVL-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Availability-Policy#avl-02-introduce-availabilitypolicy-with-standalone-defaults),
under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

**Nothing changes for a standalone server.** As FND-05 requires, the module is declared `#[cfg(test)]`, so the server
doesn't contain it. Code of the server that used it wouldn't compile. There is no new setting, dependency or output.

## Parts

The policy is in [`src/availability.rs`](../../src/availability.rs), its tests in
[`src/availability/tests.rs`](../../src/availability/tests.rs).

| Part | What it is |
|---|---|
| `Key`, `Keys` | The 20 evidence keys of AVL-01 under the same names, and a set of them |
| `Operation` | The 109 operations: 51 rows without branches and 58 branches of the other 23. Each has its ID, its class, the keys that it needs and, as its documentation, the selector of its branch. Also `Unresolved` for a row whose branch is unknown |
| `Fact`, `Proof` | What a caller has to state about a login or a protected action, see [below](#facts-and-proofs) |
| `Class` | The kind of work, which determines the words in the columns N, I and R and on the loss of a key |
| `Evidence`, `Feature` | What the replica knows at this moment. `mode()` derives the mode from it. Its fields are private, so it is consistent once it exists |
| `PolicyAge` | Whether the age of a distributed policy still permits `C` |
| `Outcome` | The words of AVL-01, whether they admit the operation, and the status that AVL-01 proposes for them |
| `AvailabilityPolicy`, `Verified` | The interface, and the policy of AVL-01 |
| `Availability` | `Standalone`, the default, which has no policy, or `Policy` with one |

`evaluate(operation, steps, evidence)` is synchronous. It has no state, does no I/O and reads no clock, setting or global.

### Inputs

| Input | Meaning |
|---|---|
| `operation` | The row or branch, with its proof if it has the choice. The caller selects a branch from trusted state, never from a lookup that failed |
| `steps` | What else the operation can't succeed without, in any order. Empty for most |
| `standing` | `Fenced`, `Ungranted`, `Granted` or `Admitted`. The observer keeps `Fenced` until the explicit release |
| `verified` | The keys that hold. Unknown, expired or wrongly scoped evidence is left out. `Evidence::new` drops `W` without `Q` |
| `unused` | Features that the deployment or replica is configured without: SSO, mail, push, jobs and WebSocket. No other key can be left out, as every profile needs it. An unused one doesn't make the replica degraded, and doesn't count as verified |
| `with_missed_pull`, `with_lost_peer` | Make the replica degraded without taking a key |
| `PolicyAge` | Takes `C` at the cutoff, without the guarantee of A3, and if the last verification is later than now |

No number that depends on C1 to C13 is in the code. Intervals, leases, copies and deadlines are behind the keys, and
`PolicyAge` takes the allowed age as a parameter.

### Facts and proofs

A caller can't leave out what it doesn't know. This is checked when it is compiled, not by the policy:

```rust
Operation::login(factor: Fact, device_mail: Fact)  // also device, sso, passkey(mail), personal(mail)
Operation::UserDel(Proof)                          // also Account, OrgLocal and ADel
Operation::Unresolved(Unresolved::Invite)          // any other row whose branch is unknown

enum Fact { Required, NotRequired, Unresolved }    // From<Result<bool, E>>, where an error is Unresolved
enum Proof { NotRequired, Password, OneTimeCode, Unresolved }
```

- **Logins.** The branches of LOGIN, DEVICE, SSO, PASSKEY and PERSONAL have no names outside of the module.
  `Operation::Login` holds the selected one, which nobody else can see, create or exchange. So the only way to a login
  without a factor is to state that none is required. One unresolved fact makes the whole login unresolved.
- **Protected actions.** ACCOUNT, ORG.local, ADEL and USERDEL have actions that accept a password or a one-time code. There
  is no such operation without a `Proof`. Its requirements are those of PROOF.password or PROOF.verify, so a code needs
  `F`. `NotRequired` is for their other actions, such as the change of a profile or the deletion of a user by an admin.
- **`Unresolved`** is refused whatever the evidence is: `temp_error`, or `defer` for JR and `skip` for NOTICE. The hubs don't
  have it, as a connection is known to be new or established.

### The decision, in order

1. **Mode.** The first that applies: isolated with a fence, or if a holder of a grant lacks `A` or `T`. Recovering
   if not admitted, or without `A`, `T`, `K` or `C`. Degraded if another key is missing that isn't of an unused feature, except
   `V`, or after a missed pull or the loss of a peer. Else online. The loss of `Q` takes `W` with it.
2. **Isolated or recovering:** the word of that column.
3. **Liveness, readiness and what isn't offered:** the word of the column N. They need nothing.
4. **An established connection:** `degraded` if `Q`, `H`, `B` or `W` or a step is missing. It isn't closed.
5. **A missing requirement**, of the operation, its proof or any step, or an unknown branch: `temp_error`, `defer` or `skip`,
   by class.
6. **A new connection** without `B` or `W`: `degraded`.
7. Else the word of the column N.

## Standalone

`Availability::decide` returns `None` for a standalone server, which is no decision and not permission. It has no
policy that it could ask, and doesn't run the closure that would collect evidence. `standalone_consults_no_policy`
counts both, with every dependency lost: 0 for each of the 109 operations, and 109 when there is a policy.

`capabilities()` is `&[]`, as for all providers at REL-00. `PerOperation` promises enforcement, which doesn't exist yet.

## Comparison with AVL-01

The tests parse the document itself, and know each of its tables by its header. Another one fails.

| Of the document | Compared with |
|---|---|
| Keys and modes | `Key::ALL` and `Mode`, each in order |
| 74 rows and 58 branches | IDs in order, the selector, the required keys including `Q or V`, and the words in N, D, I, R and on loss. Columns S and O are checked for their words, as they aren't decisions |
| Rules | The order of their IDs |
| Protected-proof compositions | The operations that take a `Proof`, and the operation that each proof stands for |
| 32 vectors | Every cell in full: condition, snapshots and expected outcomes. The snapshots are then built from that same text, and each of the 240 outcomes is evaluated for each of its snapshots, 388 decisions in all. An outcome without a snapshot fails |
| Totals | 74 rows, 23 with branches, 109 operations and 436 decisions |

**Other prose isn't compared.** That includes what makes a key true and the text of the rules. A change to it has to be
carried over by hand. `build.yml` also runs for a change to the matrix alone.

For this, AVL-01 got IDs for its rules, a column with the snapshots of each vector, the section on
[protected-proof compositions](AVL-01-operation-matrix.md#protected-proof-compositions) and the vectors `unresolved`,
`later-code` and `later-mail`. None of its decisions changed, and its 216 other outcomes are the same.

## Tests

Cargo doesn't run `compile_fail` examples of a binary. [`tests/availability_api.rs`](../../tests/availability_api.rs)
calls `rustc` instead, on the module itself with a few lines next to it. Naming a login branch, moving or replacing
what the facts selected, creating it, omitting a proof and making up evidence each have to fail with their own error,
and the intended calls have to compile.

| Test | Covers |
|---|---|
| `callers_cannot_skip_facts_or_proofs` | The above |
| `snapshots_mean_what_they_say` | The standing, keys, mode and flags of each of the 47 snapshots that the vectors use, written out |
| `snapshots_surround_the_cutoff` | The exact times and deadlines of those around the cutoff |
| `each_loss_has_its_exact_outcome` | 109 operations in 4 standings, without any one, two or three of the 20 keys, needed or not. The expected word is computed from the document |
| `combined_losses` | Two and more keys at once, with outcomes written out |
| `rows_without_a_vector` | The 15 rows that no vector names, among them IMPORT, ROTATE, COMPOUND, REQUEST, VIEW and TEXT, with outcomes written out |
| `facts_select_the_login_branch` | Every combination of facts, and that a failed lookup isn't an answer |
| `an_unknown_branch_is_always_refused` | Every row that can be unresolved, and every protected action with an unresolved proof |
| `a_code_needs_the_factor_state` | The four protected operations with each proof. None needs mail |
| `every_step_counts_in_any_order` | Every pair of an operation and a step, with a harmless step before or after it |
| `a_later_step_that_fails_refuses_the_operation` | The same for the cases that matter most, with outcomes written out |
| `bus_outage_permits_durable_writes` | `AVL01.case.bus`, `AVL01.case.combined`. Only the hubs and BUS notice the outage |
| `identity_provider_outage_preserves_native_use` | `AVL01.case.provider`. Exactly the seven operations that use the provider are refused |
| `missing_required_factor_blocks_the_login` | `AVL01.case.factor`, `AVL01.case.mail`, `AVL01.case.enrollment`, and the three new vectors. Also the 15 operations that need a factor, listed by hand, with everything else failing as well |
| `no_outage_looks_like_a_rejection` | The status of each outcome. No outage leads to 401 or 403. 400, which `invalid_grant` needs, is only for CONFIG, BACKUP and TEST, which are never offered |
| `only_new_access_and_notices_need_mail` | The complete list of operations that need `M`. The only one that replaces access is RECOVER, the exception of AVL-01 |
| `modes_are_mutually_exclusive` | The entry conditions of the four modes, written independently, without up to four keys. Exactly one holds |
| `an_unused_feature_neither_impairs_nor_permits` | Each of the five features |
| `a_policy_age_needs_a_consistent_clock` | Both deadlines, and a verification in the future |

### Changes that the tests have to notice

Each was made on its own. Without a change all tests pass.

| Change | Failing tests, among others |
|---|---|
| A job that lacks a key is skipped, not deferred | `operations_match_the_document` |
| INVITE.cleanup doesn't need `AW` | `operations_match_the_document` |
| A new connection checks `B` and `W` before `Q` and `H` | `combined_losses` |
| EMERGENCY.reject needs `M` | `only_new_access_and_notices_need_mail` |
| EDIT needs `B` | `bus_outage_permits_durable_writes` |
| LOGIN.plain needs `P` | `identity_provider_outage_preserves_native_use` |
| SSO.factor or DEVICE.both doesn't need `F` | `missing_required_factor_blocks_the_login` |
| An unresolved login is one without a factor, or a failed lookup means that none is required | `facts_select_the_login_branch` |
| An unresolved proof is none, or a code has the requirements of a password | `missing_required_factor_blocks_the_login` |
| ADEL ignores its proof | `a_code_needs_the_factor_state` |
| Only the first or only the last step counts | `a_later_step_that_fails_refuses_the_operation` |
| ORG.local ignores its proof, or a step, without `F` and `P` | `combined_losses` |
| NOTICE.worker defers without `J` and `M` | `combined_losses` |
| EMERGENCY.reject or EDIT is refused without `B` and `M` | `combined_losses` |
| An isolated replica is recovering, always or only without `F` and `X` | `modes_are_mutually_exclusive` |
| Recovering is checked before isolated | `modes_are_mutually_exclusive` |
| ABYTES always needs `Q` | `each_loss_has_its_exact_outcome` |
| `temp_error` is 401, or `unsupported` is 503 | `no_outage_looks_like_a_rejection` |
| `W` holds without `Q` | `combined_losses` |
| The policy is still valid at the cutoff, or if verified in the future | `a_policy_age_needs_a_consistent_clock` |
| A feature stands for `Q` | `an_unused_feature_neither_impairs_nor_permits` |
| Standalone collects evidence | `standalone_consults_no_policy` |
| A login branch, or what holds it, is visible outside of the module | `callers_cannot_skip_facts_or_proofs` |
| A vector has no snapshot | `every_vector_has_its_outcomes` |
| A vector loses another key as well, in its text or only when the snapshot is read | `vectors_match_the_document`, `snapshots_mean_what_they_say` |
| In the document: a requirement, selector, cell or loss, a removed row or an added branch | `operations_match_the_document` |
| In the document: a vector's outcome or snapshot, or a cell outside of the quotes | `vectors_match_the_document` |
| In the document: two rules swapped, or a table with another header | `the_document_has_the_known_structure` |
| In the document: a mode twice | `keys_and_modes_match_the_document` |
| In the document: another proof in a composition | `compositions_match_the_document` |

## Where AVL-01 leaves room

No contradiction was found. These are readings, none of which changes an outcome in its tables.

| AVL-01 | Reading here |
|---|---|
| Rule 3 resolves requirements in D only, and N is `allow` | They are checked in N as well. Online means that nothing is missing, so this only matters if the caller names an operation of an unused feature. It is then refused |
| "Disabled features stay disabled", without saying what their keys are | They are neither verified nor a reason for D |
| The absence of `V` "does not impair service" while `Q` holds | It alone leaves the replica online |
| I and R have the same outcome in every row | Kept. Only the mode tells them apart, so whoever acts on a decision has to look at it: only isolation waits for a release |
| ACCOUNT, USERDEL, ADEL and ORG.local didn't say that some of their actions accept a one-time code, which needs `F` | Rule 5 covers it. AVL-01 now lists the compositions, and the types here demand the proof |
| Rule 5 doesn't say which word a refused step leads to | That of the operation, not of the step |
| The unresolved selector has "the missing-key result", without an ID | `unresolved` in place of the branch, now in AVL-01 as well |

## For the next packages

- **AVL-03** removes `#[cfg(test)]`, puts a scoped `allow(dead_code)` on what is still unused, and supplies `Evidence`. It
  has to leave out what it can't verify, and to latch isolation: `Fenced` stays across restored connectivity until the
  explicit release. An unknown grant history isn't a confirmed `Ungranted`, so keep the two apart.
- **CFG-05** constructs `Availability` from the selector. `Standalone` is its default.
- **AVL-04** enforces the decisions, at admission and again at use, and only then declares `PerOperation`. It states the
  facts and proofs and passes the steps. A notice is never a step, as it would then block what it is about: evaluate
  NOTICE after the commit.
- **AVL-04** also tests how each handler is classified where it names a branch directly, such as those of REGISTER and
  INVITE, with `Unresolved` for a failed lookup. It pins protected enrollment in password reset to
  `OrgLocal` with the proof that was given, never `NotRequired`.
- **IAM-04** verifies the responses on the wire for failed lookups and unavailable MFA.
- **AVL-05** and **CFG-09** supply `PolicyAge`. All of its times have to be of one trusted clock that a restart doesn't reset.
- **Not decisions of this policy**, though AVL-01 asks for tests of them: that a wrong factor keeps its normal rejection and
  SSO-only restrictions survive (IAM-04), that a confirmed revocation closes a socket in any mode (IAM-05, AVL-04), that a
  stale scan can't approve a rejected recovery (JOB-05), and that a superseded worker can't resume (JOB-04).
- **FND-01 and FND-05** say that only verified Read and existing Bytes remain while commits are blocked. That is older than
  AVL-01, which also admits a new socket as `degraded` while `Q` and `H` hold. Their wording should be clarified to allow
  that. This package doesn't edit them.

## Acceptance criteria

| Criterion | Evidence |
|---|---|
| Existing standalone fixtures pass with default behavior | [Results](#results), with fixtures and snapshots unchanged |
| Table tests cover independently failing dependencies | `each_loss_has_its_exact_outcome`, `combined_losses`, `rows_without_a_vector`, `every_vector_has_its_outcomes` |
| A bus outage permits durable writes | `bus_outage_permits_durable_writes` |
| An unavailable IdP preserves permitted native use | `identity_provider_outage_preserves_native_use` |
| Missing required MFA blocks the affected login | `missing_required_factor_blocks_the_login` |

### Results

On macOS 27.3 (arm64) with Rust 1.100.1 and a `dev` build of `sqlite,mysql,postgresql`.

| Suite | Passed | Failed | Skipped |
|---|---|---|---|
| `cargo test`, unit tests, 26 of them for the policy | 179 | 0 | 1 |
| `cargo test`, what callers can't compile | 1 | 0 | 0 |
| `cargo test`, startup fixtures of FND-05a | 23 | 0 | 0 |
| `cargo test`, bootstrap fixtures of DB-02 | 13 | 0 | 0 |
| Standalone baseline on SQLite | 72 | 0 | 4 |

The skipped tests are opt-in, need Linux or need another database. The baseline
ran on the first version of this change. Its server is that of `main`, and CI runs the baseline on every database.
