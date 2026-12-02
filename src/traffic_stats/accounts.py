"""将发现的地址映射到实际使用的流量账本."""
import re

from .discovery import Inventory


DEVICE_ID = r'(?:[0-9a-f]{12}|[0-9a-f]{32})'
COUNTER_CAPACITY = 40  # d_ + 32 位规则 ID + _down, 另留一位结束符.


def valid_id(value):
    return isinstance(value, str) and re.fullmatch(DEVICE_ID, value) is not None


def device_counter_id(name):
    match = re.fullmatch(rf'd_({DEVICE_ID})_(up|down)', name) if isinstance(name, str) else None
    return match.groups() if match else None


def assign(inventory, rules):
    if not rules:
        return inventory
    by_selector = {}
    for rule in rules:
        by_selector.setdefault((rule['mac'], rule['ip']), rule)

    result = Inventory()
    bindings = {}
    for key, binding in inventory.bindings.items():
        if binding['conflict']:
            result.bindings[key] = binding
        else:
            bindings.setdefault(binding['device_id'], []).append((key, binding))

    def register(device, rule):
        identity = rule['id'] if rule else device['id']
        record = result.devices.get(identity)
        if record is None or device.get('local'):
            result.devices[identity] = dict(device, id=identity, label=rule['name']) if rule else dict(device)
        elif record['mac'] != device['mac'] and not record.get('local'):
            # 同一条 IP 规则可能在多个 LAN 同时命中, 此时没有唯一的当前 MAC.
            record['mac'] = ''
        return identity

    for device in inventory.devices.values():
        mac = device['mac']
        mac_rule = by_selector.get((mac, ''))
        entries = bindings.get(device['id'], ())
        if not entries:
            register(device, mac_rule)
            continue
        matches = []
        for key, binding in entries:
            ip = binding['address']
            rule = by_selector.get((mac, ip)) or mac_rule or by_selector.get(('', ip))
            matches.append(rule)
        if device.get('local'):
            # 本机 WAN 计数没有 LAN 地址可分拆, 所有本机地址沿用优先级最高的规则.
            owner = min((r for r in matches if r), default=None,
                        key=lambda r: (-bool(r['mac']), -bool(r['ip']), int(r['section'])))
            matches = [owner] * len(entries)
        for (key, binding), rule in zip(entries, matches):
            result.bindings[key] = dict(binding, device_id=register(device, rule))
    return result
