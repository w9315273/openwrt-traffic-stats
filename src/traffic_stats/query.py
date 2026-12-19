"""按需复用独立的只读 RPC 进程, 不依赖采集服务的启停."""
import fcntl
import os
from pathlib import Path
import signal
import socket
import stat
import struct

from . import rpc, runtime

SOCKET_PATH = Path("/var/run/traffic-stats-rpc/query.sock")
IDLE_SECONDS = 60
REQUEST_SECONDS = 3
PEER = struct.Struct("iII")


def handle(client, paths):
    # 连接只承载一次请求. 方法单独占一行, 请求体保留原字节和原有 JSON 限制.
    credentials = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEER.size)
    if PEER.unpack(credentials)[1] != os.geteuid():
        return
    with client.makefile("rb") as stream:
        method = stream.readline(9)
        if method not in (b"status\n", b"history\n"):
            return
        zone = os.environ.get("TZ")
        try:
            reply = rpc.call(method[:-1].decode("ascii"), stream, paths)
        finally:
            # 概览和历史时间轴都会切换进程时区, 包括异常路径也要还原.
            if os.environ.get("TZ") != zone:
                runtime.set_timezone(zone)
    client.sendall(rpc.encode_reply(reply))


def stop(signum, frame):
    raise SystemExit(0)


def version(modules):
    return [(info.st_ino, info.st_ctime_ns) for info in map(os.stat, modules)]


def serve(listener, paths, ready):
    # 软件包替换后让下一次请求走新代码, 持续轮询也不会保活旧版本.
    modules = list(Path(__file__).parent.glob("*.py"))
    stamps = version(modules)
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGALRM, stop)
    listener.settimeout(IDLE_SECONDS)
    listener.listen(16)
    os.write(ready, b"1")
    os.close(ready)
    while True:
        try:
            client, _ = listener.accept()
        except socket.timeout:
            return
        with client:
            if stamps != version(modules):
                return
            # 串行处理避免时区互相干扰. 超时退出也会取消卡住的 ubus 子进程.
            signal.alarm(REQUEST_SECONDS)
            try:
                handle(client, paths)
            except (BrokenPipeError, ConnectionResetError):
                pass
            finally:
                signal.alarm(0)


def run(paths, ready):
    directory = SOCKET_PATH.parent
    directory.mkdir(mode=0o700, exist_ok=True)
    lock = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        info = os.fstat(lock)
        if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
            return 1
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return 1
        # 只有持有目录锁的进程可以清理崩溃遗留的套接字.
        if os.path.lexists(SOCKET_PATH):
            if not stat.S_ISSOCK(SOCKET_PATH.lstat().st_mode):
                return 1
            SOCKET_PATH.unlink()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.bind(str(SOCKET_PATH))
            bound = SOCKET_PATH.lstat()
            try:
                SOCKET_PATH.chmod(0o600)
                serve(listener, paths, ready)
            finally:
                if SOCKET_PATH.exists() and os.path.samestat(bound, SOCKET_PATH.lstat()):
                    SOCKET_PATH.unlink()
    finally:
        os.close(lock)
    return 0


def start(paths):
    # 由子进程监听, 确保 SO_PEERCRED 指向实际处理请求的进程.
    # 父进程等到监听就绪才返回, 让并发启动者安全释放启动锁.
    os.closerange(3, os.sysconf("SC_OPEN_MAX"))
    reader, writer = os.pipe()
    if os.fork():
        os.close(writer)
        os._exit(0 if os.read(reader, 1) == b"1" else 1)
    os.close(reader)
    os.setsid()
    os.chdir("/")
    os.umask(0o077)
    # rpcd 以管道 EOF 判断插件执行完成, 后台进程不能保留这些描述符.
    with open(os.devnull, "r+b") as null:
        for fd in range(3):
            os.dup2(null.fileno(), fd)
    return run(paths, writer)
