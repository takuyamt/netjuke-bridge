use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;

use crate::config::{AppConfig, UDN};

const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;

#[derive(Debug, Clone)]
pub enum DlnaEvent {
    Description { ip: String },
    Browse { ip: String, object_id: String, browse_flag: String },
    StreamConnected { ip: String },
    #[allow(dead_code)]
    SsdpMSearch { ip: String, st: String },
}

fn nts_targets() -> Vec<(&'static str, String)> {
    vec![
        ("upnp:rootdevice", format!("{UDN}::upnp:rootdevice")),
        (UDN, UDN.to_string()),
        (
            "urn:schemas-upnp-org:device:MediaServer:1",
            format!("{UDN}::urn:schemas-upnp-org:device:MediaServer:1"),
        ),
        (
            "urn:schemas-upnp-org:service:ContentDirectory:1",
            format!("{UDN}::urn:schemas-upnp-org:service:ContentDirectory:1"),
        ),
        (
            "urn:schemas-upnp-org:service:ConnectionManager:1",
            format!("{UDN}::urn:schemas-upnp-org:service:ConnectionManager:1"),
        ),
    ]
}

async fn send_alive(sock: &UdpSocket, location: &str) {
    let dest = SocketAddr::V4(SocketAddrV4::new(SSDP_ADDR, SSDP_PORT));
    for (nt, usn) in nts_targets() {
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\n\
             HOST: {SSDP_ADDR}:{SSDP_PORT}\r\n\
             CACHE-CONTROL: max-age=1800\r\n\
             LOCATION: {location}\r\n\
             NT: {nt}\r\n\
             NTS: ssdp:alive\r\n\
             SERVER: Windows/10 UPnP/1.0 NasneBridge/1.0\r\n\
             USN: {usn}\r\n\
             X-AV-Server-Info: av=5.0; hn=\"\"; cn=\"Sony Corporation\"; mn=\"NasneBridge\"; mv=\"1.0\";\r\n\r\n"
        );
        let _ = sock.send_to(msg.as_bytes(), dest).await;
    }
}

pub fn spawn_ssdp(cfg: Arc<AppConfig>, dlna_tx: broadcast::Sender<DlnaEvent>) {
    if cfg.disable_ssdp {
        println!("[SSDP] Disabled via DISABLE_SSDP");
        return;
    }

    tokio::spawn(async move {
        let sock = match create_ssdp_socket(cfg.local_ip) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                eprintln!("SSDP setup error: {e}");
                return;
            }
        };

        let location = cfg.location_url();

        // Periodic ssdp:alive announcer
        let alive_sock = Arc::clone(&sock);
        let alive_loc = location.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            loop {
                ticker.tick().await;
                send_alive(&alive_sock, &alive_loc).await;
            }
        });

        // M-SEARCH responder loop
        let mut buf = [0u8; 4096];
        let targets = nts_targets();
        loop {
            let Ok((len, rinfo)) = sock.recv_from(&mut buf).await else {
                continue;
            };
            let text = String::from_utf8_lossy(&buf[..len]);
            if !text.starts_with("M-SEARCH") {
                continue;
            }
            let st = text
                .lines()
                .find_map(|line| {
                    let trimmed = line.trim();
                    if trimmed.len() >= 3 && trimmed[..3].eq_ignore_ascii_case("st:") {
                        Some(trimmed[3..].trim().to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();

            let _ = dlna_tx.send(DlnaEvent::SsdpMSearch {
                ip: rinfo.ip().to_string(),
                st: st.clone(),
            });

            let date_str = httpdate::fmt_http_date(SystemTime::now());
            for (nt, usn) in &targets {
                if st == "ssdp:all" || nt.eq_ignore_ascii_case(&st) {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n\
                         CACHE-CONTROL: max-age=1800\r\n\
                         DATE: {date_str}\r\n\
                         EXT:\r\n\
                         LOCATION: {location}\r\n\
                         SERVER: Windows/10 UPnP/1.0 NasneBridge/1.0\r\n\
                         ST: {nt}\r\n\
                         USN: {usn}\r\n\
                         X-AV-Server-Info: av=5.0; hn=\"\"; cn=\"Sony Corporation\"; mn=\"NasneBridge\"; mv=\"1.0\";\r\n\r\n"
                    );
                    let _ = sock.send_to(resp.as_bytes(), rinfo).await;
                }
            }
        }
    });
}

fn create_ssdp_socket(local_ip: Ipv4Addr) -> Result<UdpSocket, std::io::Error> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT);
    socket.bind(&addr.into())?;
    socket.join_multicast_v4(&SSDP_ADDR, &local_ip)?;
    socket.set_multicast_if_v4(&local_ip)?;
    UdpSocket::from_std(socket.into())
}
