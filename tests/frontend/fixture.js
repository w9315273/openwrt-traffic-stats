'use strict';

// 仅替换 LuCI 框架边界和 RPC, 共享格式化逻辑及视图均加载项目源码.
window._ = text => text;
String.prototype.format = function(...values) {
    let index = 0;
    return this.replace(/%s/g, () => values[index++]);
};
window.E = (tag, attributes, children) => {
    const element = document.createElement(tag);
    for (const [key, value] of Object.entries(attributes || {})) {
        if (value == null) continue;
        if (typeof value === 'function') element.addEventListener(key, value);
        else if (key === 'hidden') element.hidden = value;
        else element.setAttribute(key, value);
    }
    for (const child of Array.isArray(children) ? children : [children]) {
        if (child != null) element.append(child instanceof Node ? child : document.createTextNode(String(child)));
    }
    return element;
};
window.baseclass = window.view = { extend: definition => definition };
window.poll = { add: callback => { window.refresh = callback; }, remove: () => {} };
window.ui = {};
window.validation = {};
window.L = {
    resource: name => '/luci-static/resources/' + name,
    url: path => '/cgi-bin/luci/' + path,
    hasViewPermission: () => true
};
window.rpc = {
    declare: ({ method, params = [] }) => async (...args) => {
        if (window.rpcHandlers && window.rpcHandlers[method]) {
            const request = Object.fromEntries(params.slice(0, args.length).map((name, index) => [name, args[index]]));
            return window.rpcHandlers[method](request);
        }
        if (method === 'status') return { ok: true, data: window.statusData };
        throw new Error('Unexpected RPC method: ' + method);
    }
};
window.statusData = {
    configuration: { enabled: true, lan_devices: ['br-lan', 'br-lan2', 'iot'] },
    table_exists: true, table_owned: true, running: true, sampling_ok: true,
    local_date: '2026-11-08',
    monthly: { month: '2026-11', counters: {
        total_up: '123', total_down: '456',
        d_000000000001_up: '120', d_000000000001_down: '400',
        d_000000000002_down: '50', d_000000000003_up: '2',
        d_000000000004_down: '6', d_000000000005_up: '1'
    } },
    devices: [
        { id: '000000000001', hostname: 'Main', interfaces: ['br-lan'], up: {}, down: {} },
        { id: '000000000002', hostname: 'Guest', interfaces: ['br-lan2'], up: {}, down: {} },
        { id: '000000000003', hostname: 'Sensor', interfaces: ['iot'], up: {}, down: {} },
        { id: '000000000004', hostname: 'Router', local: true, interfaces: ['br-lan', 'iot'], up: {}, down: {} }
    ],
    known_devices: [{ id: '000000000005', hostname: 'Saved' }]
};
