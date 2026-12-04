//! Networking: Wi-Fi station, the HTTP server, the WebSocket telemetry stream,
//! OTA, and the `coffee.local` mDNS responder. All of it runs in the thread
//! executor, below the control loop.
//!
//! HTTP (port 80, `HTTP_WORKERS` connections at a time):
//! - `GET /api/ws`: WebSocket; the first message is the current telemetry, then
//!   every node event (`ServerMsg` JSON), as the PC engine does.
//! - `GET /api/device`: firmware status (version, network, heap...), as `status`
//!   on the USB console.
//! - `POST /api/ota`: body = an app image (`espflash save-image`); written to the
//!   other app slot, activated, then the board reboots into it.
//! - `/api/*`: queued for the control task, which owns the node (`link.rs`): it
//!   runs `Node::prepare_http`, the same API the PC engine uses, and this task
//!   encodes the reply (history streamed straight to the socket). 503 if the queue is
//!   full, 504 if no reply in 1.5 s.
//! - anything else: the embedded UI (gzip), with `index.html` for unknown paths.
//!
//! The API is unauthenticated on the LAN. Every request passes `coffee_board::http::check`
//! first (Host must be the device's, Origin same-origin, state-changing requests JSON), so
//! other web pages can't drive the machine through a LAN user's browser; there are no CORS
//! headers. Request bodies are sized from Content-Length, at most `MAX_BODY` each and
//! `BODY_BUDGET` across all workers; at most `MAX_WS` WebSockets hold a worker.

use crate::assets::ASSETS;
use crate::link::{self, LINK, TELEMETRY};
use crate::store::{self, WIFI_CHANGED};
use alloc::string::ToString;
use coffee_board::ota::{self, ImageCheck};
use coffee_node::PreparedHttp;
use core::sync::atomic::{AtomicUsize, Ordering};
use embassy_sync::mutex::Mutex;
use alloc::vec;
use alloc::vec::Vec;
use coffee_api::ServerMsg;
use coffee_board::{http, mdns, ws};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpAddress, IpEndpoint, Ipv4Address, Runner, Stack, StackResources};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::pubsub::{PubSubChannel, WaitResult};
use embassy_time::{Duration, Timer, with_timeout};
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{AuthenticationMethodConfig, Config, ControllerConfig, Interface, WifiController};
use static_cell::StaticCell;

const HOSTNAME: &str = "coffee";
const MDNS_NAME: &str = "coffee.local";
pub const HTTP_WORKERS: usize = 4;
/// WebSockets at once: each holds a worker for as long as it's open, so this leaves at least
/// two workers for HTTP.
const MAX_WS: usize = 2;
/// Largest non-OTA request body. The largest real ones are profiles (the biggest community
/// profile is ~4.6 KB of JSON; the node refuses more than `coffee_node::MAX_PROFILE_JSON`, 8 KB)
/// and the config (~2 KB).
const MAX_BODY: usize = 12 * 1024;
/// Request-body bytes all workers may hold at once.
const BODY_BUDGET: usize = 24 * 1024;
/// The whole request head must arrive within this (a slow client can't hold a worker).
const HEAD_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Node events for WebSocket clients. Each client subscribes; a slow client
/// lags (skips messages) instead of blocking anyone.
static EVENTS: PubSubChannel<CriticalSectionRawMutex, ServerMsg, 16, MAX_WS, 1> = PubSubChannel::new();

/// Called by the control loop for every node event. Never blocks.
pub fn publish(e: ServerMsg) {
    EVENTS.immediate_publisher().publish_immediate(e);
}

pub async fn start(spawner: Spawner, wifi: esp_hal::peripherals::WIFI<'static>) {
    let controller = match WifiController::new(wifi, ControllerConfig::default()) {
        Ok(c) => c,
        Err(e) => {
            store::update_net(|n| n.last_error = Some(alloc::format!("wifi init: {e:?}")));
            return; // no networking; the machine runs without it
        }
    };
    let iface = Interface::station();

    let mut dhcp = embassy_net::DhcpConfig::default();
    dhcp.hostname = heapless::String::try_from(HOSTNAME).ok();
    let cfg = embassy_net::Config::dhcpv4(dhcp);
    let rng = esp_hal::rng::Rng::new();
    let seed = (rng.random() as u64) << 32 | rng.random() as u64;
    static RES: StaticCell<StackResources<{ HTTP_WORKERS + 3 }>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(iface, cfg, RES.init(StackResources::new()), seed);

    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(wifi_task(controller).unwrap());
    spawner.spawn(ip_watch(stack).unwrap());
    spawner.spawn(mdns_task(stack).unwrap());
    for id in 0..HTTP_WORKERS {
        spawner.spawn(http_worker(stack, id).unwrap());
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) {
    runner.run().await
}

fn station_config(c: &store::WifiCreds) -> Option<Config> {
    let auth = if c.password.is_empty() {
        AuthenticationMethodConfig::Open
    } else {
        AuthenticationMethodConfig::WpaWpa2Personal(c.password.as_str().try_into().ok()?)
    };
    Some(Config::Station(
        StationConfig::default().with_ssid(c.ssid.as_str().try_into().ok()?).with_authentication(auth),
    ))
}

/// Keep the station connected to whatever credentials are stored; start over
/// whenever they change.
#[embassy_executor::task]
async fn wifi_task(mut wifi: WifiController<'static>) {
    loop {
        WIFI_CHANGED.reset();
        let Some(creds) = store::wifi_creds().await else {
            store::update_net(|n| *n = store::NetState::default());
            let _ = wifi.disconnect_async().await;
            WIFI_CHANGED.wait().await;
            continue;
        };
        store::update_net(|n| {
            n.configured = true;
            n.ssid = Some(creds.ssid.clone());
            n.connected = false;
            n.ip = None;
        });
        let Some(cfg) = station_config(&creds) else {
            store::update_net(|n| n.last_error = Some("invalid credentials".into()));
            WIFI_CHANGED.wait().await;
            continue;
        };
        if let Err(e) = wifi.set_config(&cfg) {
            store::update_net(|n| n.last_error = Some(alloc::format!("config: {e:?}")));
            WIFI_CHANGED.wait().await;
            continue;
        }
        // Connect / stay connected until the credentials change.
        'session: loop {
            match select(wifi.connect_async(), WIFI_CHANGED.wait()).await {
                Either::Second(()) => break 'session,
                Either::First(Err(e)) => {
                    store::update_net(|n| {
                        n.connected = false;
                        n.last_error = Some(alloc::format!("connect: {e:?}"));
                    });
                    if let Either::Second(()) = select(Timer::after_secs(5), WIFI_CHANGED.wait()).await {
                        break 'session;
                    }
                }
                Either::First(Ok(_)) => {
                    store::update_net(|n| {
                        n.connected = true;
                        n.last_error = None;
                    });
                    crate::usb::event(&alloc::format!(r#"{{"event":"wifi","connected":true,"ssid":{:?}}}"#, creds.ssid));
                    loop {
                        match select3(wifi.wait_for_disconnect_async(), WIFI_CHANGED.wait(), Timer::after_secs(10)).await {
                            Either3::First(_) => {
                                store::update_net(|n| {
                                    n.connected = false;
                                    n.rssi = None;
                                });
                                crate::usb::event(r#"{"event":"wifi","connected":false}"#);
                                Timer::after_secs(2).await;
                                continue 'session;
                            }
                            Either3::Second(()) => break 'session,
                            Either3::Third(()) => {
                                let r = wifi.rssi().ok();
                                store::update_net(|n| n.rssi = r);
                            }
                        }
                    }
                }
            }
        }
        let _ = wifi.disconnect_async().await;
    }
}

/// Publish the DHCP address (status, USB event) as it comes and goes.
#[embassy_executor::task]
async fn ip_watch(stack: Stack<'static>) {
    let mut last: Option<Ipv4Address> = None;
    loop {
        let now = stack.config_v4().map(|c| c.address.address());
        if now != last {
            last = now;
            let ip = now.map(|a| a.to_string());
            store::update_net(|n| n.ip = ip.clone());
            crate::usb::event(&alloc::format!(r#"{{"event":"ip","ip":{}}}"#, ip.map(|i| alloc::format!("{i:?}")).unwrap_or("null".into())));
        }
        Timer::after_millis(500).await;
    }
}

/// Answer `coffee.local` A queries.
#[embassy_executor::task]
async fn mdns_task(stack: Stack<'static>) {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx_buf = vec![0u8; 1024];
    let mut tx_buf = vec![0u8; 512];
    let group = Ipv4Address::new(mdns::GROUP[0], mdns::GROUP[1], mdns::GROUP[2], mdns::GROUP[3]);
    loop {
        stack.wait_config_up().await;
        let Some(ip) = stack.config_v4().map(|c| c.address.address()) else { continue };
        let _ = stack.join_multicast_group(group);
        let mut sock = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
        if sock.bind(mdns::PORT).is_err() {
            Timer::after_secs(5).await;
            continue;
        }
        let answer = mdns::response(MDNS_NAME, ip.octets());
        let to_group = IpEndpoint::new(IpAddress::Ipv4(group), mdns::PORT);
        let _ = sock.send_to(&answer, to_group).await; // announce
        let mut pkt = [0u8; 512];
        loop {
            match with_timeout(Duration::from_secs(30), sock.recv_from(&mut pkt)).await {
                Ok(Ok((n, meta))) => {
                    if let Some(unicast) = mdns::wants(&pkt[..n], MDNS_NAME) {
                        let dest = if unicast { meta.endpoint } else { to_group };
                        let _ = sock.send_to(&answer, dest).await;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => {
                    // address changed? start over with the new one
                    if stack.config_v4().map(|c| c.address.address()) != Some(ip) {
                        break;
                    }
                }
            }
        }
    }
}

async fn write_all(sock: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        let n = with_timeout(IO_TIMEOUT, sock.write(data)).await.map_err(|_| ())?.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        data = &data[n..];
    }
    Ok(())
}

async fn respond(sock: &mut TcpSocket<'_>, status: u16, ctype: &str, extra: &str, body: &[u8]) {
    let _ = write_all(sock, &http::response_head(status, ctype, body.len(), extra)).await;
    let _ = write_all(sock, body).await;
}

fn json_err(msg: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"ok": false, "error": msg})).unwrap_or_default()
}

#[embassy_executor::task(pool_size = HTTP_WORKERS)]
async fn http_worker(stack: Stack<'static>, id: usize) {
    let mut client = LINK.client(id);
    let mut rx = vec![0u8; 2048];
    let mut tx = vec![0u8; 2048];
    loop {
        let mut sock = TcpSocket::new(stack, &mut rx, &mut tx);
        sock.set_timeout(Some(Duration::from_secs(30)));
        if sock.accept(80).await.is_err() {
            continue;
        }
        serve(&mut sock, &mut client).await;
        sock.close();
        let _ = with_timeout(Duration::from_secs(1), sock.flush()).await;
        sock.abort();
    }
}

/// Read until the head is complete, into `buf`; returns the bytes read.
async fn read_head(sock: &mut TcpSocket<'_>, buf: &mut [u8]) -> Result<(http::Request, usize), Option<(u16, &'static str)>> {
    let mut have = 0;
    loop {
        match http::parse_head(&buf[..have]) {
            Ok(r) => return Ok((r, have)),
            Err(http::HeadError::Incomplete) => {}
            Err(_) => return Err(Some((400, "bad request"))),
        }
        if have == buf.len() {
            return Err(Some((413, "head too large")));
        }
        match sock.read(&mut buf[have..]).await {
            Ok(0) | Err(_) => return Err(None),
            Ok(n) => have += n,
        }
    }
}

/// Request-body bytes held by all workers together, bounded by `BODY_BUDGET`.
static BODY_BYTES: AtomicUsize = AtomicUsize::new(0);

/// A reservation of `BODY_BYTES`, returned when dropped.
struct BodyGrant(usize);

impl BodyGrant {
    fn take(n: usize) -> Option<Self> {
        BODY_BYTES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| used.checked_add(n).filter(|&u| u <= BODY_BUDGET))
            .ok()
            .map(|_| BodyGrant(n))
    }
}

impl Drop for BodyGrant {
    fn drop(&mut self) {
        BODY_BYTES.fetch_sub(self.0, Ordering::AcqRel);
    }
}

/// Only one history reply is built at a time (its row copy is ~29 KB).
static HISTORY: Mutex<CriticalSectionRawMutex, ()> = Mutex::new(());

async fn serve(sock: &mut TcpSocket<'_>, client: &mut link::NodeClient) {
    // ---- request head: all of it within HEAD_TIMEOUT, however slowly it trickles in ----
    let mut buf = vec![0u8; http::MAX_HEAD];
    let (req, have) = match with_timeout(HEAD_TIMEOUT, read_head(sock, &mut buf)).await {
        Ok(Ok(r)) => r,
        Ok(Err(Some((status, msg)))) => return respond(sock, status, "application/json", "", &json_err(msg)).await,
        Ok(Err(None)) | Err(_) => return,
    };
    // Bytes that arrived with the head and belong to the body; anything past Content-Length
    // (a pipelined request, junk) is not ours.
    let extra = &buf[req.head_len..have];
    let leftover = &extra[..extra.len().min(req.content_length)];
    let path_only = req.path.split('?').next().unwrap_or("/");

    // DNS rebinding, cross-site requests, cross-site WebSockets (see `http::check`).
    if let Err(refusal) = http::check(&req, HOSTNAME) {
        return respond(sock, refusal.status(), "application/json", "", &json_err(refusal.message())).await;
    }

    if path_only == "/api/ws" {
        return match &req.ws_key {
            Some(k) => websocket(sock, k).await,
            None => respond(sock, 400, "application/json", "", &json_err("websocket upgrade required")).await,
        };
    }
    if req.method == "POST" && path_only == "/api/ota" {
        let first = leftover.to_vec();
        drop(buf);
        return ota(sock, req.content_length, first).await;
    }
    if path_only == "/api/device" {
        let body = crate::usb::status_json().to_string();
        return respond(sock, 200, "application/json", "Cache-Control: no-store\r\n", body.as_bytes()).await;
    }
    if path_only.starts_with("/api/") {
        let len = req.content_length;
        if len > MAX_BODY {
            return respond(sock, 413, "application/json", "", &json_err("body too large")).await;
        }
        // Sized exactly from Content-Length, within the workers' shared body budget.
        let Some(_grant) = BodyGrant::take(len) else {
            return respond(sock, 503, "application/json", "", &json_err("busy, try again")).await;
        };
        let mut body = Vec::new();
        if body.try_reserve_exact(len).is_err() {
            return respond(sock, 503, "application/json", "", &json_err("out of memory, try again")).await;
        }
        body.extend_from_slice(leftover);
        body.resize(len, 0);
        let mut got = leftover.len();
        drop(buf);
        let read_body = async {
            while got < len {
                match sock.read(&mut body[got..]).await {
                    Ok(0) | Err(_) => return false,
                    Ok(n) => got += n,
                }
            }
            true
        };
        if !matches!(with_timeout(IO_TIMEOUT, read_body).await, Ok(true)) {
            return;
        }
        // One history reply at a time: its row copy is the largest thing a request allocates.
        let _history = if path_only == "/api/telemetry/history" {
            match with_timeout(Duration::from_secs(5), HISTORY.lock()).await {
                Ok(g) => Some(g),
                Err(_) => return respond(sock, 503, "application/json", "", &json_err("busy, try again")).await,
            }
        } else {
            None
        };
        // The control task routes it and copies out what the reply needs; reading flash (an
        // old shot) and the JSON encoding happen here, in this worker.
        let r = match link::prepared(client, &req.method, &req.path, body).await {
            Ok(PreparedHttp::History(snap)) => return stream_history(sock, &snap).await,
            Ok(p) => p.finish(),
            Err(e) => link::error_response(e),
        };
        return respond(sock, r.status, "application/json", "Cache-Control: no-store\r\n", &r.body).await;
    }

    // ---- static UI ----
    if req.method != "GET" && req.method != "HEAD" {
        return respond(sock, 405, "application/json", "", &json_err("method not allowed")).await;
    }
    let want = if path_only == "/" { "/index.html" } else { path_only };
    let (name, gz) = ASSETS
        .iter()
        .find(|(n, _)| *n == want)
        .or_else(|| ASSETS.iter().find(|(n, _)| *n == "/index.html"))
        .copied()
        .unwrap_or(("/index.html", &[]));
    let (ctype, cache) = http::static_meta(name);
    let extra = alloc::format!("Content-Encoding: gzip\r\nCache-Control: {cache}\r\nVary: Accept-Encoding\r\n");
    let body: &[u8] = if req.method == "HEAD" { &[] } else { gz };
    let _ = write_all(sock, &http::response_head(200, ctype, gz.len(), &extra)).await;
    let _ = write_all(sock, body).await;
}

/// `/api/telemetry/history`: the node handed over its raw rows (~24 bytes each); encode them
/// here a piece at a time, straight to the socket. Peak memory is the row copy plus one
/// ~1.5 KB piece, never the whole document.
async fn stream_history(sock: &mut TcpSocket<'_>, snap: &coffee_node::history::HistorySnapshot) {
    const PIECE: usize = 1024;
    let mut piece = Vec::with_capacity(PIECE + 512);
    // First pass: the exact length, for Content-Length (yielding between pieces).
    let mut len = 0;
    let mut enc = snap.json();
    loop {
        let more = enc.fill(&mut piece, PIECE);
        len += piece.len();
        piece.clear();
        if !more {
            break;
        }
        embassy_futures::yield_now().await;
    }
    if write_all(sock, &http::response_head(200, "application/json", len, "Cache-Control: no-store\r\n")).await.is_err() {
        return;
    }
    let mut enc = snap.json();
    loop {
        let more = enc.fill(&mut piece, PIECE);
        if write_all(sock, &piece).await.is_err() {
            return;
        }
        piece.clear();
        if !more {
            return;
        }
    }
}

async fn websocket(sock: &mut TcpSocket<'_>, key: &str) {
    // At most MAX_WS at once (the channel's subscriber limit), so the other workers stay free
    // for HTTP.
    let Ok(mut sub) = EVENTS.subscriber() else {
        return respond(sock, 503, "application/json", "", &json_err("too many websocket clients")).await;
    };
    if write_all(sock, &ws::handshake_response(key)).await.is_err() {
        return;
    }
    if let Some(t) = TELEMETRY.get()
        && let Ok(s) = serde_json::to_vec(&ServerMsg::Telemetry(t))
        && write_all(sock, &ws::encode(ws::OP_TEXT, &s)).await.is_err()
    {
        return;
    }
    let mut inbuf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        match select(sub.next_message(), sock.read(&mut chunk)).await {
            Either::First(WaitResult::Lagged(_)) => continue,
            Either::First(WaitResult::Message(m)) => {
                let Ok(s) = serde_json::to_vec(&m) else { continue };
                if write_all(sock, &ws::encode(ws::OP_TEXT, &s)).await.is_err() {
                    return;
                }
            }
            Either::Second(Ok(0)) | Either::Second(Err(_)) => return,
            Either::Second(Ok(n)) => {
                inbuf.extend_from_slice(&chunk[..n]);
                loop {
                    match ws::decode(&inbuf, 4096) {
                        Err(_) => return,
                        Ok(None) => break,
                        Ok(Some((f, used))) => {
                            inbuf.drain(..used);
                            match f.opcode {
                                ws::OP_CLOSE => {
                                    let _ = write_all(sock, &ws::encode(ws::OP_CLOSE, &[])).await;
                                    return;
                                }
                                ws::OP_PING
                                    if write_all(sock, &ws::encode(ws::OP_PONG, &f.payload)).await.is_err() =>
                                {
                                    return;
                                }
                                _ => {} // the UI doesn't send anything else
                            }
                        }
                    }
                }
                if inbuf.len() > 4096 + 14 {
                    return; // a frame header claiming more than we accept never completes
                }
            }
        }
    }
}

/// Whether an upload may continue: the gate still armed (both rockers still on, pump and
/// valve idle) and no water moving. Checked before every sector.
fn ota_allowed() -> Result<(), (u16, &'static str)> {
    if store::BUSY.load(Ordering::Relaxed) {
        return Err((409, "the machine is busy (pump/valve/shot)"));
    }
    if !store::OTA_ARMED.load(Ordering::Relaxed) {
        return Err((403, "OTA needs physical presence: steam rocker on, then brew rocker on, hold 3 s, keep both on during the upload"));
    }
    Ok(())
}

/// Refuse an upload. Anything written so far is a partial image: wipe its first sector.
async fn ota_abort(sock: &mut TcpSocket<'_>, base: u32, written: usize, status: u16, m: &str) {
    if written > 0 {
        store::ota_invalidate(base).await;
    }
    respond(sock, status, "application/json", "", &json_err(m)).await
}

/// Stream an app image into the other OTA slot, checking it as it goes; activate it, reboot.
async fn ota(sock: &mut TcpSocket<'_>, len: usize, first: Vec<u8>) {
    let (base, size) = match store::ota_target().await {
        Ok(t) => t,
        Err(e) => return respond(sock, 500, "application/json", "", &json_err(&e)).await,
    };
    if len == 0 || len > size as usize {
        let m = alloc::format!("image is {len} bytes; the slot holds {size}");
        return respond(sock, 413, "application/json", "", &json_err(&m)).await;
    }
    if let Err((status, m)) = ota_allowed() {
        return respond(sock, status, "application/json", "", &json_err(m)).await;
    }
    const SECTOR: usize = 4096;
    let mut check = ImageCheck::new(ota::PROJECT_MACHINE, size as usize);
    let mut pending = Vec::with_capacity(SECTOR + 1460);
    pending.extend_from_slice(&first[..first.len().min(len)]);
    drop(first);
    let mut written = 0usize;
    let mut got = pending.len();
    let mut chunk = vec![0u8; 1460];
    loop {
        while pending.len() >= SECTOR || (got >= len && !pending.is_empty()) {
            let take = pending.len().min(SECTOR);
            if let Err(e) = check.feed(&pending[..take]) {
                return ota_abort(sock, base, written, 400, &alloc::format!("{e}")).await;
            }
            if let Err((status, m)) = ota_allowed() {
                return ota_abort(sock, base, written, status, m).await;
            }
            if let Err(e) = store::ota_write(base + written as u32, &pending[..take]).await {
                return ota_abort(sock, base, written, 500, &e).await;
            }
            written += take;
            pending.drain(..take);
        }
        if got >= len {
            break;
        }
        match with_timeout(IO_TIMEOUT, sock.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                // incomplete upload: the old slot stays active
                if written > 0 {
                    store::ota_invalidate(base).await;
                }
                return;
            }
            Ok(Ok(n)) => {
                let n = n.min(len - got); // never past Content-Length
                pending.extend_from_slice(&chunk[..n]);
                got += n;
            }
        }
    }
    if let Err(e) = check.finish() {
        return ota_abort(sock, base, written, 400, &alloc::format!("{e}")).await;
    }
    if let Err((status, m)) = ota_allowed() {
        return ota_abort(sock, base, written, status, m).await;
    }
    if let Err(e) = store::ota_activate().await {
        return ota_abort(sock, base, written, 500, &e).await;
    }
    let body = alloc::format!(r#"{{"ok":true,"written":{written},"rebooting":true}}"#);
    respond(sock, 200, "application/json", "", body.as_bytes()).await;
    let _ = with_timeout(Duration::from_secs(1), sock.flush()).await;
    Timer::after_millis(300).await;
    store::reboot().await
}
