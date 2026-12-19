#!/usr/bin/env python3
"""使用真实格式的 UCI JSON 验证 rpcd 接口及 SQLite 只读访问."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unittest

BINARY = str(Path(sys.argv.pop(1)).resolve())
TEMPORARY_ROOT = Path(__file__).resolve().parents[2] / '.local/tmp'


class RpcFixture(unittest.TestCase):
    def setUp(self):
        TEMPORARY_ROOT.mkdir(parents=True, exist_ok=True)
        self.directory = tempfile.TemporaryDirectory(prefix='traffic-rpc-', dir=TEMPORARY_ROOT)
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.database = self.root / 'traffic.db'
        self.runtime = self.root / 'runtime.json'
        self.config = self.root / 'traffic-stats'
        self.actions = self.root / 'actions'
        self.config_reads = self.root / 'config-reads'
        self.service = self.root / 'service'
        self.service.write_text('#!/bin/sh\nprintf "%s\\n" "$1" >> "' + str(self.actions) + '"\n')
        self.service.chmod(0o700)
        ubus = self.root / 'ubus'
        ubus.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, pathlib, sys\n'
            'assert sys.argv[1:4] == ["call", "uci", "get"]\n'
            'name = json.loads(sys.argv[4])["config"]\n'
            'root = pathlib.Path(os.environ["TS_RPC_CONFIG_DIR"])\n'
            'with (root / "config-reads").open("a") as log: log.write(name + "\\n")\n'
            'with (root / "parents").open("a") as log: log.write(str(os.getppid()) + "\\n")\n'
            'print((root / name).read_text())\n')
        ubus.chmod(0o700)
        self.env = dict(os.environ, PATH=str(self.root) + ':' + os.environ['PATH'],
                        TS_RPC_CONFIG_DIR=str(self.root))
        self.write_config()
        (self.root / 'system').write_text(json.dumps({'values': {
            'main': {'.type': 'system', 'timezone': 'KST-9'}}}))

    def write_config(self, enabled=False):
        self.config.write_text(json.dumps({'values': {'main': {
            '.type': 'traffic_stats', 'enabled': str(int(enabled)),
            'lan_device': 'lan-test', 'wan_device': 'wan-test',
            'database': str(self.database), 'interval': '5',
            'commit_interval': '60', 'retention_days': '90'}}}))

    def invoke(self, verb, method=None, request=None, raw=None):
        command = [BINARY, '--runtime-file', str(self.runtime),
                   '--service-script', str(self.service), verb]
        if method:
            command.append(method)
        result = subprocess.run(command, env=self.env,
                                input=raw if raw is not None else json.dumps(request or {}),
                                text=True, capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(len(result.stdout.encode()), 256 * 1024)
        return json.loads(result.stdout)

    def call(self, method, request=None, **kwargs):
        return self.invoke('call', method, request, **kwargs)

    def create_history(self):
        with sqlite3.connect(self.database) as db:
            db.executescript("""
                PRAGMA application_id=1414747219;
                PRAGMA user_version=1;
                CREATE TABLE devices(id TEXT PRIMARY KEY, mac TEXT, hostname TEXT, last_seen_ms INTEGER);
                CREATE TABLE usage_hourly(counter TEXT, hour_start INTEGER, day TEXT, timezone TEXT,
                                          bytes INTEGER, packets INTEGER, flags INTEGER);
                CREATE TABLE usage_daily(counter TEXT, day TEXT, timezone TEXT,
                                         bytes INTEGER, packets INTEGER, flags INTEGER);
                CREATE TABLE events(id INTEGER PRIMARY KEY, wall_ms INTEGER, kind TEXT,
                                    counter TEXT, detail TEXT);
                CREATE TABLE metadata(key TEXT PRIMARY KEY, value INTEGER);
                INSERT INTO metadata VALUES('last_commit_ms', 1793836800000);
                INSERT INTO devices VALUES('020000000002','02:00:00:00:00:02','<b>device</b>',1793836800000);
                INSERT INTO usage_hourly VALUES('total_up',1793836800,'2026-11-05','KST-9',12345,100,16);
                INSERT INTO usage_daily VALUES('total_up','2026-11-05','KST-9',12345,100,16);
                INSERT INTO events VALUES(1,1793836800000,'generation_changed','total_up','test gap');
            """)


class RpcTests(RpcFixture):
    def test_list_exposes_only_narrow_methods(self):
        self.assertEqual(set(self.invoke('list')), {'status', 'history', 'service', 'containers', 'name_save', 'name_list'})
        self.assertFalse(self.config_reads.exists())

    def test_config_uses_two_native_typed_uci_reads(self):
        self.assertTrue(self.call('status')['ok'])
        self.assertEqual(self.config_reads.read_text().splitlines(), ['traffic-stats', 'system'])
        data = json.loads(self.config.read_text())
        data['values']['main']['interval'] = ['5']
        self.config.write_text(json.dumps(data))
        self.assertEqual(self.call('status')['error'], 'invalid_configuration')

    def test_invalid_configuration_never_becomes_defaults(self):
        self.config.write_text('not JSON')
        self.assertEqual(self.call('status')['error'], 'invalid_configuration')
        self.write_config()
        for value in (None, True, 'nan', '-1', '1\n', '9' * 32):
            data = json.loads(self.config.read_text())
            data['values']['main']['interval'] = value
            self.config.write_text(json.dumps(data))
            self.assertEqual(self.call('status')['error'], 'invalid_configuration')
        self.write_config()
        (self.root / 'system').write_text(json.dumps({'values': {
            'main': {'.type': 'system', 'timezone': ['KST-9']}}}))
        self.assertEqual(self.call('status')['error'], 'invalid_configuration')

    def test_missing_runtime_is_available_as_state_without_fabricated_counts(self):
        reply = self.call('status')
        self.assertTrue(reply['ok'])
        data = reply['data']
        self.assertFalse(data['available'])
        self.assertFalse(data['running'])
        self.assertTrue(data['stale'])
        self.assertEqual(data['reason'], 'runtime_missing')
        self.assertNotIn('total_up', data)
        self.assertEqual(data['configuration']['database'], str(self.database))
        self.assertEqual(data['interfaces']['lan'][0]['name'], 'lan-test')
        self.assertFalse(data['interfaces']['lan'][0]['present'])
        self.assertEqual(data['timezone'], 'KST-9')
        self.assertFalse(self.database.exists())
        self.assertFalse(self.runtime.exists())

    def test_live_runtime_keeps_uint64_strings_and_reports_saved_devices(self):
        self.create_history()
        self.runtime.write_text(json.dumps({
            'pid': os.getpid(), 'running': True, 'interval': 5,
            'sample_mono_ms': int(time.clock_gettime(time.CLOCK_BOOTTIME) * 1000),
            'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
            'total_up': {'bytes': '18446744073709551615', 'packets': '100'},
        }))
        data = self.call('status')['data']
        self.assertTrue(data['available'])
        self.assertTrue(data['running'])
        self.assertFalse(data['stale'])
        self.assertEqual(data['total_up']['bytes'], '18446744073709551615')
        self.assertEqual(data['known_devices'][0]['hostname'], '<b>device</b>')
        self.assertFalse(data['known_devices_truncated'])

    def test_json_name_rpc_crud_conflict_and_malformed_file(self):
        snapshot = self.call('name_list')['data']
        request = {'action':'save', 'section':'', 'name':'我的笔记本',
                   'mac':'02:00:00:00:00:02', 'revision':snapshot['revision']}
        self.assertTrue(self.call('name_save', request)['ok'])
        self.assertEqual(self.call('name_save', request)['error'], 'name_conflict')
        snapshot = self.call('name_list')['data']
        self.assertEqual(snapshot['rules'][0]['name'], request['name'])
        self.assertTrue(self.call('name_save', {'action':'delete','section':'0','revision':snapshot['revision']})['ok'])
        self.assertEqual(json.loads((self.root / 'devices.json').read_text()), [])
        (self.root / 'devices.json').write_text('[broken')
        self.assertEqual(self.call('name_list')['error'], 'name_read_failed')
        self.assertEqual(self.call('name_save', request)['error'], 'name_save_failed')
        self.assertEqual((self.root / 'devices.json').read_text(), '[broken')

    def test_legacy_rules_label_mac_history_until_migration(self):
        self.create_history()
        (self.root / 'devices.json').write_text(json.dumps([
            {'mac':'02:00:00:00:00:02', 'name':'我的 笔记本'},
            {'name':'没有匹配条件'}]))
        response = self.call('status')['data']
        self.assertEqual(response['known_devices'][0]['custom_name'], '我的 笔记本')
        self.assertEqual(response['known_devices'][0]['name_rule'], '0')
        self.assertEqual(response['known_devices'][0]['hostname'], '<b>device</b>')
        self.assertEqual(response['invalid_name_rules'], ['1'])
        self.assertNotIn('name_rules', response['configuration'])
        self.assertEqual(self.call('history', {'from':'2026-11-05','to':'2026-11-05'})['data']['rows'][0]['bytes'], '12345')

    def test_bad_runtime_still_returns_configuration(self):
        self.runtime.write_text('not json')
        reply = self.call('status')
        self.assertTrue(reply['ok'])
        self.assertFalse(reply['data']['available'])
        self.assertEqual(reply['data']['reason'], 'runtime_unreadable')
        self.assertIn('configuration', reply['data'])

    def test_history_absence_does_not_create_database(self):
        reply = self.call('history', {'from': '2026-11-01', 'to': '2026-11-05'})
        self.assertFalse(reply['ok'])
        self.assertEqual(reply['error'], 'not_initialized')
        self.assertFalse(self.database.exists())

    def test_history_formats_saved_timezone_and_preserves_quality(self):
        self.create_history()
        for resolution in ('day', 'month'):
            with self.subTest(resolution=resolution):
                reply = self.call('history', {
                    'from': '2026-11-01', 'to': '2026-11-05',
                    'resolution': resolution, 'counter': 'total_up', 'limit': 100,
                })
                self.assertTrue(reply['ok'], reply)
                data = reply['data']
                self.assertFalse(data['pending_included'])
                self.assertEqual(data['rows'][0]['bytes'], '12345')
                self.assertEqual(data['rows'][0]['flags'], 16)
                self.assertEqual(data['events_scope'], 'latest')
                self.assertEqual(data['events'][0]['kind'], 'generation_changed')

    def test_request_types_dates_ranges_paths_and_actions_are_restricted(self):
        cases = [
            ('status', {'path': '/etc/shadow'}, 'invalid_request'),
            ('history', {'from': '2026-02-29', 'to': '2026-03-01'}, 'invalid_request'),
            ('history', {'from': '2026-11-05', 'to': '2026-11-01'}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'limit': '10'}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'limit': 1001}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'limit': None}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'resolution': None}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'counter': None}, 'invalid_request'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'counter': "x';DROP TABLE devices"}, 'invalid_request'),
            ('history', {'from': '2026-01-01', 'to': '2026-02-01', 'resolution': '30min'}, 'range_too_large'),
            ('history', {'from': '2020-01-01', 'to': '2026-11-01'}, 'range_too_large'),
            ('history', {'from': '2026-11-01', 'to': '2026-11-02', 'database': '/etc/passwd'}, 'invalid_request'),
            ('history', {'from': '2026-11-01\0extra', 'to': '2026-11-02'}, 'invalid_request'),
            ('service', {'action': 'restart;echo bad'}, 'invalid_request'),
            ('service', {'action': True}, 'invalid_request'),
            ('service', {'action': 'restart', 'command': 'reboot'}, 'invalid_request'),
        ]
        for method, request, code in cases:
            with self.subTest(method=method, request=request):
                self.assertEqual(self.call(method, request)['error'], code)
        self.assertFalse(self.actions.exists())
        for raw in ('[]', '{} {}', '{}\0garbage', '{', '{"value":"' + 'x' * 65536 + '"}'):
            self.assertEqual(self.call('status', raw=raw)['error'], 'invalid_request')

    def test_service_control_executes_only_literal_actions(self):
        self.assertEqual(self.call('service', {'action': 'start'})['error'], 'service_disabled')
        self.assertFalse(self.actions.exists())
        self.write_config(enabled=True)
        reply = self.call('service', {'action': 'restart'})
        self.assertTrue(reply['ok'], reply)
        self.assertEqual(self.actions.read_text(), 'restart\n')
        self.config.write_text("config traffic_stats 'main'\n option interval 'invalid'\n")
        self.assertTrue(self.call('service', {'action': 'stop'})['ok'])
        self.assertEqual(self.actions.read_text(), 'restart\nstop\n')

    def test_unrelated_database_is_not_modified(self):
        self.database.write_bytes(b'not a database')
        before = self.database.read_bytes()
        reply = self.call('history', {'from': '2026-11-01', 'to': '2026-11-05'})
        self.assertEqual(reply['error'], 'history_unavailable')
        self.assertEqual(self.database.read_bytes(), before)

    def test_rows_and_known_devices_are_explicitly_truncated(self):
        self.create_history()
        with sqlite3.connect(self.database) as db:
            db.execute("INSERT INTO usage_daily VALUES('total_down','2026-11-05','KST-9',10,1,0)")
            db.executemany('INSERT INTO devices VALUES(?,?,?,?)', (
                (f'{number:012x}', '02:00:00:00:00:01', 'test', 1793836800001)
                for number in range(1000)))
        reply = self.call('history', {'from': '2026-11-05', 'to': '2026-11-05', 'limit': 1})
        self.assertTrue(reply['ok'])
        self.assertEqual(len(reply['data']['rows']), 1)
        self.assertTrue(reply['data']['truncated'])
        data = self.call('status')['data']
        self.assertEqual(len(data['known_devices']), 1000)
        self.assertTrue(data['known_devices_truncated'])

    def test_response_limit_returns_complete_json_error(self):
        self.runtime.write_text(json.dumps({
            'pid': os.getpid(), 'running': True, 'interval': 5,
            'sample_mono_ms': int(time.clock_gettime(time.CLOCK_BOOTTIME) * 1000),
            'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
            'oversized': 'x' * (240 * 1024),
        }))
        reply = self.call('status')
        self.assertEqual(reply['error'], 'response_too_large')


class QueryFixture(RpcFixture):
    def setUp(self):
        super().setUp()
        self.endpoint = self.root / 'run/q'
        self.log = self.root / 'calls'
        self.launcher = self.root / 'rpc'
        self.env['TZ'] = 'UTC0'
        self.env['PYTHONDONTWRITEBYTECODE'] = '1'
        # 用独立副本模拟升级, 避免触及正在测试的其他进程和系统运行目录.
        shutil.copytree(Path(BINARY).parent / 'traffic_stats', self.root / 'traffic_stats')
        self.launcher.write_text(
            '#!/usr/bin/env python3\n'
            'import os, sys\n'
            'from pathlib import Path\n'
            'from traffic_stats import query, rpc\n'
            'root = Path(os.environ["TS_RPC_CONFIG_DIR"])\n'
            'rpc.proxy.DOCKER = (str(root / "missing-docker"),)\n'
            'query.SOCKET_PATH = root / "run/q"\n'
            'query.IDLE_SECONDS = float(os.environ.get("IDLE_SECONDS", "10"))\n'
            'query.REQUEST_SECONDS = 1\n'
            'with (root / "calls").open("a") as log: log.write(" ".join(sys.argv[1:]) + "\\n")\n'
            'sys.exit(rpc.main(["--runtime-file", str(root / "runtime.json"),\n'
            '                   "--service-script", str(root / "service"), *sys.argv[1:]]))\n')
        self.launcher.chmod(0o700)
        self.addCleanup(self.stop_worker)

    def peer(self):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(3)
            client.connect(str(self.endpoint))
            info = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('3i'))
            return struct.unpack('3i', info)[0]

    def wait_for_exit(self):
        deadline = time.monotonic() + 3
        while self.endpoint.exists() and time.monotonic() < deadline:
            time.sleep(.02)
        self.assertFalse(self.endpoint.exists())

    def stop_worker(self):
        try:
            pid = self.peer()
            if pid > 1 and pid != os.getpid():
                os.kill(pid, signal.SIGTERM)
                self.wait_for_exit()
        except (FileNotFoundError, ConnectionRefusedError, ProcessLookupError):
            pass

    def start(self):
        return subprocess.run([self.launcher, 'start-query'], capture_output=True,
                              timeout=5, env=self.env)

    def exchange(self, payload):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(4)
            client.connect(str(self.endpoint))
            client.sendall(payload)
            client.shutdown(socket.SHUT_WR)
            with client.makefile('rb') as stream:
                return stream.read(256 * 1024)

    def query(self, method, request=None):
        body = json.dumps(request or {}).encode()
        return json.loads(self.exchange(method.encode() + b'\n' + body))


class QueryTests(QueryFixture):
    def test_reuse_reads_current_storage_rules_and_snapshot(self):
        self.env.pop('TZ')
        ubus = self.root / 'ubus'
        ubus.write_text(ubus.read_text() + 'assert "TZ" not in os.environ\n')
        self.create_history()
        self.start().check_returncode()
        pid = self.peer()
        history = {'from': '2026-11-05', 'to': '2026-11-05'}
        self.assertEqual(self.query('history', history), self.call('history', history))
        self.assertEqual(self.query('status'), self.call('status'))
        (self.root / 'devices.json').write_text(json.dumps([
            {'mac': '02:00:00:00:00:02', 'name': '笔记本'}]))
        self.runtime.write_text(json.dumps({
            'pid': 0, 'running': False, 'interval': 5, 'sample_mono_ms': 1, 'boot_id': '',
            'total_up': {'bytes': '18446744073709551615'}}))
        data = self.query('status')['data']
        self.assertEqual(data['known_devices'][0]['custom_name'], '笔记本')
        self.assertEqual(data['total_up']['bytes'], '18446744073709551615')
        self.config.write_text('invalid')
        self.assertEqual(self.query('status')['error'], 'invalid_configuration')
        directory = self.root / 'new'
        directory.mkdir()
        self.config.write_text(json.dumps({'values': {'main': {'storage_dir': str(directory)}}}))
        self.assertEqual(self.query('status')['data']['known_devices'], [])
        self.assertEqual(self.query('history', history)['error'], 'not_initialized')
        self.assertEqual(list(directory.iterdir()), [])
        self.assertEqual(self.peer(), pid)

    def test_timeline_timezone_and_month_changes(self):
        self.create_history()
        ubus = self.root / 'ubus'
        ubus.write_text(ubus.read_text() + 'assert os.environ["TZ"] == "UTC0"\n')
        self.start().check_returncode()
        day = {'from': '2026-11-05', 'to': '2026-11-05', 'resolution': '30min'}
        self.assertEqual(self.query('history', day), self.call('history', day))
        (self.root / 'system').write_text(json.dumps({'values': {
            'sys': {'.type': 'system', 'timezone': 'PST8PDT,M3.2.0,M11.1.0'}}}))
        self.assertEqual(self.query('status'), self.call('status'))
        self.assertEqual(self.query('history', day)['data']['slots'][0]['offset'], '-0800')
        with sqlite3.connect(self.database) as db:
            db.execute("INSERT INTO usage_daily VALUES('total_up','2026-12-01','UTC0',7,1,0)")
        span = {'from': '2026-11-01', 'to': '2026-12-31', 'resolution': 'month'}
        rows = self.query('history', span)['data']['rows']
        self.assertEqual([(row['month'], row['bytes']) for row in rows],
                         [('2026-11', '12345'), ('2026-12', '7')])

    def test_renaming_uuid_rule_needs_no_worker_restart(self):
        self.start().check_returncode()
        pid = self.peer()
        rule = {'action': 'save', 'ip': '192.0.2.8', 'name': '原名',
                'revision': self.call('name_list')['data']['revision']}
        self.assertTrue(self.call('name_save', rule)['ok'])
        saved = self.call('name_list')['data']
        # 模拟采集器已把规则 UUID 写入快照. 后续只修改名称, 不刷新快照.
        device = {'id': saved['rules'][0]['id'], 'addresses': [rule['ip']], 'label': rule['name']}
        self.runtime.write_text(json.dumps({
            'pid': 0, 'running': False, 'interval': 5, 'sample_mono_ms': 1, 'boot_id': '',
            'devices': [device]}))
        self.assertEqual(self.query('status')['data']['devices'][0]['custom_name'], '原名')
        rule.update(name='新名称', section='0', revision=saved['revision'])
        self.assertTrue(self.call('name_save', rule)['ok'])
        self.assertEqual(self.query('status')['data']['devices'][0]['custom_name'], '新名称')
        self.assertEqual(self.peer(), pid)

    def test_private_socket_rejects_writes_and_bounds_messages(self):
        self.start().check_returncode()
        self.assertEqual(stat.S_IMODE(self.endpoint.parent.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(self.endpoint.stat().st_mode), 0o600)
        for raw in (b'service\n{"action":"stop"}', b'name_save\n{}', b'containers\n{}', b'statusX\n{}'):
            try:
                self.assertEqual(self.exchange(raw), b'')
            except ConnectionResetError:
                pass
        self.assertFalse(self.actions.exists())
        self.assertFalse(self.config_reads.exists())
        for raw in (b'[]', b'{} {}', b'{}\0', b' ' * 65535 + b'{}', b'{"database":"/"}'):
            self.assertEqual(json.loads(self.exchange(b'status\n' + raw))['error'], 'invalid_request')
        self.runtime.write_text(json.dumps({
            'pid': 0, 'running': False, 'interval': 5, 'sample_mono_ms': 1, 'boot_id': '',
            'oversized': 'x' * (240 * 1024)}))
        self.assertEqual(self.query('status')['error'], 'response_too_large')

    def test_single_owner_stale_socket_and_idle_cleanup(self):
        self.env['IDLE_SECONDS'] = '1'
        self.endpoint.parent.mkdir(mode=0o700)
        with socket.socket(socket.AF_UNIX) as stale:
            stale.bind(str(self.endpoint))
        self.start().check_returncode()
        pid = self.peer()
        self.assertNotEqual(self.start().returncode, 0)
        self.assertTrue(self.query('status')['ok'])
        self.assertEqual(self.peer(), pid)
        self.assertEqual((self.root / 'parents').read_text().splitlines(), [str(pid)] * 2)
        self.wait_for_exit()

    def test_insecure_directory_and_existing_file_are_preserved(self):
        self.endpoint.parent.mkdir(mode=0o755)
        self.endpoint.parent.chmod(0o755)
        self.assertNotEqual(self.start().returncode, 0)
        self.endpoint.parent.chmod(0o700)
        self.endpoint.write_text('unrelated')
        self.assertNotEqual(self.start().returncode, 0)
        self.assertEqual(self.endpoint.read_text(), 'unrelated')
        self.endpoint.unlink()
        self.endpoint.parent.rmdir()
        self.endpoint.parent.symlink_to(self.root)
        self.assertNotEqual(self.start().returncode, 0)
        self.assertFalse((self.root / 'q').exists())

    def test_stalled_request_exits_and_can_restart(self):
        self.start().check_returncode()
        with socket.socket(socket.AF_UNIX) as client:
            client.connect(str(self.endpoint))
            client.sendall(b'status\n{')
            self.wait_for_exit()
        self.start().check_returncode()
        self.assertTrue(self.query('status')['ok'])

    def test_query_timeout_reaps_stalled_ubus(self):
        (self.root / 'ubus').write_text(
            '#!/bin/sh\necho $$ > "$TS_RPC_CONFIG_DIR/ubus-pid"\nexec sleep 20\n')
        self.start().check_returncode()
        self.assertEqual(self.exchange(b'status\n{}'), b'')
        self.wait_for_exit()
        pid = int((self.root / 'ubus-pid').read_text())
        self.assertFalse(Path(f'/proc/{pid}').exists())


@unittest.skipUnless(shutil.which('ucode'), '需要 ucode 和 socket 模块')
class ForwarderTests(QueryFixture):
    def setUp(self):
        super().setUp()
        self.entry = self.root / 'traffic-stats.uc'
        source = Path(BINARY).with_name('traffic-stats.uc').read_text()
        self.entry.write_text(source.replace('/usr/lib/traffic-stats/traffic-stats-rpc', './rpc')
                              .replace('/var/run/traffic-stats-rpc/query.sock', './run/q'))

    def forward(self, method=None, request=None, raw=None):
        args = ['call', method] if method else ['list']
        result = subprocess.run(['ucode', str(self.entry), *args], cwd=self.root, env=self.env,
                                input=raw if raw is not None else json.dumps(request or {}),
                                text=True, capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_mixed_cold_start_and_large_warm_response(self):
        self.create_history()
        history = {'from': '2026-11-05', 'to': '2026-11-05', 'resolution': '30min'}
        calls = [('status', {}), ('history', history)] * 4
        expected = [self.call(*args) for args in calls[:2]] * 4
        with ThreadPoolExecutor(max_workers=8) as pool:
            replies = list(pool.map(lambda args: self.forward(*args), calls))
        self.assertEqual(replies, expected)
        self.runtime.write_text(json.dumps({
            'pid': 0, 'running': False, 'interval': 5, 'sample_mono_ms': 1, 'boot_id': '',
            'large': 'a' * 235000}))
        self.assertEqual(self.forward('status'), self.call('status'))
        self.assertEqual(self.forward('history', {'limit': None})['error'], 'invalid_request')
        self.assertEqual(self.log.read_text().splitlines(), ['start-query'])

    def test_other_methods_keep_original_entry_once(self):
        self.assertEqual(self.forward(), self.invoke('list'))
        self.assertEqual(self.forward('containers')['error'], 'docker_unavailable')
        self.assertTrue(self.forward('service', {'action': 'stop'})['ok'])
        self.assertEqual(self.actions.read_text().splitlines(), ['stop'])
        revision = self.forward('name_list')['data']['revision']
        self.assertTrue(self.forward('name_save', {'action': 'save', 'name': '名称',
                                                 'ip': '192.0.2.1', 'revision': revision})['ok'])
        self.assertEqual(self.log.read_text().splitlines(),
                         ['list', 'call containers', 'call service', 'call name_list', 'call name_save'])
        self.assertFalse(self.endpoint.exists())

    def test_busy_start_lock_and_failed_start_use_direct_query(self):
        expected = self.call('status')
        source = self.entry.read_text()
        self.entry.write_text(source.replace('START_MS = 2000', 'START_MS = 150'))
        with self.launcher.open('rb') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertEqual(self.forward('status'), expected)
            self.assertEqual(self.log.read_text().splitlines(), ['call status'])
        self.entry.write_text(source)
        self.endpoint.parent.mkdir()
        self.endpoint.parent.chmod(0o755)
        self.assertEqual(self.forward('status'), expected)
        self.assertEqual(self.log.read_text().splitlines(),
                         ['call status', 'start-query', 'call status'])
        self.assertFalse(self.endpoint.exists())

    def test_upgrade_and_missing_socket_module_fall_back(self):
        expected = self.call('status')
        self.assertEqual(self.forward('status'), expected)
        (self.root / 'traffic_stats/rpc.py').touch()
        self.assertEqual(self.forward('status'), expected)
        self.wait_for_exit()
        self.assertEqual(self.forward('status'), expected)
        self.entry.write_text(self.entry.read_text().replace("require('socket')", "require('absent')"))
        self.assertEqual(self.forward('status', {'ubus_rpc_session': 'a "quoted" value'}), expected)
        self.assertEqual(self.forward('status', raw=' ' * 65535 + '{}')['error'], 'invalid_request')
        self.assertEqual(self.log.read_text().splitlines(),
                         ['start-query', 'call status', 'start-query', 'call status', 'call status'])

    def test_incomplete_invalid_and_slow_replies_fall_back_once(self):
        self.entry.write_text(self.entry.read_text().replace('QUERY_MS = 3500', 'QUERY_MS = 100'))
        self.endpoint.parent.mkdir(mode=0o700)
        self.create_history()
        request = {'from': '2026-11-05', 'to': '2026-11-05', 'limit': 1,
                   'ubus_rpc_session': 'session "value"'}
        expected = self.call('history', request)
        with socket.socket(socket.AF_UNIX) as listener, ThreadPoolExecutor(1) as pool:
            listener.bind(str(self.endpoint))
            listener.listen(1)
            listener.settimeout(3)
            for response in (b'{"ok":true,', b'broken\n', b'{"ok":true}\n', None):
                with self.subTest(response=response):
                    result = pool.submit(self.forward, 'history', request)
                    client, _ = listener.accept()
                    with client, client.makefile('rb') as stream:
                        client.settimeout(3)
                        self.assertEqual(stream.readline(), b'history\n')
                        self.assertEqual(json.load(stream), request)
                        if response is None:
                            # 保持连接直到调用返回, 验证请求无需等待对端关闭.
                            self.assertEqual(result.result(timeout=2), expected)
                        else:
                            client.sendall(response)
                    self.assertEqual(result.result(timeout=2), expected)
        self.assertEqual(self.log.read_text().splitlines(), ['call history'] * 4)

    def test_raw_request_limits_and_application_errors(self):
        self.assertTrue(self.forward('status', raw=' ' * 65534 + '{}')['ok'])
        for raw in ('', '[]', '{}\0extra', '{} {}', '{"extra":true}'):
            self.assertEqual(self.forward('status', raw=raw)['error'], 'invalid_request')
        self.assertEqual(self.forward('history', {'from': '2026-11-01', 'to': '2026-11-02'})['error'],
                         'not_initialized')
        self.assertEqual(self.log.read_text().splitlines(), ['start-query'])
        self.assertEqual(self.forward('status', raw=' ' * 65535 + '{}')['error'], 'invalid_request')
        self.assertEqual(self.log.read_text().splitlines(), ['start-query', 'call status'])


if __name__ == '__main__':
    unittest.main()
