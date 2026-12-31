"""验证规则设备在概览, 编辑器与历史曲线中的一致性."""
from harness import BrowserTestCase, RESOURCES


class RuleDeviceTests(BrowserTestCase):
    def test_history_selects_one_accounting_scope_at_a_time(self):
        """历史默认查询 WAN, 旧版总量单独保留, 设备明细不混入汇总行."""
        page = self.page
        page.evaluate('''source => {
            statusData.history_totals = ['wan','lan','total'];
            const counters = {wan_up:'40', wan_down:'80', lan_up:'30', lan_down:'60',
                total_up:'1', total_down:'2', d_000000000001_up:'20', d_000000000004_down:'50',
                unknown_up:'10'};
            window.rpcHandlers = {history: ({counter}) => {
                const rows = Object.entries(counters).filter(([key]) => !counter || key === counter)
                    .map(([key, bytes]) => ({counter:key, bytes, day:statusData.local_date,
                        timezone:'UTC0', bucket_start:0, coverage_ms:1800000, flags:0}));
                return {ok:true, data:{rows, slots:[]}};
            }};
            window.openHistory = scope => {
                history.replaceState(null, '', '?scope=' + scope);
                document.querySelector('main').replaceChildren(new Function(source)().render(statusData));
            };
            openHistory('');
        }''', (RESOURCES / 'view/traffic-stats/history.js').read_text())
        select = page.get_by_label('Select device')
        self.assertEqual(select.input_value(), 'wan')
        self.assertIn('Legacy', select.locator('option[value="total"]').text_content())
        table = page.locator('.ts-history-devices tr[data-device]')
        self.assertEqual(table.count(), 3)
        self.assertEqual(table.last.get_attribute('data-device'), 'd_000000000004')
        for key, amount in [('wan', '120 B'), ('lan', '90 B'), ('total', '3 B'), ('unknown', '10 B')]:
            select.select_option(key)
            page.wait_for_function("value => document.querySelector('.ts-history-metrics strong').textContent === value", arg=amount)
        page.evaluate("openHistory('total')")
        self.assertEqual(select.input_value(), 'total')
        page.evaluate("statusData.history_totals = ['wan','lan']; openHistory('total')")
        self.assertEqual(select.input_value(), 'wan')

    def test_overview_editor_and_history_use_the_same_rule_id(self):
        page = self.page
        identity = '567f8477bb484fb7b8b0abda3fd83eec'
        page.evaluate('''id => {
            window.deviceId = id;
            const previous = { id, custom_name: 'WARP', mac: '02:00:00:00:00:02' };
            statusData.known_devices = [previous];
            statusData.devices = [{ ...previous, mac: '02:00:00:00:00:03', addresses: ['172.18.1.2'] }];
            statusData.monthly.counters = { ['d_' + id + '_up']: '40', ['d_' + id + '_down']: '80' };
            window.rpcHandlers = {
                name_list: () => ({ ok: true, data: { rules: [
                    { section: '0', id: '1'.repeat(32), name: 'Previous', mac: previous.mac, ip: '' },
                    { section: '1', id, name: 'WARP', mac: '', ip: '172.18.1.2' }
                ], revision: 'rev' } }),
                name_save: request => {
                    window.submitted = request;
                    statusData.devices[0].custom_name = request.name;
                    return { ok: true, data: { section: request.section } };
                }
            };
            validation.parseIPv4 = value => value === '172.18.1.2' ? [172, 18, 1, 2] : null;
            validation.parseIPv6 = () => null;
            ui.showModal = (_, contents) => document.body.append(...contents);
            ui.hideModal = () => document.querySelector('.ts-name-editor').remove();
        }''', identity)
        self.update()
        row = page.locator(f'tr[data-device="{identity}"]')
        self.assertEqual(page.locator('.ts-device-name-text').all_text_contents(), ['WARP'])
        self.assertEqual(row.locator('td').nth(1).inner_text(), '02:00:00:00:00:03')
        self.assertEqual(row.locator('td').last.inner_text(), '120 B')
        # 离线后地址消失, 编辑器仍须按 ID 找到原来的 IP 规则.
        self.update("statusData.known_devices = [statusData.devices[0]]; statusData.devices = []; delete statusData.known_devices[0].addresses")
        row.get_by_role('button').click()
        self.assertEqual(page.get_by_label('Name rule', exact=True).input_value(), '1')
        self.assertEqual(page.get_by_label('Match IP', exact=True).input_value(), '172.18.1.2')
        link = page.get_by_text('View device history', exact=True).get_attribute('href')
        self.assertTrue(link.endswith('?device=' + identity))
        page.evaluate("statusData.devices = [{ ...statusData.known_devices[0], mac: '02:00:00:00:00:04' }]")
        page.get_by_label('Custom name', exact=True).fill('My container')
        page.get_by_role('button', name='Save name').click()
        page.wait_for_function("document.querySelector('.ts-device-name-text').textContent === 'My container'")
        self.assertEqual(page.evaluate('submitted'), dict(action='save', section='1', name='My container',
                                                          mac='', ip='172.18.1.2', revision='rev'))
        page.evaluate('''({ link, source }) => {
            history.replaceState(null, '', link);
            const counters = statusData.monthly.counters;
            window.queries = [];
            rpcHandlers.history = ({ resolution, counter, limit, include_events }) => {
                queries.push([resolution, counter, limit, include_events]);
                const rows = Object.entries(counters).filter(([key]) => !counter || counter === key)
                    .map(([key, bytes]) => ({ counter: key, bytes, day: statusData.local_date,
                        timezone: 'UTC0', bucket_start: 0, coverage_ms: 1800000, flags: 0 }));
                return { ok: true, data: { rows, slots: [
                    { start: 0, end: 1800, timezone: 'UTC0', label: '00:00', end_label: '00:30' }
                ] } };
            };
            document.querySelector('main').replaceChildren(new Function(source)().render(statusData));
        }''', {'link': link, 'source': (RESOURCES / 'view/traffic-stats/history.js').read_text()})
        page.wait_for_selector('.ts-history-devices tr.is-selected')
        target = 'd_' + identity
        self.assertEqual(page.get_by_label('Select device').input_value(), target)
        self.assertEqual(page.locator(f'option[value="{target}"]').all_text_contents(), ['My container'])
        self.assertEqual(page.locator('.ts-history-devices tbody tr').count(), 1)
        self.assertEqual(page.locator('.ts-history-devices tr.is-selected td').all_text_contents(),
                         ['My container', '40 B', '80 B', '120 B'])
        self.assertEqual(page.locator('.ts-curve-point').count(), 2)
        self.assertCountEqual(page.evaluate('queries'), [['day', '', 1000, False], *[
            [resolution, target + direction, 1000, False]
            for resolution in ('day', '30min') for direction in ('_up', '_down')]])

    def test_history_retries_only_rejected_parameters(self):
        """先升级 LuCI 时兼容旧版查询参数, 不重试或隐藏配置错误."""
        results = self.page.evaluate('''async () => {
            const results = [];
            for (const error of ['invalid_request', 'invalid_configuration']) {
                const calls = [];
                window.rpcHandlers = { history: req => {
                    calls.push(req);
                    return 'include_events' in req ? { ok: false, error } : { ok: true, data: { rows: [] } };
                } };
                const result = await stats.history('day', '2026-11-01', '2026-11-02', 'total_up')
                    .catch(e => e.code);
                results.push([calls, result]);
            }
            return results;
        }''')
        legacy = {'resolution': 'day', 'from': '2026-11-01', 'to': '2026-11-02', 'counter': 'total_up', 'limit': 1000}
        current = dict(legacy, include_events=False)
        self.assertEqual(results, [[[current, legacy], {'rows': []}], [[current], 'invalid_configuration']])
