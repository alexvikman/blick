//! Networking helpers for Blick: Wake-on-LAN, mDNS/Bonjour LAN discovery, SSH tunneling, and SFTP.

#![forbid(unsafe_code)]

pub mod discovery;
pub mod sftp;
pub mod ssh;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use thiserror::Error;

pub use discovery::{DiscoveredMac, LanDiscovery};
pub use sftp::{SftpClient, SftpEntry};
pub use ssh::{SshConnectConfig, SshTunnel, net_runtime};

/// Errors returned by networking utilities.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid MAC address `{0}` (expected 6 hex octets like aa:bb:cc:dd:ee:ff)")]
    InvalidMacAddress(String),
    #[error("SSH error: {0}")]
    Ssh(String),
    #[error("SFTP error: {0}")]
    Sftp(String),
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Parse a MAC address in colon, hyphen, or plain 12-hex-char form.
pub fn parse_mac_address(input: &str) -> Result<[u8; 6], NetError> {
    let trimmed = input.trim();
    let hex_only: String = trimmed
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if hex_only.len() != 12 {
        return Err(NetError::InvalidMacAddress(trimmed.to_string()));
    }
    let mut mac = [0u8; 6];
    for (idx, slot) in mac.iter_mut().enumerate() {
        let pair = &hex_only[idx * 2..idx * 2 + 2];
        *slot = u8::from_str_radix(pair, 16)
            .map_err(|_| NetError::InvalidMacAddress(trimmed.to_string()))?;
    }
    Ok(mac)
}

/// Construct a standard 102-byte Wake-on-LAN magic packet (`6 x 0xFF` + `16 x MAC`).
pub fn build_wol_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xff);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

/// Send a Wake-on-LAN magic packet to the given broadcast IP (defaults to `255.255.255.255:9`).
pub fn send_wol_packet(mac: [u8; 6], broadcast_ip: Option<IpAddr>, port: u16) -> Result<(), NetError> {
    let target_ip = broadcast_ip.unwrap_or(IpAddr::V4(Ipv4Addr::BROADCAST));
    let bind_addr = match target_ip {
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
    };
    let socket = UdpSocket::bind(bind_addr)?;
    socket.set_broadcast(true)?;
    let packet = build_wol_magic_packet(mac);
    socket.send_to(&packet, SocketAddr::new(target_ip, port))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mac_formats() {
        assert_eq!(
            parse_mac_address("aa:bb:cc:dd:ee:ff").unwrap(),
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
        assert_eq!(
            parse_mac_address("AA-BB-CC-DD-EE-FF").unwrap(),
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
        assert_eq!(
            parse_mac_address("aabbccddeeff").unwrap(),
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
        assert!(parse_mac_address("aa:bb:cc").is_err());
    }

    #[test]
    fn wol_magic_packet_layout() {
        let mac = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        let pkt = build_wol_magic_packet(mac);
        assert_eq!(&pkt[..6], &[0xff; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..12 + i * 6], &mac);
        }
    }
}
