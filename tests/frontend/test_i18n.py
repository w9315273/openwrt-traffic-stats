"""核对 LuCI 页面和菜单使用的中文翻译及格式占位符."""
from pathlib import Path
import ast
import json
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]


def entries(path):
    text = path.read_text()
    return {json.loads(a): json.loads(b) for a, b in re.findall(r'(?m)^msgid (".+")\nmsgstr (".*")$', text)}


class I18nTests(unittest.TestCase):
    def test_all_frontend_strings_have_chinese_translation(self):
        catalog = entries(ROOT / 'luci-app-traffic-stats/po/zh_Hans/traffic-stats.po')
        self.assertTrue(catalog)
        referenced = set()
        pattern = re.compile(r'''_\(\s*("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')\s*\)''')
        for source in (ROOT / 'luci-app-traffic-stats/htdocs').rglob('*.js'):
            for match in pattern.finditer(source.read_text()):
                message = ast.literal_eval(match[1])
                referenced.add(message)
                self.assertIn(message, catalog, (source, message))
                self.assertTrue(catalog[message])
                self.assertEqual(re.findall(r'%[sd]', message), re.findall(r'%[sd]', catalog[message]))
        menu = json.loads((ROOT / 'luci-app-traffic-stats/root/usr/share/luci/menu.d/luci-app-traffic-stats.json').read_text())
        for item in menu.values():
            self.assertIn(item['title'], catalog)
            referenced.add(item['title'])
        self.assertEqual(set(catalog), referenced)


if __name__ == '__main__':
    unittest.main()
