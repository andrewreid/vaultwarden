// REL-00 evidence probe. Run from the repository root; only disposable data is used.
// See REL-00-standalone-compatibility.md for inputs and normalization.
import assert from 'node:assert/strict';
import { spawn, execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { DatabaseSync } from 'node:sqlite';

const root = process.cwd();
const scratch = process.env.REL00_SCRATCH;
assert.ok(scratch, 'set REL00_SCRATCH to an empty disposable directory');
const binaries = { 'baseline-bin': process.env.REL00_BASELINE_BIN, 'head-bin': process.env.REL00_HEAD_BIN };
assert.ok(binaries['baseline-bin'] && binaries['head-bin'], 'set both REL00 binary paths');
const { createDatabase } = await import(`${root}/tools/standalone-baseline/container-runtime.mjs`);
const { databases, readSettings } = await import(`${root}/tools/standalone-baseline/database-service.mjs`);
const { Recorder, signUp, encrypted, until } = await import(`${root}/tools/standalone-baseline/lib.mjs`);
const backend = process.argv[2];
const result = { backend, started: new Date().toISOString(), environment: [], stages: [] };
const folders = [];
let db, url, child, port, server;
let logfile = '';
const sha = s => createHash('sha256').update(s).digest('hex');
async function stop() {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise(resolve => child.once('exit', resolve));
  child.kill('SIGTERM');
  const timer = setTimeout(() => child.kill('SIGKILL'), 10000);
  await exited; clearTimeout(timer);
}
async function launch(binary, folder) {
  await stop();
  logfile = '';
  const env = { DATA_FOLDER: folder, WEB_VAULT_ENABLED: 'false', ROCKET_ADDRESS: '127.0.0.1', ROCKET_PORT: String(port), ...(url && { DATABASE_URL: url }) };
  result.environment = Object.keys(env);
  child = spawn(binaries[binary], [], { cwd: folder, env, stdio: ['ignore', 'pipe', 'pipe'] });
  child.on('error', error => { logfile += error.message; });
  child.stdout.on('data', data => { logfile += data; });
  child.stderr.on('data', data => { logfile += data; });
  const started = performance.now();
  await until('minimal-environment startup', async () => {
    if (child.pid === undefined || child.exitCode !== null || child.signalCode !== null) throw new Error(`startup failed ${child.exitCode}`);
    return fetch(`http://127.0.0.1:${port}/alive`, { signal: AbortSignal.timeout(1000) }).then(r => r.ok, () => false);
  }, 60000);
  server = { url: `http://127.0.0.1:${port}`, dataFolder: folder };
  return Math.round(performance.now() - started);
}
async function query(statement, database) {
  const settings = readSettings(), spec = databases[backend];
  const user = settings[`${spec.prefix}_USER`], password = settings[`${spec.prefix}_PASSWORD`];
  const client = await db.sqlClient();
  const args = backend === 'postgresql'
    ? ['psql', `--username=${user}`, `--dbname=${database}`, '--quiet', '--no-align', '--tuples-only', '--set=ON_ERROR_STOP=1']
    : [backend, `--user=${user}`, `--password=${password}`, '--batch', '--skip-column-names', database];
  return await new Promise((resolve, reject) => {
    const p = execFile(client[0], [...client.slice(1), ...args], { maxBuffer: 8*1024*1024 }, (e, stdout) => e ? reject(e) : resolve(stdout.trim()));
    p.stdin.end(statement + ';\n');
  });
}
async function schema(folder) {
  let schema, versions;
  if (backend === 'sqlite') {
    const sqlite = new DatabaseSync(join(folder, 'db.sqlite3'));
    schema = JSON.stringify(sqlite.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name").all());
    versions = sqlite.prepare('SELECT version FROM __diesel_schema_migrations ORDER BY version').all().map(x => x.version);
    sqlite.close();
  } else {
    const database = new URL(url).pathname.slice(1);
    versions = (await query('SELECT version FROM __diesel_schema_migrations ORDER BY version', database)).split('\n');
    if (backend === 'postgresql') {
      const settings = readSettings();
      const client = await db.sqlClient();
      const { stdout } = await promisify(execFile)(client[0], [...client.slice(1), 'pg_dump', '--schema-only', '--no-owner', '--no-privileges', `--username=${settings.POSTGRES_USER}`, database], { maxBuffer: 8*1024*1024 });
      schema = stdout.split('\n').filter(l => !l.startsWith('--') && !l.startsWith('\\restrict') && !l.startsWith('\\unrestrict') && l.trim()).join('\n');
    } else {
      const tables = (await query('SHOW TABLES', database)).split('\n');
      schema = (await query(tables.map(t => `SHOW CREATE TABLE \`${t}\``).join(';\n'), database)).replace(/AUTO_INCREMENT=\d+ /g, '');
    }
  }
  return { schema, versions, hash: sha(schema) };
}
function folder() { const path = mkdtempSync(join(scratch, 'compat-data-')); folders.push(path); return path; }
try {
  const listener = createServer();
  await new Promise(resolve => listener.listen(0, '127.0.0.1', resolve));
  port = listener.address().port;
  await new Promise(resolve => listener.close(resolve));
  if (backend !== 'sqlite') {
    const spec = databases[backend], settings = readSettings();
    db = createDatabase('apple', `vw-rel00-${process.pid}-${backend}`, spec);
    await db.start();
    const name = settings[`${spec.prefix}_${backend === 'postgresql' ? 'DB' : 'DATABASE'}`];
    url = `${spec.scheme}://${encodeURIComponent(settings[`${spec.prefix}_USER`])}:${encodeURIComponent(settings[`${spec.prefix}_PASSWORD`])}@${await db.address()}/${encodeURIComponent(name)}`;
  }
  const baseFolder = folder();
  const ready = await launch('baseline-bin', baseFolder);
  const baseSchema = await schema(baseFolder);
  const baseFiles = readdirSync(baseFolder, { recursive: true }).sort();
  result.defaultFiles = baseFiles;
  const recorder = new Recorder(server);
  const owner = await signUp(recorder, 'upgrade');
  const item = await owner.ok('POST', '/api/ciphers', { type: 2, name: encrypted('upgrade fixture'), favorite: false, secureNote: {type: 0} });
  const before = await owner.ok('GET', `/api/ciphers/${item.id}`);
  result.stages.push({stage: 'baseline fresh', readyMs: ready, schemaHash: baseSchema.hash, migrations: baseSchema.versions.length, itemCreated: true});
  await stop();
  for (const [binary, stage] of [['head-bin','baseline to head'], ['baseline-bin','head back to baseline']]) {
    const ready = await launch(binary, baseFolder);
    const nextSchema = await schema(baseFolder);
    assert.equal(nextSchema.schema, baseSchema.schema, `${stage} schema`);
    assert.deepEqual(nextSchema.versions, baseSchema.versions, `${stage} migrations`);
    const after = await owner.ok('GET', `/api/ciphers/${item.id}`);
    assert.deepEqual(after, before, `${stage} exact item response`);
    assert.equal((await owner.refresh()).status, 200, `${stage} refresh`);
    const sync = await owner.ok('GET', '/api/sync');
    assert.ok(sync.ciphers.some(c => c.id === item.id), `${stage} sync`);
    result.stages.push({stage, readyMs: ready, schemaHash: nextSchema.hash, migrations: nextSchema.versions.length, exactItemResponse: true, refresh: true, sync: true});
    await stop();
  }
  if (db) {
    const original = new URL(url), fresh = `rel00_fresh_${process.pid}`;
    if (backend === 'postgresql') await query(`CREATE DATABASE ${fresh}`, original.pathname.slice(1));
    else {
      const settings = readSettings(), spec = databases[backend], prefix = await db.sqlClient();
      const sql = `CREATE DATABASE ${fresh}; GRANT ALL ON ${fresh}.* TO '${settings[`${spec.prefix}_USER`]}'@'%';`;
      await new Promise((resolve, reject) => {
        const p = execFile(prefix[0], [...prefix.slice(1), backend, '--user=root', `--password=${settings[`${spec.prefix}_ROOT_PASSWORD`]}`], e => e ? reject(e) : resolve());
        p.stdin.end(sql);
      });
    }
    original.pathname = '/' + fresh; url = original.href;
  }
  const freshFolder = folder();
  const headReady = await launch('head-bin', freshFolder);
  const headSchema = await schema(freshFolder);
  assert.deepEqual(readdirSync(freshFolder, { recursive: true }).sort(), baseFiles, 'fresh default files');
  assert.equal(headSchema.schema, baseSchema.schema, 'fresh schemas');
  assert.deepEqual(headSchema.versions, baseSchema.versions, 'fresh migrations');
  result.stages.push({stage:'head fresh', readyMs:headReady, schemaHash:headSchema.hash, migrations:headSchema.versions.length, sameAsBaseline:true});
  writeFileSync(join(scratch, `${backend}-schema.txt`), headSchema.schema + '\n');
  result.result = 'pass';
} catch (error) {
  result.result = 'fail';
  result.error = 'probe failed; inspect the private local log and rerun before making a support claim';
  writeFileSync(join(scratch, `${backend}-compat-private.log`), `${error.stack}\n${logfile}`);
} finally {
  await stop(); await db?.close();
  for (const path of folders) rmSync(path, { recursive:true, force:true });
  result.finished = new Date().toISOString();
  writeFileSync(join(scratch, `${backend}-compat.json`), JSON.stringify(result, null, 2) + '\n');
  console.log(JSON.stringify(result));
  process.exitCode = result.result === 'pass' ? 0 : 1;
}
