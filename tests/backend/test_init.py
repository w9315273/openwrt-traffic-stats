"""用模拟的 UCI 和 procd 验证安装包中的启动脚本."""
from pathlib import Path
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]


class InterfaceConfigTests(unittest.TestCase):
    def init(self, setup):
        source = r'''
. "$1"
config_load() { :; }
config_get_bool() { eval "$1=1"; }
config_get() {
    eval "local cfg_result=\${cfg_${3}-${4-}}"
    eval "$1=\"\$cfg_result\""
}
config_list_foreach() {
    local index=1 length value
    config_get length "$1" "${2}_LENGTH"
    while [ "$index" -le "${length:-0}" ]; do
        config_get value "$1" "${2}_ITEM${index}"
        "$3" "$value"
        index=$((index + 1))
    done
}
uci() { printf '%s\n' UTC0; }
logger() { :; }
procd_open_instance() { :; }
procd_close_instance() { :; }
procd_set_param() { [ "$1" != command ] || printf '<%s>\n' "$@"; }
procd_append_param() { printf '<%s>\n' "$@"; }
cfg_storage_dir=/existing
'''
        source += setup + '\nstart_service\n'
        return subprocess.run(['sh', '-c', source, 'test', str(ROOT / 'openwrt/traffic-stats/files/traffic-stats.init')],
                              text=True, capture_output=True)

    def test_init_repeated_flags_and_legacy_fallback(self):
        legacy = self.init('cfg_lan_device=br-lan\ncfg_wan_device=pppoe-wan')
        self.assertEqual(legacy.returncode, 0, legacy.stderr)
        self.assertIn('<--lan>\n<br-lan>', legacy.stdout)
        self.assertIn('<--wan>\n<pppoe-wan>', legacy.stdout)
        multi = self.init('''
cfg_lan_devices='br-lan br-guest'
cfg_lan_devices_LENGTH=2
cfg_lan_devices_ITEM1=br-lan
cfg_lan_devices_ITEM2=br-guest
cfg_wan_devices='wan wwan0'
cfg_wan_devices_LENGTH=2
cfg_wan_devices_ITEM1=wan
cfg_wan_devices_ITEM2=wwan0
''')
        self.assertEqual(multi.returncode, 0, multi.stderr)
        self.assertEqual(multi.stdout.count('<--lan>'), 2)
        self.assertEqual(multi.stdout.count('<--wan>'), 2)
        self.assertIn('<br-guest>', multi.stdout)
        self.assertIn('<wwan0>', multi.stdout)

    def test_init_rejects_overlap_and_invalid_list_item(self):
        for setup in ('cfg_lan_devices=eth1\ncfg_wan_devices=eth1',
                      "cfg_lan_devices='bad name'\ncfg_wan_devices=wan",
                      'cfg_lan_devices=\ncfg_lan_device=br-lan\ncfg_wan_devices=wan'):
            with self.subTest(setup=setup):
                result = self.init(setup)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn('<command>', result.stdout)


if __name__ == '__main__':
    unittest.main()
