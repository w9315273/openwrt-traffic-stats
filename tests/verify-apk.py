#!/usr/bin/env python3
"""在 SDK 上检查最终 APK, 防止构建成功却遗漏原生入口或混入旧后端."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def verify(apk, directory, version):
    packages = {}
    with tempfile.TemporaryDirectory(prefix='traffic-stats-apk-') as temp:
        root = Path(temp)
        for path in sorted(directory.glob('*.apk')):
            info = json.loads(subprocess.check_output(
                [apk, 'adbdump', '--allow-untrusted', '--format', 'json', path]))['info']
            name = info['name']
            require(name not in packages, f'Duplicate APK: {name}')
            packages[name] = info
            subprocess.run([apk, 'extract', '--allow-untrusted', '--no-chown',
                            '--destination', root, path], check=True)
        backend = packages['traffic-stats']
        frontend = packages['luci-app-traffic-stats']
        require(backend['version'] == frontend['version'] and
                backend['version'].startswith(version + '-r'), 'Inconsistent APK versions')
        require(backend['arch'] == 'x86_64' and frontend['arch'] == 'noarch',
                'Unexpected APK architecture')
        require('traffic-stats' in frontend['depends'], 'Missing backend dependency')
        deps = set(backend['depends'])
        require({'libsqlite3-0', 'nftables-json', 'rpcd', 'ubus', 'uci'} <= deps,
                f'Missing runtime dependencies: {deps}')
        require(not any('python' in dep or 'ucode' in dep for dep in deps),
                f'Unexpected legacy dependency: {deps}')
        require(not (root / 'usr/lib/traffic-stats').exists() and not list(root.rglob('*.py')),
                'Legacy Python files in APK')
        for name in ('usr/sbin/traffic-statsd', 'usr/libexec/rpcd/traffic-stats'):
            binary = root / name
            require(binary.stat().st_mode & 0o111, f'Not executable: {name}')
            elf = subprocess.check_output(['readelf', '-l', '-d', binary])
            require(b'/lib/ld-musl-x86_64.so.1' in elf and b'[libsqlite3.so.0]' in elf,
                    f'Expected an x86_64 musl binary linked to SQLite: {name}')
        js = (root / 'www/luci-static/resources/traffic-stats.js').read_text()
        require(version in js and '@TRAFFIC_STATS_VERSION@' not in js, 'Invalid LuCI version')
        for name in packages:
            if name.startswith('luci-i18n-traffic-stats-'):
                lang = name.removeprefix('luci-i18n-traffic-stats-')
                require(list(root.rglob(f'traffic-stats.{lang}.lmo')), f'Missing {lang} translation')
        print(f"Verified {len(packages)} APKs, Traffic Stats {backend['version']} x86_64")


if __name__ == '__main__':
    verify(sys.argv[1], Path(sys.argv[2]), sys.argv[3])
