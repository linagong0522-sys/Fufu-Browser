use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::RwLock;
use tokio::time::{timeout, Duration};

#[derive(Debug, Clone, Serialize)]
pub struct WanRoute {
    pub wan_id: u16,
    pub listen_port: u16,
    pub bind_ip: String,
    pub bound: bool,
    pub listening: bool,
    pub external_ip: String,
    pub ok: bool,
    pub note: String,
}

/// 讀取選用多撥路由設定檔 `fufu_wans.json`（格式：`[{"wan_id":1,"listen_port":20001,"bind_ip":"192.168.1.10"}]`）
/// 若未設定則回傳空清單，使用者可自由改用每台實例的 `custom_proxy`（HTTP / SOCKS5）或直連。
pub fn load_routes_from_disk() -> Vec<(u16, u16, String)> {
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")));
    let path = base.join("fufu_wans.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|v| {
            let wid = v.get("wan_id")?.as_u64()? as u16;
            let port = v.get("listen_port").and_then(|x| x.as_u64()).unwrap_or(20000 + wid as u64) as u16;
            let ip = v.get("bind_ip")?.as_str()?.trim().to_string();
            if wid == 0 || ip.is_empty() {
                None
            } else {
                Some((wid, port, ip))
            }
        })
        .collect()
}

fn check_local_ip_bound(ip_str: &str) -> bool {
    if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
        std::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(ip), 0)).is_ok()
    } else {
        false
    }
}

async fn connect_bound_ipv4(host: &str, port: u16, bind_ip: Ipv4Addr) -> std::io::Result<TcpStream> {
    let addrs = tokio::net::lookup_host((host, port)).await?;
    let mut last_err = None;
    for addr in addrs {
        if let SocketAddr::V4(_) = addr {
            let sock = TcpSocket::new_v4()?;
            sock.bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))?;
            match timeout(Duration::from_secs(12), sock.connect(addr)).await {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Ok(Err(e)) => last_err = Some(e),
                Err(_) => {
                    last_err = Some(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "connect timeout",
                    ))
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no IPv4 address resolved")
    }))
}

async fn handle_proxy_client(mut client: TcpStream, bind_ip: Ipv4Addr) {
    let _ = client.set_nodelay(true);
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        match timeout(Duration::from_secs(15), client.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => return,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 65536 {
                    return;
                }
            }
            Ok(Err(_)) => return,
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let first_line = match lines.next() {
        Some(l) => l,
        None => return,
    };
    let mut parts = first_line.split_whitespace();
    let method = match parts.next() {
        Some(m) => m,
        None => return,
    };
    let target = match parts.next() {
        Some(t) => t,
        None => return,
    };
    let version = parts.next().unwrap_or("HTTP/1.1");
    let rest = &buf[header_end..];

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port_str) = target.split_once(':').unwrap_or((target, "443"));
        let port: u16 = port_str.parse().unwrap_or(443);
        match connect_bound_ipv4(host, port, bind_ip).await {
            Ok(mut remote) => {
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                if !rest.is_empty() && remote.write_all(rest).await.is_err() {
                    return;
                }
                // HTTPS / WSS 遊戲長連線不可硬設總壽命上限（原 600s 會導致 25 台每 10 分鐘集體斷線！）
                let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
            }
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        }
    } else {
        let (hostport, path) = if let Some(stripped) = target.strip_prefix("http://") {
            match stripped.split_once('/') {
                Some((hp, p)) => (hp.to_string(), format!("/{}", p)),
                None => (stripped.to_string(), "/".to_string()),
            }
        } else {
            let mut hp = String::new();
            for l in head_str.split("\r\n").skip(1) {
                if let Some(v) = l
                    .strip_prefix("Host:")
                    .or_else(|| l.strip_prefix("host:"))
                {
                    hp = v.trim().to_string();
                    break;
                }
            }
            (hp, target.to_string())
        };
        let (host, port_str) = hostport.split_once(':').unwrap_or((&hostport, "80"));
        let port: u16 = port_str.parse().unwrap_or(80);
        match connect_bound_ipv4(host, port, bind_ip).await {
            Ok(mut remote) => {
                let mut rebuilt = format!("{} {} {}\r\n", method, path, version);
                for l in head_str.split("\r\n").skip(1) {
                    if l.is_empty() {
                        continue;
                    }
                    let low = l.to_ascii_lowercase();
                    if low.starts_with("proxy-connection:") || low.starts_with("connection:") {
                        continue;
                    }
                    rebuilt.push_str(l);
                    rebuilt.push_str("\r\n");
                }
                rebuilt.push_str("Connection: close\r\n\r\n");
                if remote.write_all(rebuilt.as_bytes()).await.is_err() {
                    return;
                }
                if !rest.is_empty() && remote.write_all(rest).await.is_err() {
                    return;
                }
                let _ = timeout(
                    Duration::from_secs(300),
                    tokio::io::copy_bidirectional(&mut client, &mut remote),
                )
                .await;
            }
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        }
    }
}

pub async fn query_external_ip(bind_ip_str: &str) -> Result<String, String> {
    let bind_ip: Ipv4Addr = bind_ip_str.parse().map_err(|_| "invalid IP".to_string())?;
    let mut stream = connect_bound_ipv4("api.ipify.org", 80, bind_ip)
        .await
        .map_err(|e| e.to_string())?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: api.ipify.org\r\nConnection: close\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    timeout(Duration::from_secs(4), stream.read_to_end(&mut resp))
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&resp);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").trim().to_string();
    // 嚴格驗證回應為合法 IP，杜絕明文 HTTP 中間人注入 XSS
    if body.parse::<IpAddr>().is_ok() {
        Ok(body)
    } else if body.is_empty() {
        Err("empty response".to_string())
    } else {
        Err("invalid ip format".to_string())
    }
}

pub async fn start_proxy_pool(state: Arc<RwLock<Vec<WanRoute>>>) {
    let defs = load_routes_from_disk();
    let mut initial = Vec::new();

    for (wan_id, listen_port, bind_ip_str) in defs {
        let bound = check_local_ip_bound(&bind_ip_str);
        let mut listening = false;
        let note;

        if bound {
            let bind_addr = format!("127.0.0.1:{}", listen_port);
            match TcpListener::bind(&bind_addr).await {
                Ok(listener) => {
                    listening = true;
                    note = "Rust 內建代理運行中".to_string();
                    let bind_ip: Ipv4Addr = bind_ip_str.parse().unwrap();
                    println!(
                        "[Rust Proxy] IP{} | http://127.0.0.1:{} ==> 綁定 {}",
                        wan_id, listen_port, bind_ip_str
                    );
                    tokio::spawn(async move {
                        loop {
                            if let Ok((client, _)) = listener.accept().await {
                                tokio::spawn(handle_proxy_client(client, bind_ip));
                            }
                        }
                    });
                }
                Err(_) => {
                    // 若舊 Python 代理已佔用同一埠，也能相容運作
                    listening = TcpStream::connect(&bind_addr).await.is_ok();
                    note = if listening {
                        "沿用既有本地代理埠".to_string()
                    } else {
                        "埠口被佔用".to_string()
                    };
                }
            }
        } else {
            note = "網卡尚未綁定此空尾號".to_string();
        }

        initial.push(WanRoute {
            wan_id,
            listen_port,
            bind_ip: bind_ip_str.to_string(),
            bound,
            listening,
            external_ip: "檢測中...".to_string(),
            ok: false,
            note,
        });
    }

    {
        let mut guard = state.write().await;
        *guard = initial;
    }

    refresh_wan_external_ips(state).await;
}

pub async fn refresh_wan_external_ips(state: Arc<RwLock<Vec<WanRoute>>>) {
    let routes = state.read().await.clone();
    let mut handles = Vec::new();
    for r in routes {
        handles.push(tokio::spawn(async move {
            let mut r = r;
            if !r.bound {
                r.external_ip = "未綁定".to_string();
                r.ok = false;
                return r;
            }
            match query_external_ip(&r.bind_ip).await {
                Ok(ext) => {
                    r.external_ip = ext;
                    r.ok = true;
                }
                Err(e) => {
                    r.external_ip = format!("不通 ({})", e);
                    r.ok = false;
                }
            }
            r
        }));
    }

    let mut updated = Vec::new();
    for h in handles {
        if let Ok(r) = h.await {
            updated.push(r);
        }
    }
    let mut guard = state.write().await;
    *guard = updated;
}
