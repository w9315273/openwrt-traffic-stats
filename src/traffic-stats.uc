#!/usr/bin/ucode
'use strict';

const RPC = '/usr/lib/traffic-stats/traffic-stats-rpc';
const SOCKET = '/var/run/traffic-stats-rpc/query.sock';
const MAX_REQUEST = 64 * 1024;
const MAX_RESPONSE = 240 * 1024 + 1;
const START_MS = 2000;
const QUERY_MS = 3500;

// 注册和写操作只调用一次原入口, 保持方法签名和权限边界不变.
const method = ARGV[1];
if (length(ARGV) != 2 || ARGV[0] != 'call' || (method != 'status' && method != 'history'))
    exit(system([RPC, ...ARGV]));

let fs, socket;
try {
    fs = require('fs');
    socket = require('socket');
}
catch (e) {
    // 升级中模块暂不可用时, 原入口仍可直接读取 rpcd 的管道.
    exit(system([RPC, ...ARGV]));
}

function now() {
    const t = clock(true);
    return t[0] * 1000 + int(t[1] / 1000000);
}

function connect() {
    const sock = socket.create(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_NONBLOCK | socket.SOCK_CLOEXEC);
    if (sock && sock.connect({ path: SOCKET }) && sock.peercred()?.uid === fs.stat('/proc/self').uid)
        return sock;
    sock?.close();
    return null;
}

function acquire() {
    let sock = connect();
    if (sock)
        return sock;

    // 首次并发访问只启动一个解释器, 等待锁的调用也可以直接连接已就绪的进程.
    const lock = fs.open(RPC, 're');
    const deadline = now() + START_MS;
    while (lock && now() < deadline) {
        if (lock.lock('xn')) {
            sock = connect();
            const remaining = deadline - now();
            if (!sock && remaining > 0 && system([RPC, 'start-query'], remaining) == 0)
                sock = connect();
            break;
        }
        sleep(10);
        sock = connect();
        if (sock)
            break;
    }
    lock?.close();
    return sock;
}

function query(sock, body) {
    const deadline = now() + QUERY_MS;
    let pending = method + '\n' + body;
    while (length(pending)) {
        const count = sock.send(pending, socket.MSG_NOSIGNAL);
        if (!count)
            return null;
        pending = substr(pending, count);
    }
    if (!sock.shutdown(socket.SHUT_WR))
        return null;

    // 收齐并验证完整回复后才写 stdout, 避免回退时拼接两个 JSON.
    let reply = '';
    while (length(reply) <= MAX_RESPONSE) {
        const remaining = deadline - now();
        if (remaining <= 0 || !socket.poll(remaining, sock)?.[0]?.[1])
            break;
        const part = sock.recv(16384);
        if (part === null)
            break;
        if (!length(part)) {
            if (substr(reply, -1) != '\n')
                return null;
            const result = json(reply);
            if (result?.ok === true && type(result.data) == 'object')
                return reply;
            if (result?.ok === false && type(result.error) == 'string' && type(result.message) == 'string')
                return reply;
            return null;
        }
        reply += part;
    }
    return null;
}

const body = fs.stdin.read(MAX_REQUEST + 1) ?? '';
let sock, reply;
try {
    if (length(body) <= MAX_REQUEST)
        sock = acquire();
    if (sock)
        reply = query(sock, body);
}
catch (e) {
    // 进程退出或回复损坏时只重试本次只读查询.
}
sock?.close();
if (reply) {
    print(reply);
    exit(0);
}

// method 已限定为两个常量, 会话与用户参数只通过 stdin 传递.
const child = fs.popen('exec ' + RPC + ' call ' + method, 'w');
if (!child || child.write(body) != length(body))
    exit(1);
exit(child.close());
