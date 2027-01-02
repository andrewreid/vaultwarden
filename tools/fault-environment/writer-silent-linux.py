#!/usr/bin/env python3
"""Own Linux namespace, PostgreSQL 18 binaries on PATH, CAP_NET_ADMIN, production PG test executable.
Run sequentially: python3 writer-silent-linux.py <test-binary> <results.json>.
No application mutation is performed; this fixture exercises the real deployment pool and transport.
"""
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone

BIN, OUTPUT = sys.argv[1:]


def command(args, **kwargs):
    return subprocess.check_output(args, text=True, stderr=subprocess.DEVNULL, timeout=kwargs.pop('timeout', 20), **kwargs).strip()


def pg(args):
    return command(['su', 'postgres', '-c', shlex.join(args)])


def sql(port, query, db='vault'):
    return command(['psql', '-qXAt', '-h', '127.0.0.1', '-p', str(port), '-U', 'postgres', '-d', db,
                    '-v', 'ON_ERROR_STOP=1', '-c', query])


def until(label, probe, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(.025)
    raise AssertionError(label)


class Endpoint:
    def __init__(self):
        self.port = 5432
        self.sockets = []
        self.server = socket.socket()
        self.server.bind(('127.0.0.1', 0))
        self.server.listen(64)
        self.address = self.server.getsockname()[1]
        self.closed = False
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while not self.closed:
            try:
                client, _ = self.server.accept()
                upstream = socket.create_connection(('127.0.0.1', self.port))
                for peer in [client, upstream]:
                    peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                if not self.closed:
                    client.close()
                continue
            self.sockets.extend([client, upstream])
            for source, target in [(client, upstream), (upstream, client)]:
                threading.Thread(target=self.copy, args=(source, target), daemon=True).start()

    @staticmethod
    def copy(source, target):
        try:
            while data := source.recv(65536):
                target.sendall(data)
        except OSError:
            pass
        finally:
            for peer in [source, target]:
                try:
                    peer.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                peer.close()

    def close(self):
        self.closed = True
        self.server.close()
        for peer in self.sockets:
            peer.close()


class Driver:
    def __init__(self, endpoint, negative):
        url = f'postgresql://postgres:local@127.0.0.1:{endpoint.address}/vault?sslmode=disable&application_name=db07-silent'
        if negative:
            url += '&tcp_user_timeout=0&keepalives=0'
        env = {**os.environ, 'VW_DB07_DATABASE_URL': url, 'ENV_FILE': '/dev/null', 'DATABASE_TIMEOUT': '30',
               'DATABASE_MIN_CONNS': '10', 'DATABASE_MAX_CONNS': '10'}
        self.child = subprocess.Popen([BIN, '--exact', 'db::writer::tests::writer_checkout_driver', '--ignored', '--nocapture'],
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env)
        self.events = queue.Queue()
        self.rows = []
        threading.Thread(target=self.read, daemon=True).start()
        self.wait(lambda r: r['event'] == 'ready')

    def read(self):
        for line in self.child.stdout:
            if line.startswith('DB07 {'):
                row = json.loads(line[5:])
                if hasattr(self, 'fault_at'):
                    row['observedMs'] = (time.monotonic() - self.fault_at) * 1000
                self.events.put(row)

    def send(self, command_text):
        self.child.stdin.write(command_text + '\n')
        self.child.stdin.flush()

    def wait(self, predicate, timeout=12):
        deadline = time.monotonic() + timeout
        while True:
            for row in self.rows:
                if predicate(row):
                    return row
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AssertionError('driver event timed out')
            try:
                self.rows.append(self.events.get(timeout=min(remaining, .1)))
            except queue.Empty:
                assert self.child.poll() is None, 'driver exited before its result'

    def close(self):
        # A negative-control query is intentionally still blocked. End this owned test process explicitly.
        self.child.kill()
        self.child.wait(timeout=5)


def run(repetition, negative):
    folder = Path(tempfile.mkdtemp(prefix='db07-silent-'))
    shutil.chown(folder, user='postgres', group='postgres')
    primary, standby = folder / 'primary', folder / 'standby'
    endpoint = driver = None
    rules = []
    try:
        pg(['initdb', '-A', 'trust', '--no-locale', '-D', str(primary)])
        pg(['pg_ctl', '-D', str(primary), '-l', str(folder / 'primary.log'), '-o', '-p 5432 -c shared_buffers=32MB', '-w', 'start'])
        sql(5432, 'CREATE DATABASE vault', 'postgres')
        server_version = sql(5432, 'SHOW server_version')
        sql(5432, "COMMENT ON DATABASE vault IS 'vaultwarden deployment db07-lab'")
        pg(['pg_basebackup', '--checkpoint=fast', '-h', '127.0.0.1', '-p', '5432', '-U', 'postgres', '-D', str(standby), '-R', '-X', 'stream'])
        pg(['pg_ctl', '-D', str(standby), '-l', str(folder / 'standby.log'), '-o', '-p 5433 -c shared_buffers=32MB', '-w', 'start'])
        sql(5432, "ALTER SYSTEM SET synchronous_standby_names='*'")
        sql(5432, 'SELECT pg_reload_conf()')
        until('synchronous standby', lambda: sql(5432, "SELECT count(*) FROM pg_stat_replication WHERE sync_state='sync'") == '1')
        endpoint = Endpoint()
        driver = Driver(endpoint, negative)
        driver.send('query')
        until('query in flight', lambda: sql(5432, "SELECT count(*) FROM pg_stat_activity WHERE application_name='db07-silent' AND wait_event='PgSleep'") == '1')
        lines = command(['ss', '-tnp', 'state', 'established']).splitlines()
        ports = [line.split()[2].rsplit(':', 1)[1] for line in lines
                 if f'pid={driver.child.pid},' in line and f'127.0.0.1:{endpoint.address}' in line]
        assert len(ports) == 10, f'expected ten old sockets, got {len(ports)}'
        started = time.monotonic()
        driver.fault_at = started
        fault_utc = datetime.now(timezone.utc).isoformat()
        for port in ports:
            assert re.fullmatch(r'\d+', port)
            for source, target in [(port, str(endpoint.address)), (str(endpoint.address), port)]:
                args = ['-p', 'tcp', '-s', '127.0.0.1', '--sport', source, '--dport', target, '-j', 'DROP']
                command(['iptables', '-I', 'OUTPUT', *args])
                rules.append(args)
        pg(['pg_ctl', '-D', str(primary), '-m', 'fast', '-w', 'stop'])
        until('received WAL replayed', lambda: sql(5433, 'SELECT pg_last_wal_replay_lsn()=pg_last_wal_receive_lsn()') == 't')
        pg(['pg_ctl', '-D', str(standby), '-w', 'promote'])
        sql(5433, "ALTER SYSTEM SET synchronous_standby_names=''")
        sql(5433, 'SELECT pg_reload_conf()')
        endpoint.port = 5433
        promoted = time.monotonic()
        for i in range(10):
            driver.send(f'get silent{i}')
        original = [driver.wait(lambda r, i=i: r.get('id') == f'silent{i}') for i in range(10)]
        if negative:
            assert all(r['status'] == 503 for r in original)
            failures = len(original)
            for i in range(12):
                driver.send(f'get negative{i}')
                assert driver.wait(lambda r, i=i: r.get('id') == f'negative{i}')['status'] == 503
                failures += 1
            driver.send('state')
            assert driver.wait(lambda r: r['event'] == 'state')['permits'] == 0
            assert not any(r['event'] == 'query-lost' for r in driver.rows)
            return {'negative': True, 'postgresql': server_version, 'faultUtc': fault_utc, 'responses': driver.rows, 'observedStuckMs': (time.monotonic() - started) * 1000,
                    'outages': failures, 'releasedCapacity': 0, 'inFlightStillBlocked': True}
        first = None
        for i in range(4):
            driver.send(f'hold first{i}')
            if driver.wait(lambda r, i=i: r.get('id') == f'first{i}')['status'] == 200:
                first = min(r['observedMs'] for r in driver.rows if r.get('status') == 200)
                break
        assert first and first < 12000, f'first success {first}'
        for i in range(9):
            driver.send(f'hold full{i}')
            assert driver.wait(lambda r, i=i: r.get('id') == f'full{i}')['status'] == 200
        full = (time.monotonic() - started) * 1000
        lost = driver.wait(lambda r: r['event'] == 'query-lost')
        driver.send('state')
        assert driver.wait(lambda r: r['event'] == 'state')['permits'] == 0
        assert full < 12000 and lost['ms'] < 12000
        return {'repetition': repetition, 'negative': False, 'postgresql': server_version, 'faultUtc': fault_utc, 'responses': driver.rows, 'firstSuccessMs': first,
                'fullCapacityMs': full, 'capacity': 10, 'inFlightLostMs': lost['ms'],
                'promotionMs': (promoted - started) * 1000, 'oldStreams': 10}
    finally:
        for args in reversed(rules):
            command(['iptables', '-D', 'OUTPUT', *args])
        if driver:
            driver.close()
        if endpoint:
            endpoint.close()
        for path in [primary, standby]:
            try:
                pg(['pg_ctl', '-D', str(path), '-m', 'immediate', '-w', 'stop'])
            except subprocess.CalledProcessError:
                pass
        shutil.rmtree(folder)


results = []
for repetition in range(1, 5):
    result = run(repetition, repetition == 4)
    results.append(result)
    print(json.dumps(result), flush=True)
    Path(OUTPUT).write_text(json.dumps({'utc': datetime.now(timezone.utc).isoformat(), 'kernel': os.uname().release,
                                      'binarySha256': hashlib.sha256(Path(BIN).read_bytes()).hexdigest(),
                                      'visibleCpus': os.cpu_count(), 'memoryTotalKiB': int(re.search(r'MemTotal:\s+(\d+)', Path('/proc/meminfo').read_text()).group(1)), 'results': results}, indent=2) + '\n')
