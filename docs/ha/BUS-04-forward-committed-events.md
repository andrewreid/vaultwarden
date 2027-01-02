# BUS-04 · Forward committed events across replicas

[Notification behavior](BUS-01-notification-behavior.md) · [Producer and local delivery contract](BUS-02-notification-bus.md) · [PostgreSQL transport](BUS-03-postgres-notify.md) · [Revisions with data](DB-04-revisions-with-data.md)

A change made on one replica reaches the websocket clients of every replica. BUS-03 built the transport. This package
makes sure that what goes into it was committed, qualifies the whole path with real clients on two replicas, and counts
what the transport loses.

- Every notification is announced after its commit. Six routes announced one before their write or although it failed.
- The publisher counts and logs each hint that it could not confirm.
- A push about a cipher no longer keeps its write waiting for the relay.
- A member with overlapping grants gets one notification per change instead of two.
- Two-replica scenarios cover both hubs, organization recipients, actor filtering, duplicates, rollback and a failed
  transport.

No setting selects the PostgreSQL bus yet. That is CFG-05's, see [hand-offs](#hand-offs).

## What goes over the bus

One `NOTIFY` per event on the channel `vaultwarden_bus`, with the version 1 envelope of
[BUS-03](BUS-03-postgres-notify.md#version-1-on-the-wire): version, event UUID, origin process UUID and one typed event.
An event about a vault has:

| Field | Why |
|---|---|
| Recipient user UUIDs | Resolved by the origin, see below |
| Update type | The number that the client already gets |
| UUID of the acting device, or null | Becomes `ContextId` in the frame |
| Identifiers of the item, its owner, organization and collections, and a revision date | The content of the frame |

An answered login request has the UUIDs of its user and of the request. The envelope has nothing beyond what the
websocket frame already tells the client, except for the recipients, the event and the origin. There are no names,
addresses, vault contents, keys, tokens, access codes or push identifiers in it.

The limit is strictly less than 8,000 bytes, below PostgreSQL's own limit for a payload. An event that doesn't fit, such
as one with more than about 190 recipients, is replaced by a request to refresh, which makes every client of the other
replicas sync. The clients of the origin still get the exact frame.

## Who decides about the recipients

The origin does, once, and sends the list. DB-04 resolves the audience of a shared cipher inside the transaction that
writes it, so the recipients are exactly the users whose revision that transaction advanced.

Resolving them on the receiving side would repeat the query on every replica, at a later moment, against a membership
that may have changed since. A member who was removed by the very change would not be told about it. With the list of the
origin, the races are:

| Race | Effect |
|---|---|
| A member is removed after the change and before delivery | They learn that an item with some identifier changed, as on a single node. Reading it is checked against their current access. |
| A member is added after the change | They miss this hint and get the one of the operation that added them, which makes them sync. |

Access to an item can come from the member's own grants and from groups. Both lists are merged without duplicates, so
each recipient is named once. This is the only audience that is put together from several lists: folders, Sends, logins
and updates of a whole account have a single recipient. The set of users whose revision advances is the same as before.

## Actor filtering

The server sends the frame to all connections of a recipient, including those of the acting device. A client ignores an
update whose `ContextId` is its own identifier. BUS-01 recorded this as the existing contract. It holds across replicas
because the acting device travels with the event, and the frame on the other replica is the same byte for byte.

Some updates have no `ContextId` on a single node either: Sends, updates of a whole account, and logouts that are meant
for every session. A device identifier that is not a UUID can't be represented in the envelope. Its updates arrive on the
other replicas as a request to sync.

## Echo, duplicates and push

- The listener of a replica ignores events with its own origin UUID. The origin delivers to its own clients directly,
  without waiting for PostgreSQL.
- A receiver only writes to its sockets. It doesn't publish and doesn't push.
- Mobile push is submitted by the origin, once per event. Push devices belong to accounts and not to replicas, so the
  relay reaches them all with that one submission.
- A `NOTIFY` whose answer is lost may have been delivered. It is never sent again. The publisher asks for a refresh
  instead.

## Delivery guarantee

**At most once, without replay.** A hint is published after the commit and outside of the transaction. It gets lost when
its origin stops between the commit and the `NOTIFY`, when the queue of 64 hints is full, when PostgreSQL doesn't answer
within two seconds, or while the listener of a replica is disconnected.

The data never depends on a hint. Each change advances the revision of its recipients in its own transaction, and a
client that asks for the revision or syncs gets the change from whichever replica it asks. When a replica can tell that
hints were lost, it usually makes the clients sync: the publisher with one coalesced refresh, and the listener when it
reconnects.

Some losses are not made up for. BUS-05 owns recovery from them:

- **The origin stops, or its request is cancelled, between the commit and the publication.** The other replicas get
  neither the event nor a refresh, and nobody knows. Their clients catch up with the next hint or regular sync. After a
  cancelled request, the clients of the origin don't get the event either.
- **The answer to a login request is lost in a gap.** A refresh goes to the authenticated sockets only. The device that
  waits on the anonymous hub of another replica is not told that the request was approved. It has to ask for the
  response itself.
- **The publisher has stopped.** Later hints are counted and logged, and the clients of the origin still get them, but
  no refresh follows and nothing starts the publisher again. The other replicas get nothing from this one until it is
  restarted.

Publishing in the transaction itself would close that window, because PostgreSQL delivers such a notification exactly if
the transaction commits. It would also make a failed `NOTIFY` abort the write, which the acceptance criteria rule out,
and `NOTIFY` takes a database-wide lock during the commit.

### Pushes in the background

Pushes about ciphers now use what all other pushes already did: one task per submission, which the request starts and
doesn't wait for. That mechanism has no bound or order, and this package adds none:

- Two pushes about one item can overlap and reach the relay in either order.
- The tasks are not joined at shutdown, so a submission that is under way then can be lost.
- While the relay doesn't answer, there is no limit on the number of waiting tasks. Each ends by itself, since both of
  its requests, for the token and for the push, have a timeout of ten seconds.

A push only makes the device sync, so the order of two of them and the loss of one don't affect the data.

### Failures of the transport

The request hands its hint over with a call that never waits. It has no result that could reach the response. The
publisher counts a hint as not confirmed when there was no room in the queue, when its `NOTIFY` failed or timed out, or
when the publisher has stopped. The first two are reported together with the refresh that makes up for them, at most once
a second. After the publisher stopped, each hint logs a line of its own.

```
PostgreSQL notification hints not confirmed: 26, 26 since startup; broadcast refresh
```

The count is an upper bound of what was lost, because a `NOTIFY` that timed out may have committed.

## Producers

All routes that announce something were read for what they announce before the commit. These were changed:

| Route | Before | Now |
|---|---|---|
| Change the password, the email address or the security stamp | Logged the sessions out although the save failed | Returns the error |
| Disable an account as administrator | The same | Returns the error |
| Deauthorize an account as administrator | Logged out before the stamp was changed | Saves first. The logout comes before the devices are deleted, since the push depends on them. |
| Confirm a member | Announced although the save failed | Returns the error. If only the member's own collection can't be created, the confirmation is stored and still announced. |
| Remove a member | Notification and event before the delete | Both after it, with the revision that the delete committed |
| All cipher updates | Waited for the push relay after the commit | The push runs in the background, like all others |

The other routes already return before they announce anything when their write fails.

## Evidence

| Criterion | Evidence |
|---|---|
| Clients on A and B, both hubs | `writes on A` and `writes on B give both replicas the frames of a single node`. The complete BUS-01 sequence runs on one replica, with sockets for every recipient on both. All frames are compared with the recorded frames of a single node: every type of update, the authenticated and the anonymous hub. |
| Organization recipients | The same sequence has an owner, a member with access to the collection and one without. The last one gets nothing about the cipher on either replica. |
| Actor filtering | `only the acting device ignores its update, whichever replica it is connected to` |
| No echo loop | `one NOTIFY per event, from its origin only, with nothing but identifiers and dates`. An independent session listens on the channel: six writes on both replicas make six events with six identifiers and two origins. |
| No duplicate delivery | `writes on A` and `writes on B reach a member with overlapping grants once per connection`: members with access through the organization, a collection, a group, and two of these at once, while another device makes the changes. Also on one node with all databases. And `each hint comes once, in order, and finds its change already readable on the other replica`, and the quiet windows of the other scenarios |
| No duplicate push | `an event is pushed once, by the replica that made the change` (Linux) |
| No event on rollback | `a refused write is announced on neither replica`. A trigger makes the database refuse the write of each changed route. Neither replica announces anything, and the same request without the trigger is announced once. It also runs on one node with all databases. BUS-03's rollback drill covers a cipher whose session is terminated before the commit. |
| A failed publication doesn't fail a saved edit | `a stalled transport with a full queue fails no write, is counted, and ends in one refresh`. 90 writes during a stalled `NOTIFY` all succeed within 1.5 seconds each, the clients on A get all 90 hints, those on B are told to sync, and the logged count equals what B did not get. With room in the queue, `a hint that fails is replaced by a refresh, and not sent again`. |
| A slow relay doesn't either | `a push relay that doesn't answer holds up neither the write nor its hints` (Linux) |

The ledger of FND-04 reconciles all acknowledged writes of the scenarios with the database at the end.

### Reproduce

```sh
cargo test --locked --features sqlite,postgresql --bin vaultwarden --no-run   # prints the path of the test binary
VW_BASELINE_TEST_BIN=/absolute/path/to/the/test/binary node --test tools/fault-environment/bus-04.test.mjs
tools/standalone-baseline/run.sh <sqlite|mariadb|mysql|postgresql> --test-name-pattern=BUS-04
```

The push scenarios need Linux, where a process can be given its own trusted certificates. CI runs them in the fault
environment job.

| Run | Result |
|---|---|
| `bus-04.test.mjs` on Linux (Docker Compose) | 19 passed, none skipped, before the two scenarios with overlapping grants were added. CI runs all 21. |
| `bus-04.test.mjs` on macOS (Apple `container`) | 19 passed, the two push scenarios skipped |
| `bus-03.test.mjs` on Linux | 11 passed |
| `tools/fault-environment/run.sh` on Linux: `scenarios`, `auth-state`, `shared-storage` | 13, 10 and 19 passed, 6 of the last skipped |
| Complete standalone baseline: SQLite, PostgreSQL, MariaDB, MySQL | 114, 251, 116 and 116 passed, none failed. No recorded expectation changed. MariaDB and MySQL ran in full before the test of overlapping grants was added, and ran all BUS tests again with it. |
| `cargo test` with each of the five feature sets of CI, `cargo clippy` with all features | Passed, no warnings |

`scenarios` with object storage was left to CI.

Two checks outside of the new suites changed. `consistency.test.mjs` expected the false announcements of a failed
password change and a failed removal as the current state, and now expects that there are none. The FND-04 drill that
stops a replica after its commit held it at the push relay, which a cipher write no longer waits for. It now holds the
replica with a table lock, which also works without push.

DB-06 changes the final state of failed confirmation provisioning as well as its notification expectation:

| Operation | Earlier final state | Current final state and reason |
|---|---|---|
| Confirm an accepted member when My Items provisioning fails | The member could remain confirmed despite the error | The member remains accepted with its previous key, no collection and no confirmation hint. Confirmation and its required collection now commit together. Mail, when enabled, remains outside the transaction. |

### Mutants

Each mutant is the product with one change. All 31 were killed on the original BUS-04 source, and its unchanged
product passed in the same builds. DB-06 supersedes the partial-confirmation behavior behind number 7, as noted below.

| # | Mutant | Killed by |
|---|---|---|
| 1–4 | Password change, security stamp, email change, disabling: announce the failed save, as before | `password change`, `security stamp`, `email change`, `administrative disable` |
| 5 | Deauthorization announced before its writes | `administrative deauth` |
| 6 | Confirmation announced although its save failed | `member confirmation` |
| 7 | Suppress a stored confirmation's hint after provisioning fails (historical BUS-04 behavior, superseded by DB-06) | Replaced by `a refused My Items provisioning rolls confirmation back and announces nothing`: now requires accepted state and no hint. The original mutant result predates DB-06 atomic confirmation. |
| 8 | Removal announced before the delete | `member removal` |
| 9 | Removal announced with the revision from before the delete | `member removal` |
| 10 | Removal logged as an event before the delete | `member removal` |
| 11 | The listener delivers events of its own origin | `postgres_bus_suppresses_own_listener_echo`, two-replica suite |
| 12 | A receiver publishes what it got | `writes on A …` |
| 13 | A receiver also pushes | `an event is pushed once, …` (Linux) |
| 14 | The acting device is dropped on the wire | Two wire unit tests, `only the acting device …`, `writes on A …`, `writes on B …` |
| 15 | Only the first recipient is sent | `oversized_recipient_and_collection_lists_get_a_small_refresh`, `writes on A …`, `writes on B …` |
| 16 | An answered login request is sent as a refresh | Four unit tests, `writes on A …`, `writes on B …` |
| 17 | Revision dates are cut to milliseconds | `encoded_event_schema_contains_only_identifiers_and_fixed_metadata`, `writes on A …`, `a refused write …` |
| 18 | The collections of a cipher are dropped | Two wire unit tests, `writes on A …`, `writes on B …` |
| 19 | The reason of a logout is dropped | `encoded_event_schema_…`, `writes on A …`, `writes on B …` |
| 20 | The hint is sent twice | Two unit tests, most two-replica scenarios |
| 21 | The request waits for room in the queue | The overflow unit test never ends, `a stalled transport …` |
| 22 | No local delivery when the queue is full | `a stalled transport …` |
| 23 | Hints without room in the queue are not counted | `postgres_bus_overflow_coalesces_without_waiting_for_capacity`, `a stalled transport …` |
| 24 | A failed `NOTIFY` is not counted | `a stalled transport …` |
| 25 | A failed hint is sent again | `a hint that fails is replaced by a refresh, …` |
| 26 | No refresh after a failed hint | `a hint that fails is replaced by a refresh, …` |
| 27 | The write waits for the push relay | `a push relay that doesn't answer …` (Linux) |
| 28 | Overlapping grants are not merged | `BUS-04 tells a member with overlapping grants once`, `writes on A …` and `writes on B reach a member with overlapping grants …` |
| 29 | Members with access only through a group are left out | `BUS-04 tells a member with overlapping grants once` |
| 30 | Members with both kinds of access are left out | `BUS-04 tells a member with overlapping grants once` |
| 31 | Hints after the publisher stopped are not counted | `postgres_bus_counts_hints_after_it_stopped` |

Mutants 25 and 26 survived at first: with a full queue, a hint that is sent again finds no room, and the overflow asks
for the refresh anyway. The scenario with a single failed hint was added for them.

## Compatibility

The PostgreSQL bus is out of reach of every released configuration. The recorded baselines and the content of
the frames of a standalone server are unchanged, with these differences in behavior:

| Difference | Reason |
|---|---|
| With groups enabled, a member who has access to an item in two ways gets one frame per change instead of two | The audience named them twice, and every connection got the frame twice. This is an intentional fix: each connection gets each event once. The same users are told, and the same revisions advance. |
| A failed password, email or stamp change, deauthorization, disabling or confirmation no longer logs out or notifies the clients, and removing a member that fails is neither announced nor logged as an event | Nothing changed, and with a shared bus every replica would repeat the false hint |
| When such a save fails, the steps after it no longer run, in particular deleting the devices of the account | They belong to the change that failed |
| Deauthorizing an account announces the committed revision instead of the previous one | The logout now follows the save |
| Removing a member takes one more read of the user, and its event is logged a moment later | The notification has the revision of the removal |
| The answer to a cipher write doesn't wait for the push relay | A relay that didn't answer could hold an acknowledged change for up to 20 seconds. All other pushes already ran in the background. |

## Known limits

- The confirmation of a member still logs its event and sends its mail before it is saved. Events and mail of compound
  operations are DB-06's.
- An operation on several items that fails part way has committed some of them without a hint. DB-06 owns their
  transactions.
- Completing the upload of a Send's file announces the Send although the update of its revision failed. The file is
  stored. FIL-03 owns that route.
- The losses under [delivery guarantee](#delivery-guarantee). A change whose new revision can't be read back sends no
  hint either.
- Pushes [in the background](#pushes-in-the-background) have no order and no bound.
- Hints that are still queued when a replica shuts down get up to one second. Those that don't make it are not counted.
- The count is only logged. OBS-02 exports it.

## Hand-offs

- **CFG-05** The only way to run a server with the PostgreSQL bus is the ignored unit test
  `api::notifications::postgres::tests::postgres_bus_lab_replica`. It starts the bus from the database URL of its
  environment, stores it in `LAB_BUS` and starts the server. `publish_websocket` in `src/api/notifications.rs` looks
  there first, in code that exists only in test builds. No setting, environment variable or feature of a normal build
  leads to it. CFG-05 replaces both with the selected bus. The scenarios start their replicas in
  `tools/fault-environment/bus-lab.mjs`, which is then the one place to change. `ENABLE_WEBSOCKET` has to be the same on
  all replicas, because a replica without websockets publishes no hints.
- **BUS-05** Recovery from the three losses listed under [delivery guarantee](#delivery-guarantee), and jitter for the
  refresh.
- **OBS-02** Export the count of hints that were not confirmed.
- **DB-06** The events and mails listed under known limits.
