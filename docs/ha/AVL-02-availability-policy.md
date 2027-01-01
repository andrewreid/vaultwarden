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
| `Operation` | The 109 operations: 51 rows without branches and 58 branches of the other 23. Each has its ID, its class and the keys that it needs |
| `Class` | The kind of work, which determines the words in the columns N, I and R and on the loss of a key |
| `Evidence` | What the replica knows at this moment. `mode()` derives the mode from it |
| `PolicyAge` | Whether the age of a distributed policy still permits `C` |
| `Outcome` | The words of AVL-01, whether they admit the operation, and the status that AVL-01 proposes for them |
| `AvailabilityPolicy`, `Verified` | The interface, and the policy of AVL-01 |
| `Availability` | `Standalone`, the default, which has no policy, or `Policy` with one |

`evaluate(operation, steps, evidence)` is synchronous. It has no state, does no I/O and reads no clock, setting or global.

### Inputs

| Input | Meaning |
|---|---|
| `operation` | The row or branch. The caller selects a branch from trusted state, never from a lookup that failed |
| `steps` | What the operation can't succeed without, such as the proof with a one-time code. Empty for most |
| `standing` | `Fenced`, `Ungranted`, `Granted` or `Admitted`. The observer keeps `Fenced` until the explicit release |
| `verified` | The keys that hold. Unknown, expired, contradictory or wrongly scoped evidence is left out |
| `disabled` | Keys of features that the deployment doesn't use. They don't make the replica degraded, and don't count as verified |
| `missed_pull`, `lost_peer` | Make the replica degraded without taking a key |

No number that depends on C1 to C13 is in the code. Intervals, leases, copies and deadlines are behind the keys, and
`PolicyAge` takes the allowed age as a parameter.

### The decision, in order

1. **Mode.** The first that applies: isolated with a fence, or if a holder of a grant lacks `A` or `T`. Recovering
   if not admitted, or without `A`, `T`, `K` or `C`. Degraded if another key that isn't disabled is missing, except
   `V`, or after a missed pull or the loss of a peer. Else online. The loss of `Q` takes `W` with it.
2. **Isolated or recovering:** the word of that column.
3. **An established connection:** `degraded` if `Q`, `H`, `B` or `W` or a step is missing. It isn't closed.
4. **A missing requirement**, of the operation or a step: `temp_error`, `defer` or `skip`, by class.
5. **A new connection** without `B` or `W`: `degraded`.
6. Else the word of the column N.

## Standalone

`Availability::decide` returns `None` for a standalone server, which is no decision and not permission. It has no
policy that it could ask, and doesn't run the closure that would collect evidence. `standalone_consults_no_policy`
counts both, with every dependency lost: 0 for each of the 109 operations, and 109 when there is a policy.

`capabilities()` is `&[]`, as for all providers at REL-00. `PerOperation` promises enforcement, which doesn't exist yet.

## Comparison with AVL-01

The tests parse the document itself. A table or a header that they don't recognize fails on the number of rows.

| Of the document | Compared with |
|---|---|
| Keys and modes | `Key::ALL` in order, and `Mode` |
| 74 rows and 58 branches | IDs in order, the required keys including `Q or V`, and the outcome in N, D, I and R. Columns S and O are checked for their words, as they aren't decisions |
| "On loss" of each branch | The outcome when each required key is lost alone. Rows without branches take it from the kind of row, by rule 3 |
| 29 vectors | Condition and expected outcomes, word by word. Then each of the 216 outcomes is evaluated, for every situation that the condition describes |
| Totals | 74 rows, 23 with branches, 109 operations and 436 decisions |

**Prose isn't compared.** That includes the selectors of the branches, what makes a key true, and the numbered rules. A
change to these has to be carried over by hand.

## Tests

| Test | Covers |
|---|---|
| `each_key_fails_alone` | 109 operations by 20 keys, needed or not. The expectation is computed from the document |
| `rows_without_a_vector` | The 15 rows that no vector names, among them IMPORT, ROTATE, COMPOUND, REQUEST, VIEW and TEXT, with outcomes written out |
| `proof_with_a_code_needs_the_factor_state` | ACCOUNT, USERDEL, ADEL and ORG.local with a one-time code need `F`, with a password they don't. None needs mail |
| `a_step_adds_its_requirements` | Every pair of operations with each key lost |
| `bus_outage_permits_durable_writes` | `AVL01.case.bus`, `AVL01.case.combined`. Only the hubs and BUS notice the outage |
| `identity_provider_outage_preserves_native_use` | `AVL01.case.provider`. Exactly the seven operations that use the provider are refused |
| `missing_required_factor_blocks_the_login` | `AVL01.case.factor`, `AVL01.case.mail`, `AVL01.case.enrollment`, and every login that needs a factor with everything else failing as well |
| `no_outage_looks_like_a_rejection` | No evidence leads to 401 or 403. 400, which `invalid_grant` needs, is only for CONFIG, BACKUP and TEST, which are never offered |
| `only_new_access_and_notices_need_mail` | The complete list of operations that need `M`. The only one that replaces access is RECOVER, the exception of AVL-01 |
| `modes_are_mutually_exclusive` | The entry conditions of the four modes, written independently. Exactly one holds |
| `decisions_are_total_and_deterministic` | Every combination of standing and relevant keys. Admitted exactly if the replica serves and nothing is missing |

### Changes that the tests have to notice

Each was made on its own. Without a change all tests pass.

| Change | Failing tests, among others |
|---|---|
| A job that lacks a key is skipped, not deferred | `operations_match_the_document` |
| INVITE.cleanup doesn't need `AW` | `operations_match_the_document` |
| A new connection checks `B` and `W` before `Q` and `H` | `every_vector_has_its_outcomes` |
| EMERGENCY.reject needs `M` | `only_new_access_and_notices_need_mail` |
| EDIT needs `B` | `bus_outage_permits_durable_writes` |
| LOGIN.plain needs `P` | `identity_provider_outage_preserves_native_use` |
| SSO.factor doesn't need `F` | `missing_required_factor_blocks_the_login` |
| An isolated replica is recovering | `modes_are_mutually_exclusive` |
| Recovering is checked before isolated | `modes_are_mutually_exclusive` |
| ABYTES always needs `Q` | `every_vector_has_its_outcomes` |
| Steps are ignored | `proof_with_a_code_needs_the_factor_state` |
| `temp_error` is 401 | `no_outage_looks_like_a_rejection` |
| `W` holds without `Q` | `decisions_are_total_and_deterministic` |
| The policy is still valid at the cutoff | `every_vector_has_its_outcomes` |
| Standalone collects evidence | `standalone_consults_no_policy` |
| In the document: a requirement, the loss of a branch, a cell, a vector, a removed row, an added branch | `operations_match_the_document`, `each_key_fails_alone` or `vectors_match_the_document` |

## Where AVL-01 leaves room

No contradiction was found. These are readings, none of which changes an outcome in its tables.

| AVL-01 | Reading here |
|---|---|
| Rule 3 resolves requirements in D only, and N is `allow` | They are checked in N as well. Online means that nothing is missing, so this only matters if the caller names an operation of a disabled feature. It is then refused |
| "Disabled features stay disabled", without saying what their keys are | They are neither verified nor a reason for D |
| The absence of `V` "does not impair service" while `Q` holds | It alone leaves the replica online |
| I and R have the same outcome in every row | Kept. Only the mode tells them apart, so whoever acts on a decision has to look at it: only isolation waits for a release |
| ACCOUNT, USERDEL, ADEL and ORG.local don't list `F`, though some of their actions accept a one-time code. No vector has this | Rule 5 covers it, with PROOF.verify as a step. A caller that omits the step gets a decision that is too permissive |
| Rule 5 doesn't say which word a refused step leads to | That of the operation, not of the step |

## For the next packages

- **AVL-03** removes `#[cfg(test)]`, puts a scoped `allow(dead_code)` on what is still unused, and supplies `Evidence`. It
  has to latch `Fenced`, and to leave out what it can't verify.
- **CFG-05** constructs `Availability` from the selector. `Standalone` is its default.
- **AVL-04** enforces the decisions, at admission and again at use, and only then declares `PerOperation`. It passes the
  steps. A notice is never a step, as it would then block what it is about: evaluate NOTICE after the commit.
- **AVL-05** and **CFG-09** supply `PolicyAge`. All of its times have to be of one trusted clock that a restart doesn't reset.
- **Not decisions of this policy**, though AVL-01 asks for tests of them: that a wrong factor keeps its normal rejection and
  SSO-only restrictions survive (IAM-04), that a confirmed revocation closes a socket in any mode (IAM-05, AVL-04), that a
  stale scan can't approve a rejected recovery (JOB-05), and that a superseded worker can't resume (JOB-04).
- **CI** doesn't run the Rust tests for a change to `docs/` alone, as the paths in `.github/workflows/build.yml` don't include
  it. Such a change to AVL-01 shows up in the next build. Adding `docs/ha/AVL-01-operation-matrix.md` to both lists closes that.

## Acceptance criteria

| Criterion | Evidence |
|---|---|
| Existing standalone fixtures pass with default behavior | [Results](#results), with fixtures and snapshots unchanged |
| Table tests cover independently failing dependencies | `each_key_fails_alone`, `rows_without_a_vector`, `every_vector_has_its_outcomes` |
| A bus outage permits durable writes | `bus_outage_permits_durable_writes` |
| An unavailable IdP preserves permitted native use | `identity_provider_outage_preserves_native_use` |
| Missing required MFA blocks the affected login | `missing_required_factor_blocks_the_login` |

### Results

On macOS 27.3 (arm64) with Rust 1.100.1 and a `dev` build of `sqlite,mysql,postgresql`.

| Suite | Passed | Failed | Skipped |
|---|---|---|---|
| `cargo test`, unit tests, 18 of them for the policy | 123 | 0 | 0 |
| `cargo test`, startup fixtures of FND-05a | 23 | 0 | 0 |
| Standalone baseline on SQLite | 72 | 0 | 4 |

The skipped fixtures are opt-in, need Linux or need another database. CI also runs the baseline on the other databases.
