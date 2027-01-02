#!/usr/bin/env python3
"""Run only in an owned Linux namespace with CAP_NET_ADMIN, PostgreSQL 18 and the actual Linux test executable.
Both dedicated listeners have TCP keepalives disabled; application deadlines must recover them from packet DROP.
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
        self.ports = {}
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
            self.ports[upstream.getsockname()[1]] = client.getpeername()[1]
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
    def __init__(self, endpoint):
        url = f'postgresql://postgres:local@127.0.0.1:{endpoint.address}/vault?sslmode=disable&keepalives=0'
        env = {**os.environ, 'VW_BUS05_DATABASE_URL': url, 'ENV_FILE':'/dev/null', 'DATABASE_TIMEOUT':'2',
               'DATABASE_MAX_CONNS':'2', 'DATABASE_MIN_CONNS':'1', 'LOG_LEVEL':'info'}
        self.child = subprocess.Popen([BIN, '--exact', 'api::notifications::postgres::tests::postgres_bus_silent_driver', '--ignored', '--nocapture'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env)
        self.events = queue.Queue()
        self.rows = []
        threading.Thread(target=self.read, daemon=True).start()
        try:
            self.wait(lambda row: row.get('event') == 'ready', 30)
        except BaseException:
            self.child.kill()
            self.child.wait(timeout=5)
            raise

    def read(self):
        for line in self.child.stdout:
            row = None
            if line.startswith('BUS05 '):
                row = json.loads(line[6:])
            elif 'PostgreSQL notification subscription lost' in line:
                row = {'event':'lost'}
            elif 'PostgreSQL notification subscription restored' in line:
                row = {'event':'restored'}
            if row:
                row['monotonic'] = time.monotonic()
                self.events.put(row)

    def send(self, line):
        self.child.stdin.write(line + '\n')
        self.child.stdin.flush()

    def wait(self, predicate, timeout=12):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            for row in self.rows:
                if predicate(row): return row
            try: self.rows.append(self.events.get(timeout=.05))
            except queue.Empty: assert self.child.poll() is None, 'driver exited'
        raise AssertionError('driver deadline: ' + str(self.rows))

    def close(self):
        self.send('stop')
        try: self.child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait(timeout=5)


def run(repetition):
    folder = Path(tempfile.mkdtemp(prefix='bus05-silent-'))
    shutil.chown(folder, user='postgres', group='postgres')
    primary, standby = folder/'primary', folder/'standby'
    endpoint = driver = None
    rules = []
    try:
        pg(['initdb','-A','trust','--no-locale','-D',str(primary)])
        pg(['pg_ctl','-D',str(primary),'-l',str(folder/'primary.log'),'-o','-p 5432 -c shared_buffers=32MB','-w','start'])
        sql(5432, 'CREATE DATABASE vault', 'postgres')
        endpoint = Endpoint()
        driver = Driver(endpoint)
        pg(['pg_basebackup','--checkpoint=fast','-h','127.0.0.1','-p','5432','-U','postgres','-D',str(standby),'-R','-X','stream'])
        pg(['pg_ctl','-D',str(standby),'-l',str(folder/'standby.log'),'-o','-p 5433 -c shared_buffers=32MB','-w','start'])
        sql(5432, "ALTER SYSTEM SET synchronous_standby_names='*'")
        sql(5432, 'SELECT pg_reload_conf()')
        until('synchronous standby', lambda: sql(5432,"SELECT count(*) FROM pg_stat_replication WHERE sync_state='sync'") == '1')
        backend_ports = [int(value) for value in sql(5432,"SELECT client_port FROM pg_stat_activity WHERE application_name LIKE 'bus05-_-bus-listen'").splitlines()]
        assert len(backend_ports) == 2
        ports = [endpoint.ports[port] for port in backend_ports]
        fault = time.monotonic()
        fault_utc = datetime.now(timezone.utc).isoformat()
        for port in ports:
            for source, target in [(port, endpoint.address),(endpoint.address,port)]:
                args = ['-p','tcp','-s','127.0.0.1','--sport',str(source),'--dport',str(target),'-j','DROP']
                command(['iptables','-I','OUTPUT',*args])
                rules.append(args)
        # The FIN/RST from fencing cannot reach either old listener; all new tuples remain routable.
        pg(['pg_ctl','-D',str(primary),'-m','fast','-w','stop'])
        until('received WAL replayed',lambda: sql(5433,'SELECT pg_last_wal_replay_lsn()=pg_last_wal_receive_lsn()') == 't')
        pg(['pg_ctl','-D',str(standby),'-w','promote'])
        sql(5433,"ALTER SYSTEM SET synchronous_standby_names=''")
        sql(5433,'SELECT pg_reload_conf()')
        endpoint.port = 5433
        usable = time.monotonic()
        # A committed revision with no NOTIFY at all, standing for the lost interval.
        revision = sql(5433,"UPDATE users SET updated_at=GREATEST(updated_at+interval '1 millisecond', clock_timestamp() AT TIME ZONE 'UTC') WHERE email='bus05-silent@baseline.example' RETURNING updated_at")
        until('both subscribed on promoted writer',lambda: sql(5433,"SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'bus05-_-bus-listen'") == '2', 20)
        subscribed = time.monotonic()
        deadline = time.monotonic() + 30
        state = None
        while time.monotonic() < deadline:
            driver.send('check')
            observed = time.monotonic()
            state = driver.wait(lambda row: row.get('event') == 'state' and row['monotonic'] >= observed)
            if all(state['ready']) and all(value >= 1 for value in state['delivered']): break
            time.sleep(.05)
        assert state and all(value >= 1 for value in state['delivered']), 'both clients need a recovery hint'
        recovered_revision = sql(5433,"SELECT updated_at FROM users WHERE email='bus05-silent@baseline.example'")
        assert recovered_revision == revision, 'authoritative retrieval after the hints holds the fixed committed revision'
        driver.wait(lambda row: row.get('event') == 'restored')
        losses = [row for row in driver.rows if row.get('event') == 'lost']
        assert len(losses) == 2
        detected = max(row['monotonic'] for row in losses) - fault
        assert detected < 9, f'silent detection {detected}s exceeds the 7s mechanism plus 2s scheduling allowance'
        assert subscribed - usable < 30
        elapsed = time.monotonic() - usable
        assert elapsed < 60
        result = {'repetition':repetition,'faultUtc':fault_utc,'droppedListenerTuples':len(ports),
            'dropDirections':2,'keepalives':False,'lostEvents':len(losses),'detectedMs':detected*1000,
            'subscribedMs':(subscribed-usable)*1000,'recoveryHintMs':elapsed*1000,'committedRevision':revision,
            'delivered':state['delivered'],'recoveredRevision':recovered_revision,'postgresql':sql(5433,'SHOW server_version')}
        return result
    finally:
        for args in reversed(rules): command(['iptables','-D','OUTPUT',*args])
        if driver: driver.close()
        if endpoint: endpoint.close()
        for path in [primary,standby]:
            try: pg(['pg_ctl','-D',str(path),'-m','immediate','-w','stop'])
            except subprocess.CalledProcessError: pass
        shutil.rmtree(folder)

results = []
for repetition in range(1, int(os.environ.get('VW_BUS05_REPETITIONS', '5'))+1):
    results.append(run(repetition))
    print(json.dumps(results[-1]),flush=True)
    Path(OUTPUT).write_text(json.dumps({'utc':datetime.now(timezone.utc).isoformat(),'kernel':os.uname().release,
        'binarySha256':hashlib.sha256(Path(BIN).read_bytes()).hexdigest(),
        'visibleCpus':os.cpu_count(),'memoryTotalKiB':int(re.search(r'MemTotal:\s+(\d+)',Path('/proc/meminfo').read_text()).group(1)),
        'results':results},indent=2)+'\n')
