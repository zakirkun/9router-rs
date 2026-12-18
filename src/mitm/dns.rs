//! Pure-Rust RFC 1035 UDP DNS A-record bypass resolver querying `8.8.8.8:53`
//! (fallback `1.1.1.1:53`) directly without reading `/etc/hosts`
//! (reference: `resolveTargetIP` in `src/mitm/server.js:76-88`).
//!
//! Prevents MITM self-loops when target domains are mapped to `127.0.0.1` in the
//! system hosts file.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::net::UdpSocket;

/// Default TTL matching `CACHE_TTL_MS = 5 * 60 * 1000` in `server.js`.
pub const DNS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const DNS_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_DNS_PACKET_SIZE: usize = 512;

/// Primary and fallback recursive resolvers bypassing `/etc/hosts`.
pub const DEFAULT_DNS_SERVERS: [SocketAddr; 2] = [
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
];

/// Errors produced by RFC 1035 packet codec or UDP DNS lookup.
#[derive(Debug, Error)]
pub enum DnsError {
    #[error("invalid hostname: {0}")]
    InvalidHostname(String),
    #[error("invalid DNS response packet: {0}")]
    InvalidPacket(String),
    #[error("DNS server returned error RCODE {0}")]
    ServerError(u8),
    #[error("no IPv4 A records found for {0}")]
    NoRecords(String),
    #[error("DNS lookup failed for {host}: {reason}")]
    LookupFailed { host: String, reason: String },
}

/// Pure-Rust DNS bypass resolver with 5-minute TTL cache.
pub struct BypassDnsResolver {
    servers: Vec<SocketAddr>,
    ttl: Duration,
    cache: Mutex<HashMap<String, (Ipv4Addr, Instant)>>,
}

impl Default for BypassDnsResolver {
    fn default() -> Self {
        Self::new(DEFAULT_DNS_SERVERS.to_vec(), DNS_CACHE_TTL)
    }
}

impl BypassDnsResolver {
    pub fn new(servers: Vec<SocketAddr>, ttl: Duration) -> Self {
        Self {
            servers,
            ttl,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Resolve `hostname` to an IPv4 address using external UDP DNS servers,
    /// bypassing `/etc/hosts` and caching results for `self.ttl`.
    pub async fn resolve_ipv4(&self, hostname: &str) -> Result<Ipv4Addr, DnsError> {
        let host = hostname.trim().trim_end_matches('.');
        if host.is_empty() {
            return Err(DnsError::InvalidHostname("empty hostname".into()));
        }

        // Literal IPv4 needs no DNS lookup
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return Ok(ip);
        }

        let key = host.to_ascii_lowercase();
        {
            if let Ok(guard) = self.cache.lock() {
                if let Some(&(ip, ts)) = guard.get(&key) {
                    if ts.elapsed() < self.ttl {
                        return Ok(ip);
                    }
                }
            }
        }

        let mut last_err: Option<String> = None;
        for &server in &self.servers {
            match query_udp_a_record(server, &key).await {
                Ok(ips) => {
                    if let Some(&first) = ips.first() {
                        if let Ok(mut guard) = self.cache.lock() {
                            guard.insert(key, (first, Instant::now()));
                        }
                        return Ok(first);
                    }
                    last_err = Some("empty answer section".to_string());
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
        }

        Err(DnsError::LookupFailed {
            host: host.to_string(),
            reason: last_err.unwrap_or_else(|| "no DNS servers configured".to_string()),
        })
    }

    /// Remove all cached entries (useful in tests).
    pub fn clear_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
    }
}

/// Send a single RFC 1035 UDP DNS A-record query to `server` and parse IPv4 answers.
pub async fn query_udp_a_record(
    server: SocketAddr,
    hostname: &str,
) -> Result<Vec<Ipv4Addr>, DnsError> {
    let mut tx_bytes = [0u8; 2];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut tx_bytes);
    let tx_id = u16::from_be_bytes(tx_bytes);

    let query = encode_dns_a_query(tx_id, hostname)?;

    let bind_addr: SocketAddr = if server.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };

    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| DnsError::LookupFailed {
            host: hostname.to_string(),
            reason: format!("UDP bind failed: {e}"),
        })?;

    socket
        .connect(server)
        .await
        .map_err(|e| DnsError::LookupFailed {
            host: hostname.to_string(),
            reason: format!("UDP connect to {server} failed: {e}"),
        })?;

    socket
        .send(&query)
        .await
        .map_err(|e| DnsError::LookupFailed {
            host: hostname.to_string(),
            reason: format!("UDP send failed: {e}"),
        })?;

    let mut resp_buf = [0u8; MAX_DNS_PACKET_SIZE];
    let n = tokio::time::timeout(DNS_QUERY_TIMEOUT, socket.recv(&mut resp_buf))
        .await
        .map_err(|_| DnsError::LookupFailed {
            host: hostname.to_string(),
            reason: format!("DNS query to {server} timed out"),
        })?
        .map_err(|e| DnsError::LookupFailed {
            host: hostname.to_string(),
            reason: format!("UDP recv failed: {e}"),
        })?;

    let packet = resp_buf.get(..n).unwrap_or(&[]);
    let ips = decode_dns_a_response(packet, tx_id)?;
    if ips.is_empty() {
        return Err(DnsError::NoRecords(hostname.to_string()));
    }
    Ok(ips)
}

/// Encode an RFC 1035 standard recursive DNS query (`RD=1`, `QTYPE=A`, `QCLASS=IN`).
pub fn encode_dns_a_query(tx_id: u16, hostname: &str) -> Result<Vec<u8>, DnsError> {
    let trimmed = hostname.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(DnsError::InvalidHostname(hostname.to_string()));
    }

    let mut buf = Vec::with_capacity(12 + trimmed.len() + 6);

    // 12-byte RFC 1035 header
    buf.extend_from_slice(&tx_id.to_be_bytes()); // ID
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // Flags: QR=0, Opcode=0, RD=1
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0

    // QNAME labels
    let mut qname_len = 0usize;
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(DnsError::InvalidHostname(format!(
                "invalid label '{label}' in '{hostname}'"
            )));
        }
        qname_len += 1 + label.len();
        if qname_len > 254 {
            return Err(DnsError::InvalidHostname(hostname.to_string()));
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0x00); // root terminator

    // QTYPE = A (1), QCLASS = IN (1)
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());

    Ok(buf)
}

/// Decode IPv4 `A` records from an RFC 1035 DNS response packet.
pub fn decode_dns_a_response(
    packet: &[u8],
    expected_tx_id: u16,
) -> Result<Vec<Ipv4Addr>, DnsError> {
    if packet.len() < 12 {
        return Err(DnsError::InvalidPacket(
            "packet shorter than 12-byte header".into(),
        ));
    }

    let tx_id = read_u16_be(packet, 0)?;
    if tx_id != expected_tx_id {
        return Err(DnsError::InvalidPacket(format!(
            "transaction ID mismatch: expected 0x{expected_tx_id:04X}, got 0x{tx_id:04X}"
        )));
    }

    let flags = read_u16_be(packet, 2)?;
    if (flags & 0x8000) == 0 {
        return Err(DnsError::InvalidPacket(
            "QR bit not set on DNS response".into(),
        ));
    }
    let rcode = (flags & 0x000F) as u8;
    if rcode != 0 {
        return Err(DnsError::ServerError(rcode));
    }

    let qdcount = usize::from(read_u16_be(packet, 4)?);
    let ancount = usize::from(read_u16_be(packet, 6)?);

    let mut offset = 12usize;

    // Skip Question section
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        offset = offset
            .checked_add(4)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::InvalidPacket("truncated question record".into()))?;
    }

    // Parse Answer section
    let mut results = Vec::new();
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        let rtype = read_u16_be(packet, offset)?;
        let rclass = read_u16_be(packet, offset + 2)?;
        // offset + 4..offset + 8 is TTL
        let rdlength = usize::from(read_u16_be(packet, offset + 8)?);
        let rdata_start = offset
            .checked_add(10)
            .ok_or_else(|| DnsError::InvalidPacket("answer header overflow".into()))?;
        let rdata_end = rdata_start
            .checked_add(rdlength)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::InvalidPacket("truncated answer rdata".into()))?;

        if rtype == 1 && rclass == 1 && rdlength == 4 {
            if let Some(octets) = packet.get(rdata_start..rdata_end) {
                if let (Some(&a), Some(&b), Some(&c), Some(&d)) =
                    (octets.first(), octets.get(1), octets.get(2), octets.get(3))
                {
                    results.push(Ipv4Addr::new(a, b, c, d));
                }
            }
        }
        offset = rdata_end;
    }

    Ok(results)
}

fn read_u16_be(packet: &[u8], offset: usize) -> Result<u16, DnsError> {
    let hi = *packet
        .get(offset)
        .ok_or_else(|| DnsError::InvalidPacket("unexpected EOF reading u16".into()))?;
    let lo = *packet
        .get(offset + 1)
        .ok_or_else(|| DnsError::InvalidPacket("unexpected EOF reading u16".into()))?;
    Ok(u16::from_be_bytes([hi, lo]))
}

/// Advance past a DNS wire-format domain name (supporting RFC 1035 compression pointers).
fn skip_dns_name(packet: &[u8], mut offset: usize) -> Result<usize, DnsError> {
    let mut labels_seen = 0usize;
    loop {
        if labels_seen > 128 {
            return Err(DnsError::InvalidPacket("too many DNS labels".into()));
        }
        let len = *packet
            .get(offset)
            .ok_or_else(|| DnsError::InvalidPacket("truncated DNS name".into()))?;
        if len == 0 {
            return Ok(offset + 1);
        }
        if (len & 0xC0) == 0xC0 {
            // Compression pointer consumes 2 bytes and terminates the name
            let end = offset + 2;
            if end > packet.len() {
                return Err(DnsError::InvalidPacket(
                    "truncated DNS compression pointer".into(),
                ));
            }
            return Ok(end);
        }
        if (len & 0xC0) != 0 {
            return Err(DnsError::InvalidPacket(format!(
                "invalid DNS label length prefix 0x{len:02X}"
            )));
        }
        offset = offset
            .checked_add(1 + usize::from(len))
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::InvalidPacket("DNS label exceeds packet bounds".into()))?;
        labels_seen += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_rfc1035_a_packet() {
        let tx_id = 0x42A7;
        let query = encode_dns_a_query(tx_id, "daily-cloudcode-pa.googleapis.com").unwrap();
        // Verify header fields
        assert_eq!(&query[0..2], &[0x42, 0xA7]);
        assert_eq!(&query[2..4], &[0x01, 0x00]); // RD=1
        assert_eq!(&query[4..6], &[0x00, 0x01]); // QDCOUNT=1
                                                 // Verify QTYPE=A, QCLASS=IN at tail
        assert_eq!(&query[query.len() - 4..], &[0x00, 0x01, 0x00, 0x01]);

        // Build synthetic DNS response echoing question + CNAME + compressed A record
        let mut resp = Vec::new();
        resp.extend_from_slice(&tx_id.to_be_bytes());
        resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, RCODE=0
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
        resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
        resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
                                                     // Question section copied from query
        resp.extend_from_slice(&query[12..]);
        // Answer 1: CNAME with pointer to offset 12 (0xC00C)
        resp.extend_from_slice(&[0xC0, 0x0C]);
        resp.extend_from_slice(&5u16.to_be_bytes()); // TYPE=CNAME
        resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS=IN
        resp.extend_from_slice(&300u32.to_be_bytes()); // TTL
        resp.extend_from_slice(&2u16.to_be_bytes()); // RDLENGTH=2
        resp.extend_from_slice(&[0xC0, 0x0C]); // dummy pointer
                                               // Answer 2: A record -> 142.250.190.10
        resp.extend_from_slice(&[0xC0, 0x0C]);
        resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE=A
        resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS=IN
        resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
        resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH=4
        resp.extend_from_slice(&[142, 250, 190, 10]);

        let ips = decode_dns_a_response(&resp, tx_id).unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(142, 250, 190, 10)]);

        // Wrong tx_id must be rejected
        assert!(decode_dns_a_response(&resp, 0x1111).is_err());
    }

    #[tokio::test]
    async fn resolver_handles_local_udp_mock_and_caches() {
        let mock_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = mock_server.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, peer) = mock_server.recv_from(&mut buf).await.unwrap();
            let tx_id = u16::from_be_bytes([buf[0], buf[1]]);
            let mut resp = Vec::new();
            resp.extend_from_slice(&tx_id.to_be_bytes());
            resp.extend_from_slice(&0x8180u16.to_be_bytes());
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&0u16.to_be_bytes());
            resp.extend_from_slice(&0u16.to_be_bytes());
            resp.extend_from_slice(&buf[12..n]);
            resp.extend_from_slice(&[0xC0, 0x0C]);
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&300u32.to_be_bytes());
            resp.extend_from_slice(&4u16.to_be_bytes());
            resp.extend_from_slice(&[93, 184, 216, 34]);
            mock_server.send_to(&resp, peer).await.unwrap();
        });

        let resolver = BypassDnsResolver::new(vec![server_addr], Duration::from_secs(60));
        let ip1 = resolver.resolve_ipv4("example.com").await.unwrap();
        assert_eq!(ip1, Ipv4Addr::new(93, 184, 216, 34));
        server_task.await.unwrap();

        // Second lookup is served from TTL cache without hitting the closed mock socket
        let ip2 = resolver.resolve_ipv4("EXAMPLE.COM.").await.unwrap();
        assert_eq!(ip2, Ipv4Addr::new(93, 184, 216, 34));
    }
}
