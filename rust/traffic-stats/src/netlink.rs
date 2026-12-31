//! 直接读取 Linux 邻居表和接口信息, 避免对 ip 命令及其输出格式的依赖.
use crate::discovery::Inventory;
use std::{
    collections::{BTreeMap, BTreeSet},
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

fn attribute<'a>(data: &mut &'a [u8]) -> io::Result<(u16, &'a [u8])> {
    if data.len() < 4 {
        return Err(malformed());
    }
    let kind = u16_at(data, 2);
    let len = usize::from(u16_at(data, 0));
    Ok((kind, split(data, len, 4)?))
}

fn ip_address(family: i32, payload: &[u8]) -> io::Result<IpAddr> {
    match family {
        libc::AF_INET => {
            Ok(Ipv4Addr::from(<[u8; 4]>::try_from(payload).map_err(|_| malformed())?).into())
        }
        libc::AF_INET6 => {
            Ok(Ipv6Addr::from(<[u8; 16]>::try_from(payload).map_err(|_| malformed())?).into())
        }
        _ => Err(malformed()),
    }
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
        let (kind, payload) = attribute(&mut attrs)?;
        match kind {
            1 => ip = Some(ip_address(family, payload)?),
            2 if payload.len() == 6 => mac = Some(mac_string(payload)),
            _ => (),
        }
    }
    if let (Some(ip), Some(mac)) = (ip, mac) {
        inv.neighbor(lan, ip, &mac, state);
    }
    Ok(())
}

fn messages(
    mut data: &[u8],
    mut visit: impl FnMut(u16, &[u8]) -> io::Result<()>,
) -> io::Result<bool> {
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
            _ => visit(kind, msg)?,
        }
    }
    Ok(false)
}

fn dump(
    kind: u16,
    header: &[u8],
    mut visit: impl FnMut(u16, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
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
    let size = 16 + header.len();
    let mut request = vec![0u8; size];
    request[..4].copy_from_slice(&(size as u32).to_ne_bytes());
    request[4..6].copy_from_slice(&kind.to_ne_bytes());
    request[6..8].copy_from_slice(&0x301u16.to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[16..].copy_from_slice(header);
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
        if peer.nl_pid == 0 && messages(&buffer[..count as usize], &mut visit)? {
            return Ok(());
        }
    }
}

fn neighbors(inv: &mut Inventory, lan: &str, index: u32) -> io::Result<()> {
    let mut header = [0u8; 12];
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    dump(libc::RTM_GETNEIGH, &header, |kind, msg| {
        if kind == libc::RTM_NEWNEIGH {
            neighbor(inv, lan, index, msg)?;
        }
        Ok(())
    })
}

fn address(msg: &[u8], lans: &[u32]) -> io::Result<Option<(IpAddr, u8)>> {
    if msg.len() < 8 {
        return Err(malformed());
    }
    let family = i32::from(msg[0]);
    let bits = match family {
        libc::AF_INET => 32,
        libc::AF_INET6 => 128,
        _ => return Ok(None),
    };
    if msg[1] > bits {
        return Err(malformed());
    }
    // 仅排除选中 LAN 的整个子网. 其他接口只排除本机地址, 避免把 WAN 网关或隧道对端当成本机.
    let prefix = if msg[1] != 0 && lans.contains(&u32_at(msg, 4)) {
        msg[1]
    } else {
        bits
    };
    let mut attrs = &msg[8..];
    let (mut peer, mut local) = (None, None);
    while !attrs.is_empty() {
        // 点对点链路的 IFA_ADDRESS 是对端地址, 优先使用 IFA_LOCAL.
        match attribute(&mut attrs)? {
            (1, raw) => peer = Some(ip_address(family, raw)?),
            (2, raw) => local = Some(ip_address(family, raw)?),
            _ => (),
        }
    }
    Ok(local.or(peer).map(|ip| (ip, prefix)))
}

pub fn networks(lans: &[String]) -> io::Result<BTreeSet<(IpAddr, u8)>> {
    let mut indexes = Vec::new();
    for lan in lans {
        let name = CString::new(lan.as_str())?;
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if index != 0 {
            indexes.push(index);
        }
    }
    let mut result = BTreeSet::new();
    dump(libc::RTM_GETADDR, &[0; 8], |kind, msg| {
        if kind == libc::RTM_NEWADDR {
            if let Some(network) = address(msg, &indexes)? {
                result.insert(network);
            }
        }
        Ok(())
    })?;
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub index: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

fn link<'a>(msg: &'a [u8], wans: &[String]) -> io::Result<Option<(&'a str, Link)>> {
    if msg.len() < 16 {
        return Err(malformed());
    }
    let mut attrs = &msg[16..];
    let (mut name, mut stats) = (None, None);
    while !attrs.is_empty() {
        match attribute(&mut attrs)? {
            (3, raw) => {
                name = raw
                    .strip_suffix(&[0])
                    .and_then(|v| std::str::from_utf8(v).ok())
            }
            (23, raw) => stats = Some(raw),
            _ => (),
        }
    }
    let Some(name) = name.filter(|name| wans.iter().any(|v| v == name)) else {
        return Ok(None);
    };
    // IFLA_STATS64 的前四项自 Linux 引入此 ABI 起顺序固定. 不回退到容易回绕的 32 位计数.
    let Some(stats) = stats else { return Ok(None) };
    let index = u32_at(msg, 4);
    if stats.len() < 32 || index == 0 {
        return Err(malformed());
    }
    let read = |i| u64::from_ne_bytes(stats[i..i + 8].try_into().unwrap());
    Ok(Some((
        name,
        Link {
            index,
            rx_packets: read(0),
            tx_packets: read(8),
            rx_bytes: read(16),
            tx_bytes: read(24),
        },
    )))
}

pub fn links(wans: &[String]) -> io::Result<BTreeMap<String, Link>> {
    let mut result = BTreeMap::new();
    dump(libc::RTM_GETLINK, &[0; 16], |kind, msg| {
        if kind == libc::RTM_NEWLINK {
            if let Some((name, stats)) = link(msg, wans)? {
                if result.insert(name.to_owned(), stats).is_some() {
                    return Err(malformed());
                }
            }
        }
        Ok(())
    })?;
    Ok(result)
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

    fn observe(inv: &mut Inventory, index: u32, data: &[u8]) -> io::Result<bool> {
        messages(data, |kind, msg| {
            assert_eq!(kind, libc::RTM_NEWNEIGH);
            neighbor(inv, "lan", index, msg)
        })
    }

    fn msg(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 16];
        data[..4].copy_from_slice(&(16 + payload.len() as u32).to_ne_bytes());
        data[4..6].copy_from_slice(&kind.to_ne_bytes());
        data[8..12].copy_from_slice(&1u32.to_ne_bytes());
        data.extend_from_slice(payload);
        data
    }

    fn attr(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
        message.extend_from_slice(&(4 + value.len() as u16).to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(value);
        message.resize(message.len().next_multiple_of(4), 0);
    }

    fn ipv4_neighbor() -> Vec<u8> {
        let mut n = vec![0; 12];
        n[0] = libc::AF_INET as u8;
        n[4..8].copy_from_slice(&3u32.to_ne_bytes());
        n[8..10].copy_from_slice(&2u16.to_ne_bytes());
        attr(&mut n, 1, &[192, 0, 2, 7]);
        attr(&mut n, 2, &[2, 0, 0, 0, 0, 7]);
        msg(28, &n)
    }

    #[test]
    fn link_requires_full_width_stats_on_a_selected_interface() {
        let mut data = vec![0; 16];
        data[4..8].copy_from_slice(&7u32.to_ne_bytes());
        attr(&mut data, 3, b"pppoe-wan\0");
        attr(&mut data, 7, &[0; 32]);
        let selected = ["pppoe-wan".into()];
        assert_eq!(link(&data, &selected).unwrap(), None);
        let mut truncated = data.clone();
        attr(&mut truncated, 23, &[0; 31]);
        assert!(link(&truncated, &selected).is_err());
        let stats = [1, 2, 1u64 << 40, u64::MAX].map(u64::to_ne_bytes);
        attr(&mut data, 23, stats.as_flattened());
        assert_eq!(link(&data, &["eth0".into()]).unwrap(), None);
        assert_eq!(
            link(&data, &selected).unwrap(),
            Some((
                "pppoe-wan",
                Link {
                    index: 7,
                    rx_packets: 1,
                    tx_packets: 2,
                    rx_bytes: 1 << 40,
                    tx_bytes: u64::MAX,
                }
            ))
        );
    }

    #[test]
    fn only_lans_contribute_prefixes_and_point_to_point_peers_stay_remote() {
        let mut a = vec![libc::AF_INET as u8, 24, 0, 0];
        a.extend_from_slice(&3u32.to_ne_bytes());
        attr(&mut a, 1, &[203, 0, 113, 2]);
        attr(&mut a, 2, &[203, 0, 113, 1]);
        let local: IpAddr = "203.0.113.1".parse().unwrap();
        assert_eq!(address(&a, &[3]).unwrap(), Some((local, 24)));
        assert_eq!(address(&a, &[4]).unwrap(), Some((local, 32)));
        let mut b = vec![libc::AF_INET6 as u8, 64, 0, 0];
        b.extend_from_slice(&5u32.to_ne_bytes());
        let v6: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
        attr(&mut b, 1, &v6.octets());
        assert_eq!(address(&b, &[5]).unwrap(), Some((v6.into(), 64)));
        assert_eq!(address(&b, &[]).unwrap(), Some((v6.into(), 128)));
        b[1] = 129;
        assert!(address(&b, &[5]).is_err());
    }

    #[test]
    fn dump_uses_the_requested_interface_and_waits_for_done() {
        let data = ipv4_neighbor();
        let mut inv = Inventory::default();
        assert!(!observe(&mut inv, 2, &data).unwrap());
        assert!(inv.devices.is_empty());
        assert!(!observe(&mut inv, 3, &data).unwrap());
        assert!(observe(&mut inv, 3, &msg(3, &[0; 4])).unwrap());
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
            assert!(observe(&mut Inventory::default(), 3, &data).is_err());
        }
    }
}
