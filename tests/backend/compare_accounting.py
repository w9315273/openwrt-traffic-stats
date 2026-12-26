"""在同一批离线输入上逐字段核对 Python 和 Rust 采样结果."""

import argparse
import json
import os
from pathlib import Path
import random
import subprocess
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import test_python_accounting as accounting
from test_python_accounting import INT64_MAX, UINT64_MAX, WALL, checkpoint, utc
from test_python_detail import DetailTests
from test_python_monthly import MonthlyTests
from test_python_polling import PollingTests
from test_python_review_recovery import ReviewRecoveryTests
from test_python_rule_accounts import RuleAccountTests
from traffic_stats import runtime, sample
from traffic_stats.discovery import Inventory

REFERENCE = sample.build_sample


def compare(expected, actual, path):
    # Python 的普通相等比较不能区分 True, 1 和 1.0. 计数和速率都按原精度比较.
    if type(expected) is type(actual):
        if isinstance(expected, dict):
            if expected.keys() != actual.keys():
                raise AssertionError(f'{path}: Rust 缺少 {list(expected.keys() - actual.keys())}, '
                                     f'多出 {list(actual.keys() - expected.keys())}')
            for key in expected:
                compare(expected[key], actual[key], f'{path}.{key}')
            return
        if isinstance(expected, list):
            if len(expected) != len(actual):
                raise AssertionError(f'{path}: Python 有 {len(expected)} 条, Rust 有 {len(actual)} 条')
            for index, (left, right) in enumerate(zip(expected, actual)):
                compare(left, right, f'{path}[{index}]')
            return
        if expected == actual:
            return
    raise AssertionError(f'{path}: Python={expected!r}, Rust={actual!r}')


class BoundaryTests(unittest.TestCase):
    setUp = accounting.SamplingTests.setUp
    tearDown = accounting.SamplingTests.tearDown
    build = accounting.SamplingTests.build
    assert_conserved = accounting.SamplingTests.assert_conserved

    def test_full_width_split_conserves_counts_and_time(self):
        # 上限附近的增量乘以毫秒数超出 u64, 用独立守恒断言检查每次截断后的余数.
        rng = random.Random(20261224)
        zones = [('UTC0', utc(2028, 3, 1)),
                 ('NPT-5:45', utc(2026, 12, 31, 18, 15)),
                 ('EST5EDT,M3.2.0/2,M11.1.0/2', utc(2026, 3, 8, 7)),
                 ('EST5EDT,M3.2.0/2,M11.1.0/2', utc(2026, 11, 1, 6)),
                 ('LHST-10:30LHDT-11,M10.1.0/2,M4.1.0/2', utc(2026, 4, 4, 15)),
                 ('LHST-10:30LHDT-11,M10.1.0/2,M4.1.0/2', utc(2026, 10, 3, 15, 30)),
                 ('AAA0BBB-0:00:30,M3.2.0/2:15,M11.1.0/2', utc(2026, 3, 8, 2, 15)),
                 ('AAA0BBB0:00:30,M3.2.0/2:15,M11.1.0/2', utc(2026, 3, 8, 2, 15))]
        self.counter.update(handle=UINT64_MAX, bytes=UINT64_MAX, packets=UINT64_MAX)
        for zone, boundary in zones:
            for span in (3, 10001, 3600001, 86399999, 86400000):
                for resumed in (False, True):
                    with self.subTest(zone=zone, boundary=boundary, span=span, resumed=resumed):
                        start = boundary - rng.randrange(1, span)
                        size = rng.choice([INT64_MAX, 2**53 + 1, rng.randrange(INT64_MAX)])
                        packets = INT64_MAX - rng.randrange(100)
                        old = checkpoint(UINT64_MAX - size, packets=UINT64_MAX - packets,
                                         wall_ms=start, mono_ms=0, handle=UINT64_MAX, timezone=zone)
                        result = self.build(old, start + span, span, zone, resumed, UINT64_MAX)
                        self.assert_conserved(result, size, packets)
                        rows = result['batch']['rows']
                        self.assertEqual(sum(row['coverage_ms'] for row in rows), span)
                        self.assertEqual(result['quality_flags'], sample.RECOVERY if resumed else 0)
                        self.assertEqual(result['rates']['total_up']['bytes_per_second'] is None, resumed)

    def test_clock_tolerance_and_gap_limits(self):
        self.counter.update(bytes=150, packets=15)
        old = checkpoint(wall_ms=WALL, mono_ms=0)
        clock = sample.UNCERTAIN | sample.CLOCK
        gap = sample.UNCERTAIN | sample.GAP
        for span, elapsed, flags in [(3000, 5000, 0), (2999, 5000, clock),
                                     (7000, 5000, 0), (7001, 5000, clock),
                                     (86400000, 86400001, gap), (86400001, 86400000, gap),
                                     (-1000, INT64_MAX, clock | gap), (1, 0, clock)]:
            with self.subTest(span=span, elapsed=elapsed):
                result = self.build(old, WALL + span, elapsed, max_gap=UINT64_MAX)
                self.assertEqual(result['quality_flags'], flags)
                self.assert_conserved(result, 50, 5)
        for wall in (-(1 << 63), sample.MIN_WALL_MS - 1, sample.MIN_WALL_MS,
                     sample.MAX_WALL_MS - 1, sample.MAX_WALL_MS, INT64_MAX):
            with self.subTest(wall=wall):
                result = self.build(old, wall)
                self.assertEqual(result['deferred_counters'], int(not sample.wall_valid(wall)))
        self.build(dict(old, mono_ms=-(1 << 63)))
        self.build(dict(old, wall_ms=-(1 << 63)))

    def test_ordered_events_and_new_accounts(self):
        up, down = 'd_020000000002_up', 'd_' + 'a' * 32 + '_down'
        previous = {name: checkpoint(counter=name) for name in ('total_up', 'total_down')}
        # 一个批次内混合清零, 仅包数增长的新账本, 首次基线和正常增量.
        counters = {'total_down': dict(handle=9, bytes=110, packets=9),
                    down: dict(handle=10, bytes=0, packets=5),
                    'unknown_up': dict(handle=11, bytes=50, packets=2),
                    up: dict(handle=12, bytes=30, packets=1),
                    'total_up': dict(handle=9, bytes=130, packets=11)}
        current = SimpleNamespace(exists=True, owned=True, generation=accounting.GENERATION,
                                  counters=counters)
        runtime.set_timezone('UTC0')
        for wall in (WALL + 6000, 0):
            result = sample.build_sample(previous, current, Inventory(), accounting.BOOT,
                                         wall, 6000, 'UTC0', 120000, False)
            if wall:
                self.assertEqual([e['counter'] for e in result['batch']['events']],
                                 ['total_down', down, 'unknown_up', up])
                self.assertEqual([row['counter'] for row in result['batch']['rows']],
                                 [down, up, 'total_up'])
            else:
                self.assertEqual(result['deferred_counters'], 3)
                self.assertEqual(result['batch']['checkpoints'][up]['bytes'], 0)

    def test_invalid_inputs_and_packet_overflow(self):
        for params in (dict(mono=-1), dict(mono=INT64_MAX + 1), dict(max_gap=0),
                       dict(wall=INT64_MAX + 1), dict(wall=True), dict(zone='x' * 128),
                       dict(old=checkpoint(timezone='x' * 128))):
            with self.subTest(params=params), self.assertRaises(ValueError):
                self.build(**params)
        for field, value in [('bytes', -1), ('packets', UINT64_MAX + 1), ('handle', True),
                             ('name', 'total_down'), ('name', None)]:
            with self.subTest(field=field, value=value), patch.dict(self.counter, {field: value}), \
                    self.assertRaises(ValueError):
                self.build()
        self.counter.update(packets=INT64_MAX + 1)
        with self.assertRaises(OverflowError):
            self.build(checkpoint(packets=0))


class Comparison:
    def __init__(self, binary):
        self.binary = binary
        self.samples = self.rejected = self.rows = self.events = 0

    def build_sample(self, previous, current, inventory, boot_id, wall_ms, mono_ms,
                     timezone, max_gap_ms, resumed, *, allow_errors=False):
        self.samples += 1
        label = f'样本 {self.samples}'
        # 设备元数据仍归调用方所有. 只传入计算所需的 ID, 区分无清单和空清单.
        devices = None if inventory is None else list(inventory.devices)
        state = {key: getattr(current, key) for key in ('exists', 'owned', 'generation', 'counters')}
        request = dict(previous=previous or {}, current=state, inventory=devices, boot_id=boot_id,
                       wall_ms=wall_ms, mono_ms=mono_ms, timezone=timezone,
                       max_gap_ms=max_gap_ms, resumed=resumed)
        # 每次启动独立进程, 避免时区在不同测试间串用.
        try:
            output = subprocess.run([self.binary], input=json.dumps(request, allow_nan=False),
                                    text=True, stdout=subprocess.PIPE, check=True, timeout=10)
            actual = json.loads(output.stdout)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            # 协议或进程故障不能被上层测试误认为预期的采样异常.
            raise AssertionError(f'{label}: Rust 对账工具运行失败: {error}') from error
        try:
            expected = REFERENCE(previous, current, inventory, boot_id, wall_ms, mono_ms,
                                 timezone, max_gap_ms, resumed)
        except (ValueError, OverflowError) as error:
            compare({'error': type(error).__name__}, actual, label)
            self.rejected += 1
            if allow_errors:
                return
            raise
        observed = expected['batch']['inventory']
        expected['batch']['inventory'] = None if observed is None else list(observed.devices)
        compare(expected, actual, label)
        self.rows += len(actual['batch']['rows'])
        self.events += len(actual['batch']['events'])
        # 让既有的重试, 重启和 SQLite 测试继续消费 Rust 实际返回的明细和检查点.
        actual['batch']['inventory'] = inventory
        return actual

    def replay(self, path):
        with path.open(encoding='utf-8') as source:
            for number, line in enumerate(source, 1):
                if not line.strip():
                    continue
                try:
                    data = json.loads(line)
                    data['current'] = SimpleNamespace(**data['current'])
                    if data['inventory'] is not None:
                        data['inventory'] = Inventory(devices=dict.fromkeys(data['inventory']))
                    # 含 NUL 的非法时区无法写入环境, 仍交给两端的输入校验处理.
                    zone = data['timezone']
                    if isinstance(zone, str) and '\0' not in zone:
                        runtime.set_timezone(zone)
                    self.build_sample(**data, allow_errors=True)
                except Exception as error:
                    raise SystemExit(f'{path}:{number}: {error}') from error
        if not self.samples:
            raise SystemExit(f'{path}: 未找到采样输入')

    def regression(self):
        runtime.set_timezone('UTC0')
        cases = (accounting.SamplingTests, DetailTests, MonthlyTests, PollingTests,
                 ReviewRecoveryTests, RuleAccountTests, BoundaryTests)
        suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(cls) for cls in cases)
        # 前者是直接导入的引用, 后者供采集器的模拟轮询使用. 不改动生产代码.
        with patch.object(accounting, 'build_sample', self.build_sample), \
                patch.object(sample, 'build_sample', self.build_sample):
            if not unittest.TextTestRunner().run(suite).wasSuccessful():
                raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, help='Rust replay 可执行文件')
    parser.add_argument('samples', type=Path, nargs='?', help='可选的 JSON Lines 样本文件')
    args = parser.parse_args()
    comparison = Comparison(args.binary.resolve())
    original_zone = os.environ.get('TZ')
    try:
        if args.samples:
            comparison.replay(args.samples)
        else:
            comparison.regression()
    finally:
        runtime.set_timezone(original_zone)
    print(f'Python/Rust 对账一致: {comparison.samples} 个样本, 含 {comparison.rejected} 个一致拒绝, '
          f'{comparison.rows} 条明细, {comparison.events} 个事件')


if __name__ == '__main__':
    main()
