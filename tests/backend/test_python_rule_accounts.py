"""验证规则在采集, 重启和旧库迁移中的流量归属."""
from contextlib import closing
import os
from pathlib import Path
import socket
import sqlite3
import tempfile
import time
import unittest
from unittest.mock import patch

import test_python_polling as polling
from traffic_stats import accounts, collector, discovery, names, nft, rpc, store


IP = '172.18.1.2'
MAC = '02:00:00:00:00:02'
NEW_MAC = '02:00:00:00:00:03'
DAY = '2026-11-06'


def neighbor(inventory, ip, mac, interface='lan'):
    family = socket.AF_INET6 if ':' in ip else socket.AF_INET
    inventory.add_neighbor(family, ip, mac, discovery.NUD_REACHABLE, interface)


class RuleAccountTests(unittest.TestCase):
    def setUp(self):
        timezone = patch.dict(os.environ, TZ='UTC0')
        timezone.start()
        time.tzset()
        self.addCleanup(time.tzset)
        self.addCleanup(timezone.stop)
        self.f = polling.PollingTests()
        self.f.setUp()
        self.addCleanup(self.f.doCleanups)
        temporary = tempfile.TemporaryDirectory(dir=polling.ROOT / '.local/tmp')
        self.addCleanup(temporary.cleanup)
        self.path = Path(temporary.name) / 'traffic.db'
        self.rules_file = self.path.with_name('devices.json')
        names.write(self.rules_file, [])
        self.db = store.Store(self.path)
        self.addCleanup(lambda: self.db.close())
        self.f.worker.store = self.db
        self.f.worker.rules_path = self.rules_file
        self.f.source = polling.inventory(IP)
        self.f.initialize()

    def rule(self, section='', action='save', **values):
        request = dict(action=action, section=section, revision=names.read(self.rules_file)[1], **values)
        response = rpc.name_save(request, {'database': str(self.path)})
        self.assertTrue(response['ok'], response)
        if action != 'delete':
            return names.read(self.rules_file)[0][int(response['data']['section'])]['id']

    def traffic(self, ip, direction, amount):
        # 通过已应用的地址映射取计数器, 保证即使预期归属写错也不会伪造通过.
        table = self.f.document['nftables']
        mapping = next(item['map'] for item in table if item.get('map', {}).get('name') == direction + '4')
        owner = next(value for key, value in mapping['elem'] if key['concat'] == ['lan', ip])
        counters = {item['counter']['name']: item['counter'] for item in table if 'counter' in item}
        for name in (owner, 'total_' + direction):
            counters[name]['bytes'] += amount
            counters[name]['packets'] += 1
        return owner

    def restart(self):
        self.assertEqual(self.f.worker.flush(), 0)
        self.db.close()
        self.db = store.Store(self.path)
        self.f.worker = collector.Collector(self.f.worker.options)
        self.f.worker.store = self.db
        self.f.worker.rules_path = self.rules_file
        self.f.worker.previous = self.db.load_checkpoints()
        self.f.worker.resumed = bool(self.f.worker.previous)
        self.f.collect(1000)

    def assert_usage(self, direction, expected):
        self.assertEqual(self.f.worker.flush(), 0)
        for resolution in ('30min', 'day', 'month'):
            with self.subTest(resolution=resolution):
                rows = store.query(self.path, resolution, DAY, DAY)['rows']
                amounts = {row['counter']: int(row['bytes']) for row in rows
                           if row['counter'].endswith('_' + direction) and int(row['bytes'])}
                self.assertEqual(amounts, expected)
        monthly = self.f.worker.latest['monthly']['counters']
        self.assertEqual({k: int(v) for k, v in monthly.items() if k.endswith('_' + direction) and int(v)}, expected)
        self.assertTrue(self.f.worker.latest['reconciliation'][direction]['bytes_match'])

    def test_ip_owner_survives_mac_rotation_restart_rename_and_delete(self):
        raw = self.traffic(IP, 'down', 40)
        self.f.collect(1000)
        self.f.worker.flush()
        identity = self.rule(name='WARP', ip=IP)
        counter = 'd_' + identity + '_down'
        self.f.collect(1000)
        self.assertEqual(self.traffic(IP, 'down', 100), counter)
        self.f.collect(1000)
        self.f.source = discovery.Inventory()
        neighbor(self.f.source, IP, NEW_MAC)
        self.assertNotIn('apply', self.f.collect(30000))
        device, = self.f.worker.latest['devices']
        self.assertEqual((device['id'], device['mac'], device['addresses']), (identity, NEW_MAC, [IP]))
        self.assertEqual(self.traffic(IP, 'down', 80), counter)
        self.f.collect(1000)
        self.assertEqual(self.f.worker.latest['rates'][counter]['bytes_per_second'], 80)
        self.assertEqual(self.rule(section='0', name='Renamed', ip=IP), identity)
        self.restart()
        self.assertEqual(self.traffic(IP, 'down', 20), counter)
        self.f.collect(1000)
        self.assert_usage('down', {raw: 40, counter: 200, 'total_down': 240})
        response = rpc.history(dict(resolution='30min', **{'from': DAY, 'to': DAY}, counter=counter),
                               dict(database=str(self.path), timezone='UTC0'))
        self.assertTrue(response['ok'], response)
        self.assertEqual(response['data']['rows'][0]['bytes'], '200')
        self.rule(section='0', action='delete')
        self.f.collect(1000)
        self.assertEqual(self.traffic(IP, 'down', 10), 'd_020000000003_down')
        self.f.collect(1000)
        created = self.rule(name='Another container', ip=IP)
        self.assertNotEqual(created, identity)
        self.f.collect(1000)
        self.assertEqual(self.traffic(IP, 'down', 50), 'd_' + created + '_down')
        self.f.collect(1000)
        self.assert_usage('down', {raw: 40, counter: 200, 'd_020000000003_down': 10,
                                   'd_' + created + '_down': 50, 'total_down': 300})
        saved, _ = store.devices(self.path)
        names.apply(saved, names.rules(names.read(self.rules_file)[0])[0])
        labels = {d['id']: d['custom_name'] for d in saved}
        self.assertEqual((labels[identity], labels[created], labels[polling.IDENTITY]), ('Renamed', 'Another container', ''))

    def test_mac_owner_adopts_saved_pending_and_cutover_bytes_once(self):
        raw = self.traffic(IP, 'up', 100)
        self.f.collect(1000)
        self.f.worker.flush()
        self.traffic(IP, 'up', 60)
        self.f.collect(1000)
        self.assertEqual(self.f.worker.latest['monthly']['counters'][raw], '160')
        self.traffic(IP, 'up', 30)
        identity = self.rule(name='Laptop', mac=MAC)
        counter = 'd_' + identity + '_up'
        # 模拟内核切换映射后, 第一次读取新计数器前又有流量到达.
        run_nft = self.f.run_nft
        def cutover(args, **kwargs):
            result = run_nft(args, **kwargs)
            if args == ['nft', '-f', '-']:
                self.assertEqual(self.traffic(IP, 'up', 10), counter)
            return result
        with patch.object(collector, 'run', side_effect=cutover):
            self.f.collect(1000)
        self.assert_usage('up', {counter: 200, 'total_up': 200})
        self.assertNotIn(raw, self.f.worker.latest['monthly']['counters'])
        self.f.source = polling.inventory('172.18.1.9')
        self.f.collect(30000)
        self.assertEqual(self.traffic('172.18.1.9', 'up', 20), counter)
        self.f.collect(1000)
        self.restart()
        self.assert_usage('up', {counter: 220, 'total_up': 220})
        self.assertEqual([d['id'] for d in store.devices(self.path)[0]], [identity])
        self.assertEqual(self.db.load_checkpoints()[raw]['bytes'], 190)

    def test_v3_readonly_history_and_atomic_adoption_retry(self):
        raw = self.traffic(IP, 'up', 125)
        self.f.collect(1000)
        self.f.worker.flush()
        self.db.close()
        previous_day = '2026-10-30'
        previous_bucket = polling.WALL_MS // 1000 - 7 * 86400
        with closing(sqlite3.connect(self.path, isolation_level=None)) as old:
            old.execute('ALTER TABLE devices DROP COLUMN label')
            old.execute('PRAGMA user_version=3')
            for counter in (raw, 'total_up'):
                old.execute('INSERT INTO usage_daily VALUES(?,?,?,?,?,?)',
                            (counter, previous_day, 'UTC0', 75, 2, 0))
                old.execute('INSERT INTO usage_30min VALUES(?,?,?,?,?,?,?,?)',
                            (counter, previous_bucket, previous_day, 'UTC0', 75, 2, 0, 1800000))
        self.assertEqual(store.devices(self.path)[0][0]['id'], polling.IDENTITY)
        self.assertEqual(store.query(self.path, '30min', DAY, DAY, raw)['rows'][0]['bytes'], '125')
        self.db = store.Store(self.path)
        self.f.worker.store = self.db
        self.db.db.execute("CREATE TEMP TRIGGER fail_adoption BEFORE DELETE ON main.usage_daily "
                           "BEGIN SELECT RAISE(ABORT, 'test rollback'); END")
        identity = self.rule(name='Laptop', mac=MAC)
        self.f.collect(1000, expected=1)
        self.assertEqual(store.query(self.path, 'day', DAY, DAY, raw)['rows'][0]['bytes'], '125')
        self.db.db.execute('DROP TRIGGER fail_adoption')
        self.f.collect(1000)
        self.assert_usage('up', {'d_' + identity + '_up': 125, 'total_up': 125})
        for resolution in ('30min', 'day', 'month'):
            rows = store.query(self.path, resolution, previous_day, previous_day)['rows']
            self.assertEqual({r['counter']: r['bytes'] for r in rows}, {'d_' + identity + '_up': '75', 'total_up': '75'})

    def test_changing_mac_keeps_both_histories_without_doubling_coverage(self):
        other_ip = '172.18.1.3'
        neighbor(self.f.source, other_ip, NEW_MAC)
        identity = self.rule(name='Laptop', mac=MAC)
        counter = 'd_' + identity + '_up'
        self.f.collect(1000)
        self.assertEqual(self.traffic(IP, 'up', 100), counter)
        self.assertEqual(self.traffic(other_ip, 'up', 60), 'd_020000000003_up')
        self.f.collect(1000)
        self.f.worker.flush()
        self.traffic(other_ip, 'up', 10)
        self.traffic(IP, 'up', 5)
        self.assertEqual(self.rule(section='0', name='Laptop', mac=NEW_MAC), identity)
        self.f.collect(1000)
        self.assert_usage('up', {counter: 175, 'total_up': 175})
        detail = store.query(self.path, '30min', DAY, DAY, counter)['rows']
        self.assertEqual([row['coverage_ms'] for row in detail], [2000])
        self.assertEqual(self.traffic(other_ip, 'up', 7), counter)
        self.assertEqual(self.traffic(IP, 'up', 8), 'd_020000000002_up')
        self.f.collect(1000)
        self.assert_usage('up', {counter: 182, 'd_020000000002_up': 8, 'total_up': 190})

    def test_bindings_match_by_specificity_interface_and_configuration_order(self):
        ids = [f'{n:032x}' for n in range(1, 6)]
        rules = names.rules([dict(id=ids[0], name='Shared name', ip=IP),
                             dict(id=ids[1], name='Shared name', mac=MAC),
                             dict(id=ids[2], name='Both', mac=MAC, ip='2001:db8:0::1'),
                             dict(id=ids[3], name='Later', mac=MAC),
                             dict(id=ids[4], name='IPv6 only', ip='2001:db8::2')])[0]
        observed = discovery.Inventory()
        for interface, address, mac in [('lan', IP, MAC), ('lan2', IP, NEW_MAC),
                ('lan3', IP, '02:00:00:00:00:04'), ('lan', '2001:db8::1', MAC),
                ('lan', '2001:db8::2', NEW_MAC), ('lan', '172.18.1.3', NEW_MAC),
                ('lan', '172.18.1.4', MAC), ('lan', '172.18.1.4', NEW_MAC)]:
            neighbor(observed, address, mac, interface)
        result = accounts.assign(observed, rules)
        owners = {(b['interface'], b['address']): b['device_id'] for b in result.bindings.values()}
        self.assertEqual(owners, {('lan', IP): ids[1], ('lan2', IP): ids[0], ('lan3', IP): ids[0],
                                  ('lan', '2001:db8::1'): ids[2], ('lan', '2001:db8::2'): ids[4],
                                  ('lan', '172.18.1.3'): '020000000003', ('lan', '172.18.1.4'): ''})
        self.assertEqual(result.devices[ids[0]]['mac'], '')
        self.assertEqual(result.devices[ids[1]]['mac'], MAC)
        plan = nft.plan(result, nft.parse({'nftables': []}), ['lan', 'lan2', 'lan3'], 'wan', polling.GENERATION)
        self.assertIn(f'"lan" . 2001:db8::1 : "d_{ids[2]}_up"', plan)
        self.assertNotIn('172.18.1.4', plan)
        self.assertNotIn(ids[3], plan)
        self.assertEqual(set(observed.devices), {'020000000002', '020000000003', '020000000004'})

    def test_local_logical_account_retains_physical_router_identity(self):
        self.f.source.devices[polling.IDENTITY]['local'] = True
        identity = self.rule(name='Router', ip=IP)
        self.f.collect(1000)
        self.assertEqual(self.f.worker.latest['devices'][0]['id'], identity)
        self.assertTrue(self.f.worker.latest['devices'][0]['local'])
        self.assertEqual(self.f.worker.local_device['id'], polling.IDENTITY)
        self.f.worker.flush()
        self.assertEqual(self.db.load_local_device(), self.f.source.devices[polling.IDENTITY])
