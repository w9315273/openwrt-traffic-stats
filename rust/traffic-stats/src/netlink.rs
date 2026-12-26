//! 直接读取 Linux 邻居表和接口信息, 避免对 ip 命令及其输出格式的依赖.
use crate::discovery::Inventory;
use std::{
    ffi::CString,
    fs, io,
    mem::{size_of, zeroed},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

fn socket(family: i32, kind: i32, protocol: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(family, kind | libc::SOCK_CLOEXEC, protocol) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // socket 成功返回的是新描述符, 由 OwnedFd 唯一持有.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn malformed() -> io::Error {
    io::Error::from_raw_os_error(libc::EPROTO)
}
fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([bytes[at], bytes[at + 1]])
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
fn mac_string(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn split<'a>(buf: &mut &'a [u8], len: usize, header: usize) -> io::Result<&'a [u8]> {
    let padded = len.next_multiple_of(4);
    if len < header || padded > buf.len() {
        return Err(malformed());
    }
    let value = &buf[header..len];
    *buf = &buf[padded..];
    Ok(value)
}

fn neighbor(inv: &mut Inventory, lan: &str, index: u32, msg: &[u8]) -> io::Result<()> {
    if msg.len() < 12 {
        return Err(malformed());
    }
    let family = msg[0] as i32;
    if index != u32_at(msg, 4) || !matches!(family, libc::AF_INET | libc::AF_INET6) {
        return Ok(());
    }
    let state = u16_at(msg, 8);
    let mut attrs = &msg[12..];
    let (mut ip, mut mac) = (None, None);
    while !attrs.is_empty() {
        if attrs.len() < 4 {
            return Err(malformed());
        }
        let len = u16_at(attrs, 0) as usize;
        let kind = u16_at(attrs, 2);
        let payload = split(&mut attrs, len, 4)?;
        match kind {
            1 => {
                ip = Some(if family == libc::AF_INET {
                    IpAddr::V4(Ipv4Addr::from(
                        <[u8; 4]>::try_from(payload).map_err(|_| malformed())?,
                    ))
                } else {
                    IpAddr::V6(Ipv6Addr::from(
                        <[u8; 16]>::try_from(payload).map_err(|_| malformed())?,
                    ))
                })
            }
            2 if payload.len() == 6 => mac = Some(mac_string(payload)),
            _ => (),
        }
    }
    if let (Some(ip), Some(mac)) = (ip, mac) {
        inv.neighbor(lan, ip, &mac, state);
    }
    Ok(())
}

fn messages(inv: &mut Inventory, lan: &str, index: u32, mut data: &[u8]) -> io::Result<bool> {
    while !data.is_empty() {
        if data.len() < 16 {
            return Err(malformed());
        }
        let length = u32_at(data, 0) as usize;
        let kind = u16_at(data, 4);
        let flags = u16_at(data, 6);
        let seq = u32_at(data, 8);
        let msg = split(&mut data, length, 16)?;
        if seq != 1 {
            continue;
        }
        if flags & 0x10 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINTR));
        }
        match kind {
            2 | 3 => {
                if (kind == 2 && msg.len() < 20) || (!msg.is_empty() && msg.len() < 4) {
                    return Err(malformed());
                }
                if msg.len() >= 4 {
                    let error = u32_at(msg, 0) as i32;
                    if error != 0 {
                        return Err(io::Error::from_raw_os_error(
                            error
                                .checked_neg()
                                .filter(|n| *n > 0)
                                .unwrap_or(libc::EPROTO),
                        ));
                    }
                }
                if kind == 3 {
                    return Ok(true);
                }
            }
            4 => return Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
            28 => neighbor(inv, lan, index, msg)?,
            _ => (),
        }
    }
    Ok(false)
}

fn neighbors(inv: &mut Inventory, lan: &str, index: u32) -> io::Result<()> {
    let channel = socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE)?;
    let fd = channel.as_raw_fd();
    // 每次 dump 都使用新 socket, 仅处理序号匹配且来源为内核的消息.
    let mut peer: libc::sockaddr_nl = unsafe { zeroed() };
    peer.nl_family = libc::AF_NETLINK as _;
    let mut len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    let limit = libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    let mut request = [0u8; 28];
    request[..4].copy_from_slice(&28u32.to_ne_bytes());
    request[4..6].copy_from_slice(&30u16.to_ne_bytes());
    request[6..8].copy_from_slice(&0x301u16.to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[20..24].copy_from_slice(&index.to_ne_bytes());
    // 所有缓冲区在调用期间有效, 结构体长度使用平台 ABI.
    unsafe {
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const limit).cast(),
            size_of::<libc::timeval>() as _,
        ) < 0
            || libc::sendto(
                fd,
                request.as_ptr().cast(),
                request.len(),
                0,
                (&raw const peer).cast(),
                len,
            ) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let mut buffer = vec![0u8; 65536];
    loop {
        let count = unsafe {
            libc::recvfrom(
                fd,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_TRUNC,
                (&raw mut peer).cast(),
                &mut len,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0
            || count as usize > buffer.len()
            || len as usize != size_of::<libc::sockaddr_nl>()
        {
            return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
        }
        if peer.nl_pid == 0 && messages(inv, lan, index, &buffer[..count as usize])? {
            return Ok(());
        }
    }
}

fn local(inv: &mut Inventory, lan: &str) -> io::Result<()> {
    let channel = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
    let mut request: libc::ifreq = unsafe { zeroed() };
    for (out, b) in request.ifr_name.iter_mut().zip(lan.bytes()) {
        *out = b as libc::c_char;
    }
    // 仅在 ioctl 成功后读取与请求匹配的 union 字段.
    let mac = unsafe {
        if libc::ioctl(channel.as_raw_fd(), libc::SIOCGIFHWADDR as _, &mut request) < 0 {
            return Err(io::Error::last_os_error());
        }
        mac_string(&request.ifr_ifru.ifru_hwaddr.sa_data.map(|c| c as u8)[..6])
    };
    let mut ips = Vec::new();
    unsafe {
        if libc::ioctl(channel.as_raw_fd(), libc::SIOCGIFADDR as _, &mut request) < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EADDRNOTAVAIL) {
                return Err(e);
            }
        } else {
            let addr = request.ifr_ifru.ifru_addr.sa_data;
            ips.push(IpAddr::V4(Ipv4Addr::new(
                addr[2] as u8,
                addr[3] as u8,
                addr[4] as u8,
                addr[5] as u8,
            )));
        }
    }
    match fs::read_to_string("/proc/net/if_inet6") {
        Ok(data) => {
            for line in data.lines() {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() == 6
                    && parts[5] == lan
                    && u32::from_str_radix(parts[4], 16).map_err(|_| malformed())? & 0x48 == 0
                {
                    ips.push(IpAddr::V6(Ipv6Addr::from(
                        u128::from_str_radix(parts[0], 16).map_err(|_| malformed())?,
                    )));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    inv.add_local(lan, &mac, host.trim_end(), ips);
    Ok(())
}

pub fn load(inv: &mut Inventory, lan: &str) -> io::Result<()> {
    let name = CString::new(lan)?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    // 内核可能在 dump 过程中移除接口, 只提交完整的观察结果.
    let mut next = inv.clone();
    neighbors(&mut next, lan, index)?;
    local(&mut next, lan)?;
    *inv = next;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn msg(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 16];
        data[..4].copy_from_slice(&(16 + payload.len() as u32).to_ne_bytes());
        data[4..6].copy_from_slice(&kind.to_ne_bytes());
        data[8..12].copy_from_slice(&1u32.to_ne_bytes());
        data.extend_from_slice(payload);
        data
    }

    fn ipv4_neighbor() -> Vec<u8> {
        let mut n = vec![0; 12];
        n[0] = libc::AF_INET as u8;
        n[4..8].copy_from_slice(&3u32.to_ne_bytes());
        n[8..10].copy_from_slice(&2u16.to_ne_bytes());
        for (kind, value) in [(1u16, &[192, 0, 2, 7][..]), (2, &[2, 0, 0, 0, 0, 7])] {
            n.extend_from_slice(&(4 + value.len() as u16).to_ne_bytes());
            n.extend_from_slice(&kind.to_ne_bytes());
            n.extend_from_slice(value);
            n.resize(n.len().next_multiple_of(4), 0);
        }
        msg(28, &n)
    }

    #[test]
    fn dump_uses_the_requested_interface_and_waits_for_done() {
        let data = ipv4_neighbor();
        let mut inv = Inventory::default();
        assert!(!messages(&mut inv, "lan", 2, &data).unwrap());
        assert!(inv.devices.is_empty());
        assert!(!messages(&mut inv, "lan", 3, &data).unwrap());
        assert!(messages(&mut inv, "lan", 3, &msg(3, &[0; 4])).unwrap());
        let key = ("lan".into(), "192.0.2.7".parse().unwrap());
        assert_eq!(
            inv.bindings[&key].device_id.as_deref(),
            Some("020000000007")
        );
    }

    #[test]
    fn interrupted_truncated_and_failed_dumps_are_errors() {
        let mut intr = ipv4_neighbor();
        intr[6..8].copy_from_slice(&0x10u16.to_ne_bytes());
        let mut bad_attr = ipv4_neighbor();
        bad_attr[28..30].copy_from_slice(&2u16.to_ne_bytes());
        for data in [
            vec![0; 12],
            msg(28, &[0; 8]),
            msg(3, &(-5i32).to_ne_bytes()),
            msg(4, &[]),
            msg(2, &[]),
            intr,
            bad_attr,
            ipv4_neighbor()[..39].to_vec(),
        ] {
            assert!(messages(&mut Inventory::default(), "lan", 3, &data).is_err());
        }
    }
}
