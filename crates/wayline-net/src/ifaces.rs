//! Network interface discovery (`rtnetlink`) and device binding (`SO_BINDTODEVICE`).
//!
//! REQ: DNS-001 (ADR-236). All parsing and socket binding here is safe Rust; the Linux netlink
//! socket syscall lives in `sys::netlink_dump` alongside the neighbor-table dumper.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};

use crate::neigh::Chunk;

const NLMSG_HDRLEN: usize = 16;
const IFINFOMSG_LEN: usize = 16;
const IFADDRMSG_LEN: usize = 8;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;
const IFLA_IFNAME: u16 = 3;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;
const IFF_UP: u32 = 0x1;
const IFF_LOOPBACK: u32 = 0x8;

/// One host network interface and its currently assigned addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub name: String,
    pub up: bool,
    pub loopback: bool,
    pub addrs: Vec<IpAddr>,
}

/// REQ: DNS-001 (ADR-236) — binds `sock` to `interface` (`SO_BINDTODEVICE` on Linux) before
/// `bind()`. No-op when `interface` is `None`.
pub(crate) fn bind_device(sock: &Socket, interface: Option<&str>) -> io::Result<()> {
    let Some(iface) = interface else {
        return Ok(());
    };
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    {
        sock.bind_device(Some(iface.as_bytes())).map_err(|e| {
            let msg = match e.raw_os_error() {
                Some(libc::ENODEV) => format!("interface `{iface}` does not exist ({e})"),
                Some(libc::EPERM | libc::EACCES) => format!(
                    "cannot bind to interface `{iface}` ({e}); Linux 5.7+ allows unprivileged SO_BINDTODEVICE on non-VRF interfaces, older kernels or VRFs require CAP_NET_RAW"
                ),
                _ => format!("cannot bind to interface `{iface}` ({e})"),
            };
            io::Error::new(e.kind(), msg)
        })
    }
    #[cfg(not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))]
    {
        let _ = sock;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("binding to network interface `{iface}` is only supported on Linux"),
        ))
    }
}

/// REQ: DNS-001, DNS-004 (ADR-236) — binds a QUIC server endpoint (`doq` / `doh3`), optionally
/// restricted to one network interface. When `interface` is `None`, delegates directly to
/// `quinn::Endpoint::server` so default dual-stack wildcard behavior is unchanged.
pub(crate) fn bind_quic_endpoint(
    server: quinn::ServerConfig,
    addr: SocketAddr,
    interface: Option<&str>,
) -> io::Result<quinn::Endpoint> {
    let Some(iface) = interface else {
        return quinn::Endpoint::server(server, addr);
    };
    let sock = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        sock.set_only_v6(true)?;
    }
    sock.set_reuse_address(true)?;
    bind_device(&sock, Some(iface))?;
    sock.bind(&addr.into())?;
    let runtime = quinn::default_runtime()
        .ok_or_else(|| io::Error::other("no async runtime available for QUIC listener"))?;
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server),
        sock.into(),
        runtime,
    )
}

/// REQ: DNS-001 (ADR-236) — discovers this host's network interfaces and their IPv4/IPv6 addresses.
///
/// On Linux this reads the kernel's link and address tables over unprivileged `rtnetlink`
/// (`RTM_GETLINK` + `RTM_GETADDR`), so it works inside minimal containers without `/sys` or
/// `/proc`. Returns non-loopback UP interfaces first, then non-loopback DOWN, then loopback.
pub fn interfaces() -> io::Result<Vec<NetworkInterface>> {
    #[cfg(target_os = "linux")]
    {
        let mut by_index: BTreeMap<u32, NetworkInterface> = BTreeMap::new();
        let link_req = link_dump_request(1);
        crate::sys::netlink_dump(&link_req, |chunk| parse_links(chunk, &mut by_index))?;
        let addr_req = addr_dump_request(2);
        crate::sys::netlink_dump(&addr_req, |chunk| parse_addrs(chunk, &mut by_index))?;
        let mut out: Vec<NetworkInterface> = by_index
            .into_values()
            .filter(|i| !i.name.is_empty())
            .collect();
        for iface in &mut out {
            iface.addrs.sort_by_key(|ip| (ip.is_ipv6(), *ip));
            iface.addrs.dedup();
        }
        out.sort_by(|a, b| {
            (a.loopback, !a.up, a.name.as_str()).cmp(&(b.loopback, !b.up, b.name.as_str()))
        });
        Ok(out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Vec::new())
    }
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

#[cfg(any(target_os = "linux", test))]
fn link_dump_request(seq: u32) -> [u8; NLMSG_HDRLEN + IFINFOMSG_LEN] {
    let mut m = [0u8; NLMSG_HDRLEN + IFINFOMSG_LEN];
    #[allow(clippy::cast_possible_truncation)] // 32 bytes
    let len = m.len() as u32;
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&RTM_GETLINK.to_ne_bytes());
    m[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m
}

#[cfg(any(target_os = "linux", test))]
fn addr_dump_request(seq: u32) -> [u8; NLMSG_HDRLEN + IFADDRMSG_LEN] {
    let mut m = [0u8; NLMSG_HDRLEN + IFADDRMSG_LEN];
    #[allow(clippy::cast_possible_truncation)] // 24 bytes
    let len = m.len() as u32;
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&RTM_GETADDR.to_ne_bytes());
    m[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m
}

fn walk_netlink(buf: &[u8], mut handle: impl FnMut(u16, &[u8])) -> io::Result<Chunk> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed netlink message");
    let mut off = 0;
    while off + NLMSG_HDRLEN <= buf.len() {
        let len = u32_at(buf, off).ok_or_else(bad)? as usize;
        let kind = u16_at(buf, off + 4).ok_or_else(bad)?;
        if len < NLMSG_HDRLEN || len > buf.len() - off {
            return Err(bad());
        }
        let msg = &buf[off..off + len];
        match kind {
            NLMSG_DONE => return Ok(Chunk::Done),
            NLMSG_ERROR => {
                let code = msg
                    .get(NLMSG_HDRLEN..NLMSG_HDRLEN + 4)
                    .and_then(|b| b.try_into().ok())
                    .map_or(0, i32::from_ne_bytes);
                if code != 0 {
                    return Err(io::Error::from_raw_os_error(code.wrapping_neg()));
                }
            }
            _ => handle(kind, &msg[NLMSG_HDRLEN..]),
        }
        let step = len.checked_add(3).ok_or_else(bad)? & !3;
        off = off.checked_add(step).ok_or_else(bad)?;
    }
    Ok(Chunk::More)
}

#[cfg(any(target_os = "linux", test))]
fn parse_links(buf: &[u8], out: &mut BTreeMap<u32, NetworkInterface>) -> io::Result<Chunk> {
    walk_netlink(buf, |kind, body| {
        if kind != RTM_NEWLINK || body.len() < IFINFOMSG_LEN {
            return;
        }
        let Some(index) = u32_at(body, 4) else {
            return;
        };
        let Some(flags) = u32_at(body, 8) else {
            return;
        };
        let mut off = IFINFOMSG_LEN;
        let mut name = None;
        while off + 4 <= body.len() {
            let (Some(alen), Some(atype)) = (u16_at(body, off), u16_at(body, off + 2)) else {
                break;
            };
            let alen = usize::from(alen);
            if alen < 4 || off + alen > body.len() {
                break;
            }
            if atype == IFLA_IFNAME {
                let raw = &body[off + 4..off + alen];
                let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
                if let Ok(s) = std::str::from_utf8(trimmed)
                    && !s.is_empty()
                {
                    name = Some(s.to_owned());
                }
                break;
            }
            off += (alen + 3) & !3;
        }
        if let Some(name) = name {
            out.insert(
                index,
                NetworkInterface {
                    name,
                    up: flags & IFF_UP != 0,
                    loopback: flags & IFF_LOOPBACK != 0,
                    addrs: Vec::new(),
                },
            );
        }
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_addrs(buf: &[u8], out: &mut BTreeMap<u32, NetworkInterface>) -> io::Result<Chunk> {
    walk_netlink(buf, |kind, body| {
        if kind != RTM_NEWADDR || body.len() < IFADDRMSG_LEN {
            return;
        }
        let family = body[0];
        let Some(index) = u32_at(body, 4) else {
            return;
        };
        let mut off = IFADDRMSG_LEN;
        let mut local = None;
        let mut address = None;
        while off + 4 <= body.len() {
            let (Some(alen), Some(atype)) = (u16_at(body, off), u16_at(body, off + 2)) else {
                break;
            };
            let alen = usize::from(alen);
            if alen < 4 || off + alen > body.len() {
                break;
            }
            let data = &body[off + 4..off + alen];
            let parsed = match (family, data.len()) {
                (AF_INET, 4) => Some(IpAddr::V4(Ipv4Addr::new(
                    data[0], data[1], data[2], data[3],
                ))),
                (AF_INET6, 16) => data
                    .try_into()
                    .ok()
                    .map(|o: [u8; 16]| IpAddr::V6(Ipv6Addr::from(o))),
                _ => None,
            };
            if let Some(ip) = parsed {
                match atype {
                    IFA_LOCAL => local = Some(ip),
                    IFA_ADDRESS => address = Some(ip),
                    _ => {}
                }
            }
            off += (alen + 3) & !3;
        }
        if let Some(ip) = local.or(address)
            && let Some(iface) = out.get_mut(&index)
        {
            iface.addrs.push(ip);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: DNS-001 (ADR-236) — interface discovery works on Linux without elevated privileges and
    /// includes the loopback interface with its address.
    #[cfg(target_os = "linux")]
    #[test]
    fn dns_001_discover_host_interfaces() {
        let list = interfaces().unwrap();
        let lo = list
            .iter()
            .find(|i| i.loopback)
            .expect("expected loopback interface");
        assert_eq!(lo.name, "lo");
        assert!(lo.up);
        assert!(
            lo.addrs.iter().any(IpAddr::is_loopback),
            "expected loopback IP on lo: {:?}",
            lo.addrs
        );
    }

    /// REQ: DNS-001 (ADR-236) — binding a UDP and TCP socket to `lo` succeeds (unprivileged on
    /// Linux 5.7+), and binding to a nonexistent interface fails with a clear message.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dns_001_bind_to_loopback_interface_and_reject_missing() {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        let err = bind_device(&sock, Some("tt_no_such_if0")).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "expected clear ENODEV message, got: {err}"
        );

        let tcp_err =
            crate::tcp::listen("0.0.0.0:0".parse().unwrap(), Some("tt_no_such_if0")).unwrap_err();
        assert!(
            tcp_err.to_string().contains("does not exist"),
            "expected clear ENODEV message, got: {tcp_err}"
        );

        // Unprivileged SO_BINDTODEVICE on `lo` works on Linux >= 5.7.
        match crate::tcp::listen("127.0.0.1:0".parse().unwrap(), Some("lo")) {
            Ok(listener) => {
                assert!(listener.local_addr().unwrap().ip().is_loopback());
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // Linux < 5.7 without CAP_NET_RAW: verify actionable error text.
                assert!(
                    e.to_string().contains("CAP_NET_RAW"),
                    "unexpected permission error: {e}"
                );
            }
            Err(e) => panic!("unexpected error binding to lo: {e}"),
        }
    }

    /// REQ: DNS-001 (ADR-236) — netlink link/addr parsing handles normal frames, `IFA_LOCAL`
    /// preference over `IFA_ADDRESS` (point-to-point interfaces), and rejects truncated/overflowing
    /// frames cleanly without panicking.
    #[test]
    fn dns_001_netlink_link_addr_parsing_and_malformed_frames() {
        let mut link_msg = Vec::new();
        let name = b"wg0\0";
        let attr_len: u16 = 4 + 4;
        let total_len: u32 = 16 + 16 + u32::from(attr_len);
        link_msg.extend_from_slice(&total_len.to_ne_bytes());
        link_msg.extend_from_slice(&RTM_NEWLINK.to_ne_bytes());
        link_msg.extend_from_slice(&0u16.to_ne_bytes());
        link_msg.extend_from_slice(&1u32.to_ne_bytes());
        link_msg.extend_from_slice(&0u32.to_ne_bytes());
        // ifinfomsg: family/pad/type (4), index=7 (4), flags=IFF_UP (4), change (4)
        link_msg.extend_from_slice(&0u32.to_ne_bytes());
        link_msg.extend_from_slice(&7u32.to_ne_bytes());
        link_msg.extend_from_slice(&IFF_UP.to_ne_bytes());
        link_msg.extend_from_slice(&0u32.to_ne_bytes());
        // IFLA_IFNAME
        link_msg.extend_from_slice(&attr_len.to_ne_bytes());
        link_msg.extend_from_slice(&IFLA_IFNAME.to_ne_bytes());
        link_msg.extend_from_slice(name);

        let mut map = BTreeMap::new();
        assert_eq!(parse_links(&link_msg, &mut map).unwrap(), Chunk::More);
        assert_eq!(map.get(&7).unwrap().name, "wg0");
        assert!(map.get(&7).unwrap().up);
        assert!(!map.get(&7).unwrap().loopback);

        // RTM_NEWADDR with both IFA_ADDRESS (peer) and IFA_LOCAL (local) prefers IFA_LOCAL.
        let mut addr_msg = Vec::new();
        let atotal: u32 = 16 + 8 + 8 + 8;
        addr_msg.extend_from_slice(&atotal.to_ne_bytes());
        addr_msg.extend_from_slice(&RTM_NEWADDR.to_ne_bytes());
        addr_msg.extend_from_slice(&0u16.to_ne_bytes());
        addr_msg.extend_from_slice(&2u32.to_ne_bytes());
        addr_msg.extend_from_slice(&0u32.to_ne_bytes());
        addr_msg.extend_from_slice(&[AF_INET, 32, 0, 0]);
        addr_msg.extend_from_slice(&7u32.to_ne_bytes());
        addr_msg.extend_from_slice(&8u16.to_ne_bytes());
        addr_msg.extend_from_slice(&IFA_ADDRESS.to_ne_bytes());
        addr_msg.extend_from_slice(&[10, 0, 0, 2]);
        addr_msg.extend_from_slice(&8u16.to_ne_bytes());
        addr_msg.extend_from_slice(&IFA_LOCAL.to_ne_bytes());
        addr_msg.extend_from_slice(&[10, 0, 0, 1]);
        assert_eq!(parse_addrs(&addr_msg, &mut map).unwrap(), Chunk::More);
        assert_eq!(
            map.get(&7).unwrap().addrs,
            vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]
        );

        // Truncated / overflowing header lengths fail cleanly with InvalidData.
        let mut bad_len = [0u8; 16];
        bad_len[0..4].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(
            parse_links(&bad_len, &mut map).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
