// GET /healthz: runs every check in healthz.toml fresh on each request.
// 200 {"ok":true,"checks":{..}} or 503 {"ok":false,"failed":[..],"checks":{..}}.
// Answers only source IPs in `allow`; tunnel traffic arrives from 10.20.20.2 and gets 403.

use axum::{
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures::future::join_all;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    ffi::CString,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixStream},
    time::timeout,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_listen")]
    listen: String,
    #[serde(default = "default_allow")]
    allow: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default = "default_docker")]
    docker_socket: String,
    #[serde(default = "default_host_root")]
    host_root: String,
    memory_max_percent: Option<f64>,
    #[serde(default)]
    containers: Vec<String>,
    #[serde(default)]
    http: Vec<HttpCheck>,
    #[serde(default)]
    tcp: Vec<TcpCheck>,
    #[serde(default)]
    disk: Vec<DiskCheck>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpCheck {
    name: String,
    url: String,
    host: Option<String>,
    body_contains: Option<String>,
    #[serde(default = "default_min_status")]
    min_status: u16,
    #[serde(default = "default_max_status")]
    max_status: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TcpCheck {
    name: String,
    addr: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskCheck {
    path: String,
    #[serde(default)]
    mount: bool,
    #[serde(default = "default_disk_max")]
    max_percent: f64,
}

fn default_listen() -> String { "0.0.0.0:9099".into() }
fn default_allow() -> Vec<String> { vec!["127.0.0.0/8".into(), "192.168.4.0/22".into()] }
fn default_timeout() -> u64 { 3 }
fn default_docker() -> String { "/var/run/docker.sock".into() }
fn default_host_root() -> String { "/host".into() }
fn default_min_status() -> u16 { 200 }
fn default_max_status() -> u16 { 399 }
fn default_disk_max() -> f64 { 90.0 }

fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    toml::from_str(&text)
        .map_err(|e| format!("bad healthz.toml: {}", e.message().replace('\n', "; ")))
}

fn allowed(ip: IpAddr, nets: &[String]) -> bool {
    let ip = match ip {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v) => v,
            None => return v.is_loopback(),
        },
    };
    nets.iter().any(|n| in_cidr(ip, n))
}

fn in_cidr(ip: Ipv4Addr, cidr: &str) -> bool {
    let (addr, len) = cidr.split_once('/').unwrap_or((cidr, "32"));
    let (Ok(addr), Ok(len)) = (addr.trim().parse::<Ipv4Addr>(), len.trim().parse::<u32>()) else {
        return false;
    };
    if len > 32 {
        return false;
    }
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    u32::from(ip) & mask == u32::from(addr) & mask
}

async fn check_container(sock: String, name: String) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) {
        return Err("invalid container name".into());
    }
    let mut s = UnixStream::connect(&sock)
        .await
        .map_err(|e| format!("docker socket: {}", e.kind()))?;
    s.write_all(format!("GET /containers/{name}/json HTTP/1.0\r\nHost: docker\r\n\r\n").as_bytes())
        .await
        .map_err(|e| format!("docker socket: {}", e.kind()))?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf)
        .await
        .map_err(|e| format!("docker socket: {}", e.kind()))?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("bad docker response")?;
    match head.split_whitespace().nth(1) {
        Some("200") => {}
        Some("404") => return Err("missing".into()),
        code => return Err(format!("docker API {}", code.unwrap_or("?"))),
    }
    let v: Value = serde_json::from_str(body).map_err(|_| "bad docker response")?;
    let status = v["State"]["Status"].as_str().unwrap_or("unknown");
    if status != "running" {
        return Err(format!("not running ({status})"));
    }
    if v["State"]["Health"]["Status"].as_str() == Some("unhealthy") {
        return Err("unhealthy".into());
    }
    Ok(())
}

async fn check_http(client: reqwest::Client, c: HttpCheck) -> Result<(), String> {
    let mut req = client.get(&c.url);
    if let Some(h) = &c.host {
        req = req.header(reqwest::header::HOST, h);
    }
    let resp = req.send().await.map_err(|e| {
        if e.is_connect() { "cannot connect".to_string() } else { "request failed".to_string() }
    })?;
    let code = resp.status().as_u16();
    if code < c.min_status || code > c.max_status {
        return Err(format!("HTTP {code}"));
    }
    if let Some(want) = &c.body_contains {
        let body = resp.bytes().await.map_err(|_| "body read failed")?;
        if !String::from_utf8_lossy(&body).contains(want.as_str()) {
            return Err("unexpected response body".into());
        }
    }
    Ok(())
}

async fn check_tcp(addr: String) -> Result<(), String> {
    TcpStream::connect(&addr).await.map(|_| ()).map_err(|_| "cannot connect".into())
}

fn check_disk(root: &str, d: &DiskCheck) -> Result<(), String> {
    let p = PathBuf::from(format!("{}{}", root.trim_end_matches('/'), d.path));
    if d.mount {
        let m = std::fs::metadata(&p).map_err(|_| "missing")?;
        let parent = p.parent().ok_or("not mounted")?;
        let pm = std::fs::metadata(parent).map_err(|_| "missing")?;
        if m.dev() == pm.dev() {
            return Err("not mounted".into());
        }
    }
    let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| "bad path")?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(format!("cannot stat: {}", std::io::Error::last_os_error().kind()));
    }
    // Same formula as df: used / (used + available to users)
    let used = (st.f_blocks as u64 - st.f_bfree as u64) as f64;
    let avail = st.f_bavail as u64 as f64;
    let pct = if used + avail == 0.0 { 0.0 } else { used * 100.0 / (used + avail) };
    if pct >= d.max_percent {
        return Err(format!("{:.0}% used", pct.ceil()));
    }
    Ok(())
}

async fn check_memory(max: f64) -> Result<(), String> {
    let s = tokio::fs::read_to_string("/proc/meminfo")
        .await
        .map_err(|_| "cannot read /proc/meminfo")?;
    let get = |k: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
    };
    let (Some(total), Some(avail)) = (get("MemTotal:"), get("MemAvailable:")) else {
        return Err("cannot read /proc/meminfo".into());
    };
    let pct = (1.0 - avail / total) * 100.0;
    if pct >= max {
        return Err(format!("{pct:.0}% used"));
    }
    Ok(())
}

type Check = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

async fn run_checks(cfg: Config) -> (Vec<String>, Map<String, Value>) {
    let mut checks: Vec<(String, Check)> = Vec::new();
    for name in cfg.containers {
        checks.push((name.clone(), Box::pin(check_container(cfg.docker_socket.clone(), name))));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("http client");
    for c in cfg.http {
        checks.push((c.name.clone(), Box::pin(check_http(client.clone(), c))));
    }
    for c in cfg.tcp {
        checks.push((c.name, Box::pin(check_tcp(c.addr))));
    }
    for d in cfg.disk {
        let root = cfg.host_root.clone();
        let name = format!("disk {}", d.path);
        checks.push((name, Box::pin(async move {
            tokio::task::spawn_blocking(move || check_disk(&root, &d))
                .await
                .unwrap_or_else(|_| Err("check crashed".into()))
        })));
    }
    if let Some(max) = cfg.memory_max_percent {
        checks.push(("memory".into(), Box::pin(check_memory(max))));
    }

    let secs = cfg.timeout_secs;
    let results = join_all(checks.into_iter().map(|(name, f)| async move {
        let r = timeout(Duration::from_secs(secs), f)
            .await
            .unwrap_or_else(|_| Err(format!("no response in {secs} s")));
        (name, r)
    }))
    .await;

    let mut failed = Vec::new();
    let mut map = Map::new();
    for (name, r) in results {
        match r {
            Ok(()) => {
                map.insert(name, "ok".into());
            }
            Err(reason) => {
                failed.push(format!("{name}: {reason}"));
                map.insert(name, reason.into());
            }
        }
    }
    (failed, map)
}

async fn healthz(
    State(path): State<Arc<PathBuf>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    let cfg = load(&path);
    let allow = cfg.as_ref().map(|c| c.allow.clone()).unwrap_or_else(|_| default_allow());
    if !allowed(peer.ip(), &allow) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => {
            let body = json!({"ok": false, "failed": [format!("config: {e}")], "checks": {"config": e}});
            return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
        }
    };
    let (failed, checks) = run_checks(cfg).await;
    if failed.is_empty() {
        (StatusCode::OK, Json(json!({"ok": true, "checks": checks}))).into_response()
    } else {
        let body = json!({"ok": false, "failed": failed, "checks": checks});
        (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
    }
}

#[tokio::main]
async fn main() {
    let path = PathBuf::from(
        std::env::var("HEALTHZ_CONFIG").unwrap_or_else(|_| "/etc/healthz/healthz.toml".into()),
    );
    // listen is read once at startup; everything else on each request
    let listen = load(&path).map(|c| c.listen).unwrap_or_else(|e| {
        eprintln!("healthz: {e}; listening on the default address");
        default_listen()
    });
    let listener = tokio::net::TcpListener::bind(&listen).await.expect("bind");
    eprintln!("healthz: listening on {listen}");
    let app = Router::new().route("/healthz", get(healthz)).with_state(Arc::new(path));
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .expect("serve");
}
