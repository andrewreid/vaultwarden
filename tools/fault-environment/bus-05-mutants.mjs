// One optimized, instrumented test executable; shipping builds cannot select these mutations.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
const binary=process.env.VW_BASELINE_TEST_BIN;
assert.ok(binary,'set VW_BASELINE_TEST_BIN');
const recovery='api::notifications::postgres::recovery::tests::';
const wire='api::notifications::postgres::wire::coverage_tests::';
const store='db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps';
const cases=[
    ...['capture-missing','before-commit','retain-pending','consume-twice','merge-missing-step'].map((m)=>[m,store]),
    ...['scalar-cover','stash-no-retry','stash-ignore','cancel-noop'].map((m)=>[m,recovery+'recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work']),
    ...['edge-ignore','wire-edge-detached','cover-rejected-queue'].map((m)=>[m,recovery+'only_connections_accepting_the_certified_frame_advance']),
    ['stale-target',recovery+'recovery_pending_target_coalesces_and_cooldown_survives_another_change'],
    ...['postpone-target','no-grace'].map((m)=>[m,recovery+'grace_and_coalescing_do_not_postpone_existing_work']),
    ['no-cap',recovery+'recovery_spreads_caps_coalesces_and_prunes_connections'],
    ['missing-clock',recovery+'recovery_missing_account_is_changed_even_with_a_future_baseline'],
    ['failed-read-empty',recovery+'failed_read_is_neither_an_empty_snapshot_nor_a_gap'],
    ['gap-blanket',recovery+'unchanged_listener_gap_never_refreshes_the_fleet'],
    ...['stash-unbounded','stash-drop-newest'].map((m)=>[m,recovery+'stash_overflow_falls_back_to_exactly_one_hint']),
    ['dispatch-stash-no-retry',recovery+'dispatch_retries_stashed_edges_newer_than_its_read_snapshot'],
    ...['coverage-never-sent','received-covered-ignored'].map((m)=>[m,recovery+'covered_steps_are_sent_and_apply_on_receivers_without_a_client_frame']),
    ['audience-no-split',wire+'large_audience_edges_stay_inside_their_ordinary_frames'],
    ['audience-fixed-chunks','api::notifications::postgres::wire::fallback_tests::a_large_payload_requires_smaller_audience_chunks_without_losing_edges'],
    ['malformed-ignore','api::notifications::postgres::tests::malformed_envelope_requests_comparison_but_own_echo_does_not'],
];
const results=[];
for(const [mutant,test] of cases){
    const args=['--exact',test,'--nocapture'];
    const baseline=spawnSync(binary,args,{encoding:'utf8',env:{...process.env,VW_BUS05_MUTANT:''},timeout:20_000});
    assert.equal(baseline.status,0,`baseline ${test}: ${baseline.stdout}\n${baseline.stderr}`);
    assert.match(baseline.stdout,/1 passed; 0 failed/,'exact test must exist');
    const changed=spawnSync(binary,args,{encoding:'utf8',env:{...process.env,VW_BUS05_MUTANT:mutant},timeout:20_000});
    const killed=changed.status!==0 && /1 failed/.test(changed.stdout);
    results.push({mutant,test,killed,status:changed.status,signal:changed.signal});
    process.stdout.write(`${killed?'KILLED':'SURVIVED'} ${mutant}: ${test}\n`);
}
if(process.argv.includes('--lab'))for(const [mutant,pattern]of [
    ['non-forcing','periodic revision comparison repairs'],
    ['coverage-error-response','response coverage excludes'],
    ['approval-unapproved','never announces unapproved'],
    ['approval-consumed','never announces unapproved'],
    ['writer-check-skipped','writer admission refuses'],
    ['no-restore-comparison','reset gap preserves'],
]){
    const changed=spawnSync(process.execPath,['--test',`--test-name-pattern=${pattern}`,'tools/fault-environment/bus-05.test.mjs'],{
        encoding:'utf8',env:{...process.env,VW_BUS05_MUTANT:mutant,VW_BUS05_REPETITIONS:'1'},timeout:180_000,
    });
    const killed=changed.status===1 && /AssertionError|Timed out waiting until the hub sends a message|assertion .*failed|an unregistered listener is unready/.test(changed.stdout+changed.stderr);
    const failure=(changed.stdout+changed.stderr).match(/AssertionError[^\n]*|Timed out waiting until the hub sends a message|assertion [^\n]*failed|an unregistered listener is unready/)?.[0];
    results.push({mutant,test:pattern,killed,status:changed.status,signal:changed.signal,failure});
    process.stdout.write(`${killed?'KILLED':'SURVIVED'} ${mutant}: ${pattern}\n`);
}
const output=process.argv.slice(2).find((argument)=>!argument.startsWith('--'));
if(output)writeFileSync(output,JSON.stringify(results,null,2)+'\n');
assert.ok(results.every(({killed})=>killed),'report survivors and strengthen their tests before claiming coverage');
