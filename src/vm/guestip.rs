//! The guest's IPv4 address: fixed for user networking, looked up by MAC in
//! dnsmasq leases and the ARP table for tap networking.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::config::{normalize_mac, parse_mac, NetworkType, VmConfig};
use super::process::USER_NET_GUEST_IP;

/// Where a dnsmasq serving the bridge may keep its leases.
pub(crate) const DNSMASQ_LEASE_GLOBS: [&str; 4] = [
    "/var/lib/misc/dnsmasq.leases",
    "/var/lib/dnsmasq/*.leases",
    "/var/lib/libvirt/dnsmasq/*.leases",
    // root-only by default
    "/var/lib/NetworkManager/dnsmasq-*.leases",
];

/// How the lease globs are expanded: like Go's `filepath.Glob`, a `*` does
/// not cross a `/`, and a leading dot is nothing special.
pub(crate) const GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// The guest's IPv4 address, or `None` if it is not (yet) known.
///
/// User networking always yields [`USER_NET_GUEST_IP`]. For tap networking
/// the address is assigned by whatever DHCP server sits on the bridge, so it
/// is looked up by the VM's MAC: first in local dnsmasq lease files, then in
/// the host's ARP table (which only has an entry once the host and guest
/// have exchanged traffic). Whether the VM runs is the caller's business.
pub fn guest_ip(cfg: &VmConfig) -> Option<String> {
    match cfg.network.kind {
        NetworkType::User => Some(USER_NET_GUEST_IP.to_string()),
        NetworkType::Tap => {
            let mac = normalize_mac(&cfg.network.mac)?;
            lease_ip(&mac).or_else(|| arp_ip(&mac))
        }
        NetworkType::None => None,
    }
}

/// Searches the dnsmasq lease files (`expiry mac ip hostname client-id`).
pub(crate) fn lease_ip(mac: &str) -> Option<String> {
    DNSMASQ_LEASE_GLOBS
        .iter()
        .filter_map(|pattern| glob::glob_with(pattern, GLOB_OPTIONS).ok())
        .flatten()
        .filter_map(Result::ok)
        .find_map(|path| scan_for_mac(&path, mac, 1, 2))
}

/// The hostname the guest sent with its DHCP request, by MAC: it is what
/// the bridge's dnsmasq registers in DNS, so it is what other VMs can
/// resolve. `None` without a lease, or when the guest sent no name (dnsmasq
/// writes `*`).
pub(crate) fn lease_hostname(mac: &str) -> Option<String> {
    lease_hostname_from(DNSMASQ_LEASE_GLOBS.iter().copied(), mac)
}

/// [`lease_hostname`] over the given globs, the way [`lease_ip`] searches
/// [`DNSMASQ_LEASE_GLOBS`]: tests point it at scratch files.
pub(crate) fn lease_hostname_from<'a>(
    globs: impl IntoIterator<Item = &'a str>,
    mac: &str,
) -> Option<String> {
    globs
        .into_iter()
        .filter_map(|pattern| glob::glob_with(pattern, GLOB_OPTIONS).ok())
        .flatten()
        .filter_map(Result::ok)
        .find_map(|path| hostname_for_mac(&path, mac))
}

/// The hostname field of the first lease line with the MAC that carries a
/// name; `*` (the guest sent none) reads on to the next line, like an
/// address that is no IPv4 one.
fn hostname_for_mac(path: &Path, mac: &str) -> Option<String> {
    let want = parse_mac(mac)?;
    let file = File::open(path).ok()?;
    for line in BufReader::new(file).split(b'\n') {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        let Some((hw, host)) = fields(&line, 1, 3) else {
            continue;
        };
        if parse_mac(hw) != Some(want) {
            continue;
        }
        if is_hostname(host) {
            return Some(host.to_string());
        }
    }
    None
}

/// Whether `s` is a name dnsmasq would answer for: not the `*` it writes
/// when a guest sends no hostname, not empty, and hostname characters only.
fn is_hostname(s: &str) -> bool {
    !s.is_empty()
        && s != "*"
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

/// The name the VM has on the bridge's DNS, for tap networking: the
/// hostname from its DHCP lease, with the domain the bridge's dnsmasq
/// serves when it serves one — `<hostname>.<domain>`, or the bare hostname
/// when it does not. NetworkManager keeps its lease file root-only, so when
/// there is no lease to read, the name is asked from the DNS on the bridge
/// directly: the PTR of the guest's address is the lease hostname with the
/// domain. `None` when neither has a name. The other network types have no
/// shared DNS to have a name on.
pub fn guest_fqdn(cfg: &VmConfig) -> Option<String> {
    if cfg.network.kind != NetworkType::Tap {
        return None;
    }
    let mac = normalize_mac(&cfg.network.mac)?;
    if let Some(host) = lease_hostname(&mac) {
        return Some(match super::bridge::dns_domain() {
            Some(domain) => format!("{host}.{domain}"),
            None => host,
        });
    }
    let ip = lease_ip(&mac).or_else(|| arp_ip(&mac))?;
    ptr_hostname(&ip)
}

/// The name the DNS on the bridge has for `ip`, from a PTR lookup, or
/// `None`. The bridge's own resolver is asked first — it serves the PTRs of
/// its DHCP leases — then the host's, for setups that route the bridge's
/// reverse zone there. A server that does not answer in time reads as one
/// without the name.
fn ptr_hostname(ip: &str) -> Option<String> {
    for server in dns_servers() {
        if let Some(name) = ptr_query(ip, &server) {
            return Some(name);
        }
    }
    None
}

/// Where to ask about a bridge guest's name: the bridge's host address,
/// then whatever `/etc/resolv.conf` asks, in that order.
fn dns_servers() -> Vec<IpAddr> {
    let bridge =
        bridge_address().or_else(|| format!("{}.1", super::bridge::BRIDGE_SUBNET).parse().ok());
    let resolv = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    dns_servers_from(bridge, &resolv)
}

fn bridge_address() -> Option<IpAddr> {
    let output = Command::new("ip")
        .args([
            "-4",
            "-o",
            "addr",
            "show",
            "dev",
            super::bridge::BRIDGE_NAME,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    bridge_address_from(&String::from_utf8_lossy(&output.stdout))
}

fn bridge_address_from(text: &str) -> Option<IpAddr> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        while let Some(field) = fields.next() {
            if field == "inet" {
                return fields.next()?.split('/').next()?.parse().ok();
            }
        }
        None
    })
}

fn dns_servers_from(bridge: Option<IpAddr>, resolv: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for server in bridge.into_iter().chain(nameservers_from(resolv)) {
        if !servers.contains(&server) {
            servers.push(server);
        }
    }
    servers
}

/// The `nameserver` entries of a resolv.conf, first mention first.
fn nameservers_from(text: &str) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::new();
    for rest in text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
    {
        if let Ok(ip) = rest.trim().parse() {
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}

/// One PTR question over UDP, with half a second for the answer. A reply
/// about another query in flight is read past; a server that answers
/// nothing, or with anything but a name, yields `None`.
fn ptr_query(ip: &str, server: &IpAddr) -> Option<String> {
    let (packet, id) = ptr_question(ip)?;
    let bind = match server {
        IpAddr::V4(_) => "0.0.0.0:0",
        IpAddr::V6(_) => "[::]:0",
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    socket.send_to(&packet, SocketAddr::new(*server, 53)).ok()?;
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut buf = [0u8; 512];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        socket.set_read_timeout(Some(left)).ok()?;
        let Ok((n, _)) = socket.recv_from(&mut buf) else {
            return None;
        };
        match parse_ptr_reply(&buf[..n], id) {
            PtrReply::Name(name) => return Some(name),
            // The server spoke: it has no name for the address.
            PtrReply::NoName => return None,
            // Not about this question: keep listening while there is time.
            PtrReply::Ignore => continue,
        }
    }
}

/// The PTR question for `ip` (`x.x.x.x.in-addr.arpa`) as wire bytes, with
/// its id: only an IPv4 address has one. The id changes with every
/// question, so a reply left over from an earlier one is not taken for
/// this one's.
fn ptr_question(ip: &str) -> Option<(Vec<u8>, u16)> {
    use std::sync::atomic::{AtomicU16, Ordering};
    static SEQ: AtomicU16 = AtomicU16::new(0);

    let octets: Vec<&str> = ip.split('.').collect();
    if octets.len() != 4 || octets.iter().any(|o| o.parse::<u8>().is_err()) {
        return None;
    }
    let id = u16::from_be_bytes([
        (std::process::id() % 0x100) as u8,
        (SEQ.fetch_add(1, Ordering::Relaxed) % 0x100) as u8,
    ]);
    let mut packet = Vec::with_capacity(40);
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // RD, one question
    let mut labels = octets;
    labels.reverse();
    labels.extend(["in-addr", "arpa"]);
    for label in labels {
        packet.push(u8::try_from(label.len()).ok()?);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&12u16.to_be_bytes()); // PTR
    packet.extend_from_slice(&1u16.to_be_bytes()); // IN
    Some((packet, id))
}

/// What a reply packet says about the PTR question.
#[derive(Debug, PartialEq, Eq)]
enum PtrReply {
    /// The name, without its trailing dot.
    Name(String),
    /// A well-formed answer with no name: NXDOMAIN, or no answers.
    NoName,
    /// Not an answer to this question: unreadable, or another id.
    Ignore,
}

/// Reads the first PTR answer of a reply with this id.
fn parse_ptr_reply(pkt: &[u8], id: u16) -> PtrReply {
    let Some((reply_id, rcode, answers)) = header(pkt) else {
        return PtrReply::Ignore;
    };
    if reply_id != id {
        return PtrReply::Ignore;
    }
    if rcode != 0 || answers == 0 {
        return PtrReply::NoName;
    }
    let mut pos = 12;
    if read_name(pkt, &mut pos).is_none() || pkt.len() < pos.saturating_add(4) {
        return PtrReply::Ignore;
    }
    pos += 4; // the question's type and class
    for _ in 0..answers {
        if read_name(pkt, &mut pos).is_none() || pkt.len() < pos.saturating_add(10) {
            return PtrReply::Ignore;
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let rdlen = u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]) as usize;
        pos += 10;
        if pkt.len() < pos.saturating_add(rdlen) {
            return PtrReply::Ignore;
        }
        if rtype == 12 {
            let mut rpos = pos;
            if let Some(name) = read_name(pkt, &mut rpos) {
                let name = name.trim_end_matches('.');
                if is_hostname(name) {
                    return PtrReply::Name(name.to_string());
                }
            }
        }
        pos += rdlen;
    }
    PtrReply::NoName
}

/// The reply's id, rcode and answer count, or `None` when too short to
/// have any.
fn header(pkt: &[u8]) -> Option<(u16, u8, u16)> {
    let b = pkt.first_chunk::<12>()?;
    Some((
        u16::from_be_bytes([b[0], b[1]]),
        b[3] & 0xF,
        u16::from_be_bytes([b[6], b[7]]),
    ))
}

/// Reads a domain name at `pos`, following the compression pointers a
/// reply names its records with, and leaves `pos` past the name in the
/// stream it started in. A name that is too long, or jumps too far, reads
/// as `None` rather than something wrong.
fn read_name(pkt: &[u8], pos: &mut usize) -> Option<String> {
    let (mut labels, mut jumped, mut after) = (Vec::new(), false, *pos);
    let (mut p, mut jumps, mut len) = (*pos, 0, 0);
    loop {
        let l = *pkt.get(p)? as usize;
        if l == 0 {
            *pos = if jumped { after } else { p + 1 };
            return Some(labels.join("."));
        }
        // A label is 1–63 bytes; 64–191 is nothing valid, and 192–255 a
        // compression pointer.
        if l & 0xC0 == 0xC0 {
            let target = ((l & 0x3F) << 8) | *pkt.get(p + 1)? as usize;
            if !jumped {
                after = p + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > 8 {
                return None;
            }
            p = target;
        } else if l <= 63 {
            if p + 1 + l > pkt.len() || len + l > 253 {
                return None;
            }
            len += l;
            labels.push(String::from_utf8_lossy(&pkt[p + 1..p + 1 + l]).into_owned());
            p += 1 + l;
        } else {
            return None;
        }
    }
}

/// Searches `/proc/net/arp` (`IP HWtype Flags HWaddress Mask Device`).
pub(crate) fn arp_ip(mac: &str) -> Option<String> {
    scan_for_mac(Path::new("/proc/net/arp"), mac, 3, 0)
}

/// The `ip_col` field of the first line of `path` whose `mac_col` field is
/// the MAC (compared case-insensitively, in canonical form), when it parses
/// as an IPv4 address. A file that cannot be opened or read, such as a
/// root-only lease file, yields `None` like one without the MAC.
pub(crate) fn scan_for_mac(
    path: &Path,
    mac: &str,
    mac_col: usize,
    ip_col: usize,
) -> Option<String> {
    let want = parse_mac(mac)?;
    let file = File::open(path).ok()?;
    for line in BufReader::new(file).split(b'\n') {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        let Some((hw, ip)) = fields(&line, mac_col, ip_col) else {
            continue;
        };
        if parse_mac(hw) != Some(want) {
            continue;
        }
        if let Some(ip) = parse_ipv4(ip) {
            return Some(ip.to_string());
        }
    }
    None
}

/// The `a`-th and `b`-th whitespace-separated fields of `line`, when it has
/// both.
fn fields(line: &str, a: usize, b: usize) -> Option<(&str, &str)> {
    let (mut fa, mut fb) = (None, None);
    for (i, field) in line.split_whitespace().enumerate() {
        if i == a {
            fa = Some(field);
        }
        if i == b {
            fb = Some(field);
        }
        if fa.is_some() && fb.is_some() {
            break;
        }
    }
    Some((fa?, fb?))
}

/// `s` as an IPv4 address, taking an IPv4-mapped IPv6 address too, the way
/// Go's `net.ParseIP(s).To4()` does; any other IPv6 address is not one.
fn parse_ipv4(s: &str) -> Option<Ipv4Addr> {
    match s.parse::<IpAddr>().ok()? {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn scan_for_mac_reads_dnsmasq_leases() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("dnsmasq.leases");
        fs::write(
            &leases,
            "1760000000 52:54:00:12:34:56 192.168.76.10 debian 01:52:54:00:12:34:56\n\
             1760000001 52:54:00:AB:CD:EF 192.168.76.11 * *\n\
             1760000002 52:54:00:00:00:03 fd00::3 v6only *\n\
             1760000003 52:54:00:00:00:04 ::ffff:192.168.76.14 mapped *\n\
             1760000004 52:54:00:12:34:56 192.168.76.99 stale *\n\
             duid 00:01:00:01:2b:aa:bb:cc:52:54:00:00:00:01\n",
        )
        .unwrap();
        // The first line with the MAC wins.
        assert_eq!(
            scan_for_mac(&leases, "52:54:00:12:34:56", 1, 2).as_deref(),
            Some("192.168.76.10")
        );
        // Case and notation do not matter, on either side.
        assert_eq!(
            scan_for_mac(&leases, "52-54-00-ab-cd-ef", 1, 2).as_deref(),
            Some("192.168.76.11")
        );
        assert_eq!(
            scan_for_mac(&leases, "5254.00AB.CDEF", 1, 2).as_deref(),
            Some("192.168.76.11")
        );
        // An IPv6 lease is no IPv4 address, but an IPv4-mapped one is.
        assert_eq!(scan_for_mac(&leases, "52:54:00:00:00:03", 1, 2), None);
        assert_eq!(
            scan_for_mac(&leases, "52:54:00:00:00:04", 1, 2).as_deref(),
            Some("192.168.76.14")
        );
        // Lines too short for the columns are skipped, not tripped over.
        assert_eq!(scan_for_mac(&leases, "00:01:00:01:2b:aa", 1, 2), None);
        assert_eq!(scan_for_mac(&leases, "52:54:00:99:99:99", 1, 2), None);
    }

    /// The hostname comes from the lease line, past `*` entries, and only
    /// when it is a name dnsmasq would answer for.
    #[test]
    fn lease_hostname_reads_dnsmasq_leases() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("dnsmasq.leases");
        fs::write(
            &leases,
            "1760000000 52:54:00:12:34:56 192.168.76.10 web-1 01:52:54:00:12:34:56\n\
             1760000001 52:54:00:AB:CD:EF 192.168.76.11 * *\n\
             1760000002 52:54:00:AB:CD:EF 192.168.76.11 ads-1 *\n\
             1760000003 52:54:00:00:00:05 192.168.76.12 bad/name *\n",
        )
        .unwrap();
        let g = leases.to_str().unwrap();
        assert_eq!(
            lease_hostname_from([g], "52:54:00:12:34:56").as_deref(),
            Some("web-1")
        );
        // A `*` line reads on to a later one with a name.
        assert_eq!(
            lease_hostname_from([g], "52:54:00:ab:cd:ef").as_deref(),
            Some("ads-1")
        );
        // A "name" that is not one is no hostname.
        assert_eq!(lease_hostname_from([g], "52:54:00:00:00:05"), None);
        // No lease, no hostname.
        assert_eq!(lease_hostname_from([g], "52:54:00:99:99:99"), None);
        assert_eq!(
            lease_hostname_from(
                [dir.path().join("missing.leases").to_str().unwrap()],
                "52:54:00:12:34:56"
            ),
            None
        );
    }

    #[test]
    fn guest_fqdn_by_network_type() {
        let mut cfg = VmConfig::default();
        for kind in [NetworkType::User, NetworkType::None] {
            cfg.network.kind = kind;
            assert_eq!(guest_fqdn(&cfg), None, "{kind:?} has no shared DNS");
        }
        // A tap VM whose MAC is not one has no lease to read.
        cfg.network.kind = NetworkType::Tap;
        cfg.network.mac = "nope".into();
        assert_eq!(guest_fqdn(&cfg), None);
    }

    /// Wire labels, in reverse, under in-addr.arpa — and no question for
    /// anything but an IPv4 address.
    #[test]
    fn ptr_question_is_the_reverse_name() {
        let (packet, id) = ptr_question("192.168.76.188").unwrap();
        assert_eq!(u16::from_be_bytes([packet[0], packet[1]]), id);
        assert_eq!(&packet[2..12], &[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        let (qtype, qclass) = (packet.len() - 4, packet.len() - 2);
        assert_eq!(&packet[qtype..qclass], &12u16.to_be_bytes());
        assert_eq!(&packet[qclass..], &1u16.to_be_bytes());
        let text = String::from_utf8_lossy(&packet[12..packet.len() - 5]).into_owned();
        let want = "\x03188\x0276\x03168\x03192\x07in-addr\x04arpa";
        assert!(text.starts_with(want), "{packet:?}");
        // The id changes with every question.
        assert_ne!(ptr_question("10.0.0.1").unwrap().1, id);
        assert!(ptr_question("fd00::1").is_none());
        assert!(ptr_question("1.2.3").is_none());
        assert!(ptr_question("1.2.3.999").is_none());
    }

    /// A reply is read the way a resolver reads one: names may be
    /// compressed anywhere, answers that are not PTRs are stepped over, and
    /// NXDOMAIN, a wrong id and garbage are each told apart.
    #[test]
    fn parse_ptr_reply_reads_dnsmasq_answers() {
        let (question, id) = ptr_question("192.168.76.188").unwrap();
        let name = |labels: &[&str]| {
            labels
                .iter()
                .flat_map(|l| {
                    let mut wire = vec![u8::try_from(l.len()).unwrap()];
                    wire.extend_from_slice(l.as_bytes());
                    wire
                })
                .collect::<Vec<u8>>()
        };
        // An answer: a name compressed to the question, then type, class,
        // ttl, rdlength and the PTR data.
        let ptr_answer = |rdata: &[u8]| {
            let mut a = vec![0xC0, 0x0C];
            a.extend(12u16.to_be_bytes()); // PTR
            a.extend(1u16.to_be_bytes()); // IN
            a.extend(0u32.to_be_bytes()); // ttl
            a.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
            a.extend_from_slice(rdata);
            a
        };
        let mut rdata = name(&["adscc", "vm", "ostrich"]);
        rdata.push(0);

        // The plain answer.
        let mut reply = question.clone();
        reply[3] |= 0x80; // response — parse does not check, but honest bytes
        reply[7] = 1; // one answer
        reply.extend(ptr_answer(&rdata));
        assert_eq!(
            parse_ptr_reply(&reply, id),
            PtrReply::Name("adscc.vm.ostrich".into())
        );

        // An A answer first is stepped over, the PTR after it is taken.
        let mut a_answer = vec![0xC0, 0x0C];
        a_answer.extend(1u16.to_be_bytes()); // A
        a_answer.extend(1u16.to_be_bytes());
        a_answer.extend(0u32.to_be_bytes());
        a_answer.extend(4u16.to_be_bytes());
        a_answer.extend([192, 168, 76, 188]);
        let mut two = question.clone();
        two[7] = 2;
        two.extend(a_answer);
        two.extend(ptr_answer(&rdata));
        assert_eq!(
            parse_ptr_reply(&two, id),
            PtrReply::Name("adscc.vm.ostrich".into())
        );

        // A compressed rdata: a pointer to the question's own name.
        let mut compressed = question.clone();
        compressed[7] = 1;
        compressed.extend(ptr_answer(&[0xC0, 0x0C]));
        assert_eq!(
            parse_ptr_reply(&compressed, id),
            PtrReply::Name("188.76.168.192.in-addr.arpa".into())
        );

        // NXDOMAIN, no answers, a wrong id, and cut-off bytes.
        let mut nxdomain = question.clone();
        nxdomain[3] = 0x80 | 3; // response, NXDOMAIN
        assert_eq!(parse_ptr_reply(&nxdomain, id), PtrReply::NoName);
        let mut empty = question.clone();
        empty[3] |= 0x80;
        assert_eq!(parse_ptr_reply(&empty, id), PtrReply::NoName);
        assert_eq!(
            parse_ptr_reply(&reply, id.wrapping_add(1)),
            PtrReply::Ignore
        );
        assert_eq!(
            parse_ptr_reply(&reply[..reply.len() - 3], id),
            PtrReply::Ignore
        );
        assert_eq!(parse_ptr_reply(&[], id), PtrReply::Ignore);
    }

    #[test]
    fn dns_servers_use_the_bridge_subnet_and_keep_resolver_order() {
        let resolv = "nameserver 127.0.0.53\nnameserver 192.168.100.1\nnameserver 1.1.1.1\n";
        assert_eq!(
            dns_servers_from(Some(IpAddr::from([192, 168, 100, 1])), resolv),
            [
                IpAddr::from([192, 168, 100, 1]),
                IpAddr::from([127, 0, 0, 53]),
                IpAddr::from([1, 1, 1, 1]),
            ]
        );
        assert_eq!(
            bridge_address_from(
                "2: br0    inet 192.168.100.1/24 brd 192.168.100.255 scope global br0\n"
            ),
            Some(IpAddr::from([192, 168, 100, 1]))
        );
        assert_eq!(
            bridge_address_from("2: br0    inet6 fe80::1/64 scope link\n"),
            None
        );
    }

    /// The resolv.conf entries, and nothing else.
    #[test]
    fn nameservers_come_from_resolv_conf() {
        let text = "# a comment\nsearch internal\nnameserver 127.0.0.1\n  nameserver   ::1\n\
                    nameserver not-an-ip\nnameserver 127.0.0.1\noptions edns0 trust-ad\n";
        assert_eq!(
            nameservers_from(text),
            [
                IpAddr::from([127, 0, 0, 1]),
                IpAddr::from(std::net::Ipv6Addr::LOCALHOST)
            ]
        );
        assert!(nameservers_from("nothing here").is_empty());
    }

    #[test]
    fn scan_for_mac_reads_the_arp_table() {
        let dir = tempfile::tempdir().unwrap();
        let arp = dir.path().join("arp");
        fs::write(
            &arp,
            "IP address       HW type     Flags       HW address            Mask     Device\n\
             192.168.76.10    0x1         0x2         52:54:00:12:34:56     *        br0\n\
             192.168.76.11    0x1         0x0         00:00:00:00:00:00     *        br0\n\
             10.0.0.1         0x1         0x2         AA:BB:CC:DD:EE:FF     *        eth0\n",
        )
        .unwrap();
        assert_eq!(
            scan_for_mac(&arp, "52:54:00:12:34:56", 3, 0).as_deref(),
            Some("192.168.76.10")
        );
        assert_eq!(
            scan_for_mac(&arp, "aa:bb:cc:dd:ee:ff", 3, 0).as_deref(),
            Some("10.0.0.1")
        );
        // The header's fourth field is "type", which is no MAC.
        assert_eq!(scan_for_mac(&arp, "52:54:00:00:00:01", 3, 0), None);
    }

    #[test]
    fn scan_for_mac_tolerates_what_it_cannot_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases");
        fs::write(&path, "1 52:54:00:12:34:56 192.168.76.10 x *\n").unwrap();
        // Columns past the end of every line.
        assert_eq!(scan_for_mac(&path, "52:54:00:12:34:56", 1, 7), None);
        assert_eq!(scan_for_mac(&path, "52:54:00:12:34:56", 9, 2), None);
        // A MAC that is not one.
        assert_eq!(scan_for_mac(&path, "nope", 1, 2), None);
        // A file that is not there, as a root-only lease file looks to a user.
        assert_eq!(
            scan_for_mac(&dir.path().join("missing"), "52:54:00:12:34:56", 1, 2),
            None
        );
        // Bytes that are not UTF-8 do not stop the scan.
        let mut data = b"1 52:54:00:00:00:09 192.168.76.9 h\xff\xfe *\n".to_vec();
        data.extend_from_slice(b"2 52:54:00:12:34:56 192.168.76.10 x *\n");
        fs::write(&path, data).unwrap();
        assert_eq!(
            scan_for_mac(&path, "52:54:00:12:34:56", 1, 2).as_deref(),
            Some("192.168.76.10")
        );
        assert_eq!(
            scan_for_mac(&path, "52:54:00:00:00:09", 1, 2).as_deref(),
            Some("192.168.76.9")
        );
    }

    #[test]
    fn guest_ip_by_network_type() {
        let mut cfg = VmConfig::default();
        cfg.network.kind = NetworkType::User;
        assert_eq!(guest_ip(&cfg).as_deref(), Some(USER_NET_GUEST_IP));
        cfg.network.kind = NetworkType::None;
        assert_eq!(guest_ip(&cfg), None);
        // A tap VM whose MAC is not one cannot be looked up.
        cfg.network.kind = NetworkType::Tap;
        cfg.network.mac = "nope".into();
        assert_eq!(guest_ip(&cfg), None);
    }

    #[test]
    fn lease_globs_are_the_go_ones_in_order() {
        assert_eq!(
            DNSMASQ_LEASE_GLOBS,
            [
                "/var/lib/misc/dnsmasq.leases",
                "/var/lib/dnsmasq/*.leases",
                "/var/lib/libvirt/dnsmasq/*.leases",
                "/var/lib/NetworkManager/dnsmasq-*.leases",
            ]
        );
    }
}
