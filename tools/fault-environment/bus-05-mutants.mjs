// Sequential source mutants of BUS-05. Restore exact bytes and the original test executable even on failure.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';
const exec = promisify(execFile);
const file = 'src/api/notifications/postgres/recovery.rs';
const source = readFileSync(file, 'utf8');
const tests = 'api::notifications::postgres::recovery::tests::';
const compare = tests + 'recovery_compares_committed_revisions_and_marks_only_queued_frames';
const cap = tests + 'recovery_spreads_caps_coalesces_and_prunes_connections';
const deleted = tests + 'recovery_refreshes_deleted_accounts_and_drops_stalled_sockets';
const mutants = [
    ['period-200s', 'PERIOD: Duration = Duration::from_secs(20)', 'PERIOD: Duration = Duration::from_secs(200)', tests + 'recovery_delays_leave_room_for_sync'],
    ['period-without-jitter', 'PERIOD_JITTER_MS: u64 = 5_000', 'PERIOD_JITTER_MS: u64 = 0', tests + 'recovery_delays_leave_room_for_sync'],
    ['gap-without-jitter', 'GAP_JITTER_MS: u64 = 1_000', 'GAP_JITTER_MS: u64 = 0', compare],
    ['unchanged-always-refreshes', 'if gap || current > state.observed {', 'if gap || current >= state.observed {', compare],
    ['changed-revision-ignored', 'if gap || current > state.observed {', 'if gap {', compare],
    ['millisecond-change-ignored', 'if gap || current > state.observed {', 'if gap || current > state.observed + chrono::TimeDelta::milliseconds(1) {', compare],
    ['gap-ignored', 'if gap || current > state.observed {', 'if current > state.observed && !gap {', cap],
    ['read-marks-delivered', 'if gap || current > state.observed {', 'if gap || current > state.observed { state.observed = current;', compare],
    ['failed-queue-marks-delivered', 'if local.refresh_connection(&state.user, id, revision) {', 'if local.refresh_connection(&state.user, id, revision) || true {', compare],
    ['pending-not-cleared', 'state.pending = None;', 'state.pending = Some((now, revision));', cap],
    ['cap-removed', '.take(BATCH)', '.take(BATCH * 100)', cap],
    ['drain-too-slow', '.take(BATCH)', '.take(BATCH / 20)', cap],
    ['connection-skipped', 'for (_, id) in due.into_iter().take(BATCH)', 'for (_, id) in due.into_iter().skip(1).take(BATCH)', cap],
    ['closed-state-retained', 'self.connections.retain(|id, _| live.contains(id));', 'self.connections.retain(|id, _| live.contains(id) || !live.contains(id));', cap],
    ['users-not-deduplicated', '.collect::<HashSet<_>>()', '.collect::<Vec<_>>()', cap],
    ['deleted-account-ignored', 'unwrap_or_else(|| chrono::Utc::now().naive_utc())', 'unwrap_or(state.observed)', deleted],
    ['connect-baseline-fabricated', 'observed: revision,', 'observed: revision + chrono::TimeDelta::seconds(1),', compare],
    ['unqueried-connection-is-deleted', 'if !queried.contains(&state.user) {', 'if !queried.contains(&state.user) && queried.contains(&state.user) {', tests + 'recovery_preserves_connection_baselines_across_concurrent_reads'],
    ['failed-connections-starve', 'self.connections.remove(&id);', 'self.connections.retain(|_, _| true);', tests + 'recovery_failed_connections_cannot_starve_healthy_clients'],
    ['revision-mark-not-advanced', 'state.observed = state.observed.max(revision);', 'state.observed = state.observed.min(revision);', compare],
];
const env = { ...process.env, CARGO_PROFILE_DEV_DEBUG: '0', CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? '4' };
const reportPath = resolve(process.env.VW_BUS05_MUTANTS ?? join(tmpdir(), 'bus05-mutants.json'));
async function build() {
    const { stdout } = await exec('cargo', ['test', '--locked', '--features', 'postgresql', '--bin', 'vaultwarden', '--no-run', '--message-format=json'], { env, timeout: 600_000, maxBuffer: 8_000_000 });
    return stdout.split('\n').filter(Boolean).map((s) => JSON.parse(s)).find((v) => v.reason === 'compiler-artifact' && v.target.name === 'vaultwarden' && v.profile.test).executable;
}
const run = (bin, name) => exec(bin, ['--exact', name], { env, timeout: 20_000, maxBuffer: 1_000_000 });
const report = { utc: new Date().toISOString(), node: process.version, platform: process.platform, sourceSha256: createHash('sha256').update(source).digest('hex'), results: [] };
try {
    let bin = await build();
    report.baselineBinarySha256 = createHash('sha256').update(readFileSync(bin)).digest('hex');
    for (const name of new Set(mutants.map((m) => m[3]))) await run(bin, name);
    for (const [name, before, after, killingTest] of mutants) {
        assert.ok(source.includes(before), name);
        writeFileSync(file, source.replace(before, after));
        let result;
        try { bin = await build(); }
        catch { result = 'invalid-build'; }
        if (!result) {
            try { await run(bin, killingTest); result = 'survived'; }
            catch (error) { result = error.killed ? 'unverified-timeout' : 'killed'; }
        }
        report.results.push({ name, result, killingTest });
        writeFileSync(reportPath, JSON.stringify(report, null, 2) + '\n');
        console.log(JSON.stringify(report.results.at(-1)));
        writeFileSync(file, source);
    }
} finally {
    writeFileSync(file, source);
    await build();
}
