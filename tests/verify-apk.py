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


def verify(apk, directory, version, arch):
    # 两种 ARM64 包使用相同的 ELF 和 musl 加载器, 还需要核对 OpenWrt 的包架构.
    if arch == 'x86_64':
        machine, loader = b'X86-64', b'/lib/ld-musl-x86_64.so.1'
    elif arch in ('aarch64_cortex-a53', 'aarch64_generic'):
        machine, loader = b'AArch64', b'/lib/ld-musl-aarch64.so.1'
    else:
        raise SystemExit(f'Unsupported APK architecture: {arch}')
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
        require('traffic-stats' in packages, 'Missing backend APK')
        backend = packages['traffic-stats']
        require(backend['version'].startswith(version + '-r'), 'Unexpected backend version')
        require(backend['arch'] == arch, f'Expected {arch}, got {backend["arch"]}')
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
            elf = subprocess.check_output(['readelf', '-h', '-l', '-d', binary])
            require(b'ELF64' in elf and machine in elf and loader in elf and b'[libsqlite3.so.0]' in elf,
                    f'Expected a {arch} musl binary linked to SQLite: {name}')
        if arch == 'x86_64':
            verify_luci(packages, root, version)
        else:
            require(len(packages) == 1, 'Unexpected extra APK in backend-only build')
        print(f"Verified {len(packages)} APKs, Traffic Stats {backend['version']} {arch}")


def verify_luci(packages, root, version):
    require('luci-app-traffic-stats' in packages, 'Missing LuCI APK')
    frontend = packages['luci-app-traffic-stats']
    require(packages['traffic-stats']['version'] == frontend['version'], 'Inconsistent APK versions')
    require('traffic-stats' in frontend['depends'], 'Missing backend dependency')
    js = (root / 'www/luci-static/resources/traffic-stats.js').read_text()
    require(version in js and '@TRAFFIC_STATS_VERSION@' not in js, 'Invalid LuCI version')
    for name, info in packages.items():
        if name != 'traffic-stats':
            require(info['arch'] == 'noarch', f'Expected noarch: {name}')
        if name.startswith('luci-i18n-traffic-stats-'):
            lang = name.removeprefix('luci-i18n-traffic-stats-')
            require(list(root.rglob(f'traffic-stats.{lang}.lmo')), f'Missing {lang} translation')


if __name__ == '__main__':
    verify(sys.argv[1], Path(sys.argv[2]), sys.argv[3], sys.argv[4])
