#!/usr/bin/env python3
"""在合成快照和临时数据库上验证 Rust 与旧版的双向兼容."""
from contextlib import closing
import copy
import io
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reference'))
from traffic_stats import discovery, nft, runtime, sample, store

BINARY = str(Path(sys.argv.pop(1)).resolve())
GENERATION = '12345678-1234-1234-1234-123456789abc'
BASE = 1793836800
DAY = '2026-11-05'


def snapshot():
    # 当前表用接口和 IP 联合定位设备, 升级时需沿用已有计数器的句柄.
    table = {'family': 'inet', 'table': nft.TABLE}
    entries = [{'table': {'family': 'inet', 'name': nft.TABLE, 'handle': 1,
                          'comment': nft.OWNER_PREFIX + GENERATION}}]
    for handle, name in enumerate(nft.CHAINS + nft.LOCAL_CHAINS, 2):
        chain = dict(table, name=name, handle=handle)
        if name in ('forward', 'input', 'output'):
            chain.update(type='filter', hook=name, prio=10, policy='accept')
        entries.append({'chain': chain})
    for handle, name in enumerate(nft.MAPS, 10):
        v4 = name.endswith('4')
        device = 'd_020000000002_' + name[:-1]
        elements = [[{'concat': ['lan', '192.0.2.2']}, device]] if v4 else []
        entries.append({'map': dict(table, name=name, handle=handle, map='counter', elem=elements,
                                    type=['ifname', 'ipv4_addr' if v4 else 'ipv6_addr'])})
    names = (*nft.BASE_COUNTERS, 'd_020000000002_up', 'd_020000000002_down')
    for handle, name in enumerate(sorted(names), 20):
        entries.append({'counter': dict(table, name=name, handle=handle, bytes=0, packets=0)})
    entries.append({'rule': dict(table, chain='forward', handle=50,
                                 expr=[{'counter': {'name': 'total_up'}}], comment='{}')})
    return {'nftables': entries}


def legacy_snapshot():
    # 旧版映射键只有 IP, 升级时应保留代次和已有的具名计数器.
    table = {'family': 'inet', 'table': 'traffic_stats'}
    entries = [
        {'table': {'family': 'inet', 'name': 'traffic_stats', 'comment': nft.OWNER_PREFIX + GENERATION}},
        {'chain': dict(table, name='forward', type='filter', hook='forward', prio=10, policy='accept')},
        {'chain': dict(table, name='upload')}, {'chain': dict(table, name='download')},
    ]
    for name in nft.MAPS:
        kind = 'ipv6_addr' if name.endswith('6') else 'ipv4_addr'
        entries.append({'map': dict(table, name=name, type=kind, map='counter')})
    for name in (*nft.BASE_COUNTERS, 'd_001122334455_up', 'd_001122334455_down'):
        entries.append({'counter': dict(table, name=name, packets=1, bytes=nft.UINT64_MAX)})
    return {'nftables': entries}


class CompatibilityTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='native-compat-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.path = self.root / 'traffic.db'
        self.ruleset = self.root / 'nft.json'
        self.neighbors = self.root / 'neighbors'
        self.neighbors.write_text('')
        self.leases = self.root / 'leases'
        self.leases.write_text('')
        self.env = dict(os.environ, PATH=str(self.root) + ':' + os.environ['PATH'],
                        TZ='UTC0', TEST_STATE=str(self.ruleset))
        self.addCleanup(runtime.set_timezone, os.environ.get('TZ'))
        runtime.set_timezone('UTC0')
        fake = self.root / 'nft'
        fake.write_text(
            '#!/bin/sh\n'
            'case "$1" in\n'
            '  -j) cat "$TEST_STATE";;\n'
            '  -f) cat > "$TEST_STATE.plan";;\n'
            '  *) exit 1;;\n'
            'esac\n')
        fake.chmod(0o700)
        self.ruleset.write_text(json.dumps(snapshot()))
        (self.root / 'devices.json').write_text('[]\n')

    def invoke(self, *args, success=True):
        result = subprocess.run([BINARY, *map(str, args)], env=self.env, text=True,
                                capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 0 if success else 1, result.stderr)
        return result.stdout

    def sync(self, *extra, success=True):
        return self.invoke('sync', '--lan', 'lan', '--wan', 'wan', '--lock', self.root / 'lock',
                           '--neighbors', self.neighbors, '--leases', self.leases,
                           '--database', self.path, '--retention', '0', *extra, success=success)

    def test_plan_and_status_match_for_mixed_lans_and_generations(self):
        """升级旧表时保留设备映射与计数器, 将分类规则切换到 LAN 边界."""
        self.neighbors.write_text(
            '192.0.2.2 dev lan lladdr 02:00:00:00:00:02 REACHABLE\n'
            '192.0.2.2 dev guest lladdr 02:00:00:00:00:03 STALE\n'
            '192.0.2.3 dev lan lladdr 02:00:00:00:00:03 DELAY\n'
            '192.0.2.3 dev lan lladdr 02:00:00:00:00:04 REACHABLE\n'
            '2001:db8:1::2 dev lan lladdr 02:00:00:00:00:02 PERMANENT\n'
            'fe80::2 dev lan lladdr 02:00:00:00:00:02 STALE\n'
            '192.0.2.4 dev lan lladdr 02:00:00:00:00:05 FAILED\n')
        self.leases.write_text('0 02:00:00:00:00:02 192.0.2.2 laptop *\n'
                               '0 02:00:00:00:00:08 192.0.2.8 unknown *\n')
        for document in (legacy_snapshot(), snapshot()):
            document['nftables'].append({'flowtable': {'name': 'offload'}})
            self.ruleset.write_text(json.dumps(document))
            state = nft.parse(document)
            actual = json.loads(self.invoke('status', '--ruleset', self.ruleset))
            self.assertEqual(actual, nft.report(state))
            for lans in [['lan'], ['lan', 'guest']]:
                inv = discovery.Inventory()
                inv.load_leases(io.StringIO(self.leases.read_text()), interface=lans[0] if len(lans) == 1 else None)
                inv.load_neighbor_file(io.StringIO(self.neighbors.read_text()), lans)
                expected = nft.plan(inv, state, lans, ['wan', 'wan2'], '')
                result = self.invoke('plan', *(arg for lan in lans for arg in ('--lan', lan)),
                                     '--wan', 'wan', '--wan', 'wan2', '--neighbors', self.neighbors,
                                     '--leases', self.leases, '--ruleset', self.ruleset)
                def mappings(plan):
                    return [line for line in plan.splitlines() if
                            line.split()[1] in ('map', 'element') or
                            line.startswith('add counter inet traffic_stats d_')]

                self.assertEqual(mappings(result), mappings(expected))
                self.assertNotIn('delete table', result)
                self.assertNotIn('delete counter', result)
                self.assertIn('add counter inet traffic_stats lan_up', result)
                self.assertIn('add counter inet traffic_stats lan_down', result)
                self.assertIn('add chain inet traffic_stats lan_upload', result)
                self.assertIn('add chain inet traffic_stats lan_download', result)
                self.assertIn('ct direction original ct original ip daddr !=', result)
                self.assertIn('ct direction reply ct original ip6 daddr !=', result)
                self.assertIn('ct direction reply ct original ip saddr !=', result)
                self.assertIn('ct direction original ct original ip6 saddr !=', result)
                self.assertNotIn('singtun', result)
        self.assertFalse((self.root / 'nft.json.plan').exists())

    def test_malformed_owned_tables_never_authorize_changes(self):
        """结构异常, 计数器缺半或混用映射格式时不提交 nft 事务."""
        original = legacy_snapshot()['nftables']
        for change in ['duplicate', 'unpaired', 'priority', 'mixed', 'unknown', 'overflow',
                       'partial_lan', 'partial_classifier', 'wan_in_nft']:
            with self.subTest(change=change):
                data = copy.deepcopy(original)
                if change == 'duplicate':
                    data.append(data[0])
                elif change == 'unpaired':
                    data.pop()
                elif change == 'priority':
                    data[1]['chain']['prio'] = 11
                elif change == 'mixed':
                    data[4]['map']['type'] = ['ifname', 'ipv4_addr']
                elif change == 'unknown':
                    data.append({'set': {'family': 'inet', 'table': 'traffic_stats', 'name': 'other'}})
                elif change == 'partial_classifier':
                    data.append({'chain': {'family': 'inet', 'table': 'traffic_stats', 'name': 'lan_upload'}})
                elif change in ('partial_lan', 'wan_in_nft'):
                    name = 'lan_up' if change == 'partial_lan' else 'wan_up'
                    data.append({'counter': dict(data[-1]['counter'], name=name)})
                else:
                    data[-1]['counter']['packets'] = 1 << 64
                self.ruleset.write_text(json.dumps({'nftables': data}))
                self.sync(success=False)
                self.assertFalse((self.root / 'nft.json.plan').exists())

    def test_counter_overflow_is_reported_separately_for_bytes_and_packets(self):
        """计数之和超出 u64 时只将对应的核对结果标记为未知."""
        document = snapshot()
        for item in document['nftables']:
            counter = item.get('counter', {})
            if counter.get('name') in ('unknown_up', 'd_020000000002_up'):
                counter.update(bytes=(1 << 64) - 1, packets=1)
            if counter.get('name') == 'total_up':
                counter.update(bytes=0, packets=2)
        self.ruleset.write_text(json.dumps(document))
        result = json.loads(self.invoke('status', '--ruleset', self.ruleset))
        self.assertEqual(result, nft.report(nft.parse(document)))
        self.assertEqual(result['reconciliation']['up'],
                         {'sum_overflow': True, 'bytes_match': None, 'packets_match': True})

    def test_python_to_rust_and_back_no_replayed_bytes(self):
        """交替使用两版写入者, 逐表比对检查点, 用量和恢复事件."""
        oracle = self.root / 'expected.db'
        current = snapshot()
        self.ruleset.write_text(json.dumps(current))
        observed = discovery.Inventory()
        previous = {}
        with closing(store.Store(oracle, '0')) as reference:
            for step, value in enumerate([100, 120, 180, 12, 25, 51]):
                for item in current['nftables']:
                    if item.get('counter', {}).get('name') in ('total_up', 'd_020000000002_up'):
                        item['counter'].update(bytes=value, packets=value // 10)
                state = nft.parse(current)
                self.ruleset.write_text(json.dumps(current))
                if step in (0, 2, 5):
                    wall, mono, boot = time.time_ns() // 1_000_000, runtime.clock_ms(), runtime.read_id('/proc/sys/kernel/random/boot_id')
                    with closing(store.Store(self.path, '0')) as old:
                        self.assertEqual(old.load_checkpoints(), previous)
                        batch = sample.build_sample(previous, state, observed, boot, wall, mono, 'UTC0',
                                                    120000, bool(previous))['batch']
                        old.stage(batch)
                        old.flush(wall, False)
                else:
                    data = json.loads(self.sync())
                    wall, mono, boot = data['sample_wall_ms'], data['sample_mono_ms'], data['boot_id']
                measured = sample.build_sample(previous, state, observed, boot, wall, mono, 'UTC0',
                                               120000, bool(previous))
                reference.stage(measured['batch'])
                previous = measured['batch']['checkpoints']
                if step not in (0, 2, 5):
                    self.assertEqual(data['rates'], measured['rates'])
                    self.assertEqual(data['quality_flags'], measured['quality_flags'])
                    self.assertEqual(data['monthly'], reference.month_usage(time.strftime('%Y-%m-%d', time.localtime(wall // 1000))))
                reference.flush(wall, False)
                with closing(sqlite3.connect(self.path)) as db:
                    self.assertEqual(db.execute('PRAGMA integrity_check').fetchone(), ('ok',))
                    self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (4,))
                    for table in store.TABLES:
                        sql = f'SELECT * FROM {table} ORDER BY 1,2'
                        self.assertEqual(db.execute(sql).fetchall(), reference.db.execute(sql).fetchall(), (step, table))
                time.sleep(0.005)
        with closing(store.Store(self.path, '0')) as old:
            self.assertEqual(old.load_checkpoints(), previous)
            self.assertEqual(old.db.execute("SELECT sum(bytes) FROM usage_daily WHERE counter='total_up'").fetchone()[0], 119)

    def make_legacy(self, rows):
        with closing(store.Store(self.path, '0')) as old:
            old.db.execute('ALTER TABLE usage_30min RENAME TO usage_10min')
            old.db.execute('ALTER TABLE devices DROP COLUMN label')
            old.db.execute('CREATE TABLE usage_hourly(counter TEXT)')
            old.db.execute('PRAGMA user_version=2')
            old.db.executemany('INSERT INTO usage_10min VALUES(?,?,?,?,?,?,?,?)', rows)

    def test_legacy_migration_preserves_timezones_and_totals(self):
        """旧 10 分钟数据按原时区汇总, 迁移不改变当前采集时区."""
        rows = [('total_up', BASE + n*600, DAY, 'UTC0', 10, 1, 1 << n, 600000) for n in range(3)]
        rows.append(('total_down', BASE, DAY, 'NPT-5:45', 7, 1, 1, 100))
        self.make_legacy(rows)
        self.sync()
        values = store.query(self.path, '30min', DAY, DAY)['rows']
        self.assertEqual(len(values), 2)
        up = next(row for row in values if row['counter'] == 'total_up')
        self.assertEqual((up['bytes'], up['coverage_ms'], up['flags']), ('30', 1800000, 7))
        self.assertEqual(next(r for r in values if r['counter'] == 'total_down')['bucket_start'], BASE - 900)
        with closing(store.Store(self.path, '0')) as old:
            self.assertEqual({c['timezone'] for c in old.load_checkpoints().values()}, {'UTC0'})

    def test_failed_migration_rolls_back(self):
        """迁移遇到整数溢出时原表与版本均不变."""
        self.make_legacy([('total_up', BASE+i, DAY, 'UTC0', (1 << 63)-1, 0, 1, 1) for i in (0, 600)])
        self.sync(success=False)
        with closing(sqlite3.connect(self.path)) as db:
            self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (2,))
            self.assertEqual(db.execute('SELECT count(*) FROM usage_10min').fetchone(), (2,))
            self.assertIsNone(db.execute("SELECT name FROM sqlite_master WHERE name='usage_30min'").fetchone())

    def test_schema_one_and_three_upgrade_preserves_daily_and_device_data(self):
        """两代旧库的日汇总和设备信息原样保留, 不用小时记录虚构半小时明细."""
        for version in (1, 3):
            with self.subTest(version=version):
                self.path = self.root / f'version-{version}.db'
                with closing(store.Store(self.path, '0')) as old:
                    old.db.execute('ALTER TABLE devices DROP COLUMN label')
                    old.db.execute("INSERT INTO devices VALUES('020000000002','02:00:00:00:00:02','host',100)")
                    old.db.execute("INSERT INTO usage_daily VALUES('total_up',?,'UTC0',45,2,1)", (DAY,))
                    if version == 1:
                        old.db.execute('DROP TABLE usage_30min')
                        old.db.execute('CREATE TABLE usage_hourly(counter TEXT)')
                    else:
                        old.db.execute("INSERT INTO usage_30min VALUES('total_up',?,?,'UTC0',45,2,1,5000)",
                                       (BASE, DAY))
                    old.db.execute(f'PRAGMA user_version={version}')
                self.sync()
                with closing(sqlite3.connect(self.path)) as db:
                    self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (4,))
                    self.assertEqual(db.execute('SELECT hostname,label FROM devices').fetchall(), [('host', '')])
                self.assertEqual(store.query(self.path, 'day', DAY, DAY)['rows'][0]['bytes'], '45')
                self.assertEqual(len(store.query(self.path, '30min', DAY, DAY)['rows']), int(version == 3))

    def test_bad_migration_source_cannot_replace_a_new_database(self):
        """外部存储切换时不复制损坏或无关的数据文件, 允许修复后重新初始化."""
        target = self.root / 'external'
        self.path.write_bytes(b'not a SQLite file')
        self.sync('--storage-dir', target, success=False)
        self.assertEqual(self.path.read_bytes(), b'not a SQLite file')
        self.assertFalse((target / 'traffic.db').exists())
        self.assertFalse((self.root / 'nft.json.plan').exists())
        (target / 'traffic.db').touch()
        self.sync('--storage-dir', target)
        with closing(sqlite3.connect(target / 'traffic.db')) as db:
            self.assertEqual(db.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (4,))

    def test_storage_switch_includes_wal_and_skips_existing_destination(self):
        """存储目录切换包含已提交的 WAL, 目标已有历史时不覆盖."""
        target = self.root / 'new'
        with closing(store.Store(self.path, '0')) as old:
            old.db.execute("INSERT INTO usage_daily VALUES('total_up',?, 'UTC0',42,1,0)", (DAY,))
            self.sync('--storage-dir', target)
            old.db.execute("UPDATE usage_daily SET bytes=99")
            self.sync('--storage-dir', target)
        self.assertEqual(store.query(target / 'traffic.db', 'day', DAY, DAY)['rows'][0]['bytes'], '42')
        self.assertEqual(store.query(self.path, 'day', DAY, DAY)['rows'][0]['bytes'], '99')


if __name__ == '__main__':
    unittest.main()
