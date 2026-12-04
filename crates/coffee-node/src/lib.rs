//! The whole product, minus plumbing.
//!
//! A [`Node`] owns the engine and everything around it: shot recording, the
//! profile library, configuration, the HTTP API (as a pure function of
//! method/path/body), telemetry events, and the binary formats for the per-tick
//! log ([`tlog`]) and stored shots ([`shotpack`]). The PC binary
//! and the ESP32 firmware are thin shells around the same `Node`:
//!
//! | Shell        | Frames from              | Storage         | HTTP server        |
//! |--------------|--------------------------|-----------------|--------------------|
//! | PC           | emulator (stdio/TCP)     | files           | axum -> `handle_http` |
//! | ESP32        | real pins / USB bridge   | RAM (flash TODO)| picoserve -> `handle_http` (with Wi-Fi) |
//!
//! Anything that changes behaviour belongs here, not in a shell.

#![no_std]
extern crate alloc;

pub mod history;
pub mod shotpack;
pub mod tlog;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use coffee_api::recorder::{Recorder, RecorderEvent};
use coffee_api::{Ack, Command, Info, ServerMsg, Shot, ShotMeta, Telemetry};
use coffee_core::engine::Command as EngCmd;
use coffee_core::{Engine, EngineConfig, Profile};
use coffee_io::{ActuatorFrame, SensorFrame};

/// Profiles every node ships with, compiled in so PC and ESP have the same library.
pub const BUILTIN_PROFILES: &[&str] = &[
    include_str!("../../../profiles/classic_9bar.json"),
    include_str!("../../../profiles/blooming.json"),
    include_str!("../../../profiles/flow_turbo.json"),
    include_str!("../../../profiles/magic_ristretto.json"),
];

const KEY_CONFIG: &str = "config.json";
const KEY_ACTIVE: &str = "active_profile";
const PREFIX_PROFILES: &str = "profiles/";
const PREFIX_SHOTS: &str = "shots/";

/// Key/value persistence. Keys look like paths (`profiles/x.json`).
pub trait Storage {
    fn load(&mut self, key: &str) -> Option<Vec<u8>>;
    fn save(&mut self, key: &str, data: &[u8]) -> Result<(), String>;
    /// Keys starting with `prefix`.
    fn list(&mut self, prefix: &str) -> Vec<String>;
}

impl<T: Storage + ?Sized> Storage for alloc::boxed::Box<T> {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        (**self).load(key)
    }
    fn save(&mut self, key: &str, data: &[u8]) -> Result<(), String> {
        (**self).save(key, data)
    }
    fn list(&mut self, prefix: &str) -> Vec<String> {
        (**self).list(prefix)
    }
}

/// In-memory storage (tests, emulator runs, and the ESP32 until flash storage lands).
#[derive(Default)]
pub struct MemStorage(pub BTreeMap<String, Vec<u8>>);

impl Storage for MemStorage {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        self.0.get(key).cloned()
    }
    fn save(&mut self, key: &str, data: &[u8]) -> Result<(), String> {
        self.0.insert(key.to_string(), data.to_vec());
        Ok(())
    }
    fn list(&mut self, prefix: &str) -> Vec<String> {
        self.0
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }
}

pub struct NodeOptions {
    pub info: Info,
    /// Shots kept in RAM (compressed, ~2.6 KB each) for the history API.
    pub max_shots: usize,
    /// Rolling telemetry history: samples kept and sample rate.
    pub history_capacity: usize,
    pub history_hz: f32,
    /// Also write each shot to storage.
    pub persist_shots: bool,
}

pub struct HttpResponse {
    pub status: u16,
    /// Always JSON.
    pub body: Vec<u8>,
}

/// An HTTP reply whose expensive part (JSON encoding of history, shots or the profile
/// library) hasn't been done yet. `Node::prepare_http` builds it while the caller holds the
/// node (cheap: owned copies only); `finish` encodes it after the node is released, so a big
/// request never holds up the control loop.
pub enum PreparedHttp {
    Done(HttpResponse),
    /// Raw history rows: encode with `HistorySnapshot::json` (streamed) or `finish`.
    History(history::HistorySnapshot),
    Shots(Vec<ShotMeta>),
    Shot(Shot),
    Profiles(Vec<Profile>),
    /// The reply needs a value that only storage has. `prepare_http` never reads storage
    /// itself (on the firmware a flash read must not run in the control loop): the caller
    /// reads `key` where reading is allowed and repeats the request through
    /// `Node::prepare_http_with` with the [`Loaded`] value. `handle_http` does this inline.
    Load { key: String },
}

/// A storage value read on behalf of a request (see [`PreparedHttp::Load`]).
pub struct Loaded {
    pub key: String,
    /// `None`: no such key.
    pub data: Option<Vec<u8>>,
}

impl PreparedHttp {
    pub fn finish(self) -> HttpResponse {
        match self {
            PreparedHttp::Done(r) => r,
            PreparedHttp::History(h) => HttpResponse { status: 200, body: h.to_json() },
            PreparedHttp::Shots(v) => json(200, &v),
            PreparedHttp::Shot(s) => json(200, &s),
            PreparedHttp::Profiles(v) => json(200, &v),
            PreparedHttp::Load { .. } => json(500, &Ack::err("storage read not resolved")),
        }
    }
}

/// Profiles a user can save to storage (built-ins and imported libraries don't count).
pub const MAX_USER_PROFILES: usize = 32;
/// Largest profile accepted, as JSON (the biggest community profile is ~4.6 KB).
pub const MAX_PROFILE_JSON: usize = 8 * 1024;
/// All saved profiles together, as JSON: bounds the RAM the library takes, and its flash.
pub const MAX_USER_PROFILE_BYTES: usize = 64 * 1024;

/// Where a shot is.
enum FoundShot {
    Found(Shot),
    Missing,
    /// Only storage has it: the caller must read this key.
    NeedLoad(String),
}

/// Why a profile wasn't saved.
enum SaveError {
    /// Over the library caps (count or bytes): HTTP 409.
    Full(String),
    /// The profile alone is over `MAX_PROFILE_JSON`: HTTP 413.
    TooLarge(String),
    /// Invalid profile or storage error: an `ok: false` ack.
    Other(String),
}

impl SaveError {
    fn into_string(self) -> String {
        match self {
            SaveError::Full(e) | SaveError::TooLarge(e) | SaveError::Other(e) => e,
        }
    }
}

pub struct Node<S: Storage> {
    pub engine: Engine,
    pub storage: S,
    opts: NodeOptions,
    recorder: Recorder,
    /// Recent shots, compressed with `shotpack`.
    shots: Vec<(ShotMeta, Vec<u8>)>,
    history: history::History,
    library: Vec<Profile>,
    telemetry: Telemetry,
    inputs: u8,
    events: Vec<ServerMsg>,
    last_telemetry_t: f64,
    /// Saved profiles: storage key -> JSON size (for the library caps).
    user_profiles: BTreeMap<String, usize>,
}

fn slug(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

impl<S: Storage> Node<S> {
    /// Build a node: built-in profiles, then user profiles and config from storage.
    pub fn new(mut storage: S, opts: NodeOptions) -> Self {
        let mut library: Vec<Profile> = BUILTIN_PROFILES
            .iter()
            .filter_map(|s| serde_json::from_str(s).ok())
            .collect();
        let mut user_profiles = BTreeMap::new();
        for key in storage.list(PREFIX_PROFILES) {
            let Some(b) = storage.load(&key) else { continue };
            user_profiles.insert(key, b.len());
            if let Some(p) = serde_json::from_slice::<Profile>(&b)
                .ok()
                .filter(|p| p.validate().is_ok())   // a corrupt or out-of-range stored profile is skipped
            {
                library.retain(|q| q.name != p.name);
                library.push(p);
            }
        }
        let cfg = storage
            .load(KEY_CONFIG)
            .and_then(|b| serde_json::from_slice::<EngineConfig>(&b).ok())
            .filter(|c| c.check().is_ok())        // out-of-range stored config: defaults
            .unwrap_or_default();
        let active = storage
            .load(KEY_ACTIVE)
            .and_then(|b| String::from_utf8(b).ok());
        let profile = active
            .and_then(|n| library.iter().find(|p| p.name == n).cloned())
            .or_else(|| library.first().cloned())
            .filter(|p| p.validate().is_ok())
            .unwrap_or_else(Profile::classic_9bar);
        let next_id = storage
            .list(PREFIX_SHOTS)
            .iter()
            .filter_map(|k| {
                k.trim_start_matches(PREFIX_SHOTS)
                    .trim_end_matches(".cshot")
                    .parse::<u32>()
                    .ok()
            })
            .max()
            .map(|m| m + 1)
            .unwrap_or(1);
        // Shots saved by earlier runs: the newest `max_shots` go back into the list.
        let mut keys: Vec<String> = storage
            .list(PREFIX_SHOTS)
            .into_iter()
            .filter(|k| k.ends_with(".cshot"))
            .collect();
        keys.sort();
        let skip = keys.len().saturating_sub(opts.max_shots);
        let shots: Vec<(ShotMeta, Vec<u8>)> = keys[skip..]
            .iter()
            .filter_map(|k| {
                let b = storage.load(k)?;
                let meta = shotpack::decode(&b)?.meta;
                Some((meta, b))
            })
            .collect();
        let history = history::History::new(opts.history_capacity, opts.history_hz);
        Self {
            engine: Engine::new(cfg, profile),
            storage,
            opts,
            recorder: Recorder::with_next_id(next_id),
            shots,
            history,
            library,
            telemetry: Telemetry::default(),
            inputs: 0,
            events: Vec::new(),
            last_telemetry_t: f64::NEG_INFINITY,
            user_profiles,
        }
    }

    pub fn info(&self) -> &Info {
        &self.opts.info
    }

    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    /// A new machine session (emulator handshake / bridge Hello): fresh engine
    /// state, same config and profile, ticked at the session's mains frequency.
    pub fn reset_session(&mut self, mains_hz: f32) {
        let mut cfg = self.engine.cfg.clone();
        cfg.mains_hz = mains_hz;
        self.engine = Engine::new(cfg, self.engine.profile.clone());
        self.last_telemetry_t = f64::NEG_INFINITY;
    }

    /// Replace the engine config (e.g. from a file on the command line). Not persisted.
    pub fn set_config(&mut self, cfg: EngineConfig) -> Result<(), &'static str> {
        self.engine.command(EngCmd::SetConfig(cfg))
    }

    /// Select a profile by name, or install one given directly. Not persisted.
    pub fn set_profile(&mut self, p: Profile) -> Result<(), &'static str> {
        self.engine.command(EngCmd::SetProfile(p))
    }

    /// Add read-only profiles (e.g. imported community libraries). Names already
    /// in the library (built-in or user-saved) win.
    pub fn extend_library(&mut self, profiles: impl IntoIterator<Item = Profile>) {
        for mut p in profiles {
            if let Some(existing) = self.library.iter().find(|q| q.name == p.name) {
                // Same name from a different author (e.g. Decent's and GaggiMate's
                // "Cremina"): keep both, disambiguated by author.
                if existing.author == p.author {
                    continue;
                }
                p.name = format!(
                    "{} ({})",
                    p.name,
                    p.author.as_deref().unwrap_or("community")
                );
                if self.library.iter().any(|q| q.name == p.name) {
                    continue;
                }
            }
            self.library.push(p);
        }
    }

    pub fn library(&self) -> &[Profile] {
        &self.library
    }

    /// One mains cycle.
    pub fn tick(&mut self, s: &SensorFrame) -> ActuatorFrame {
        let t = s.t_us as f64 * 1e-6;
        let a = self.engine.tick(s);
        let inputs_before = self.inputs;
        self.inputs = s.inputs;
        let flushing = self.engine.profile.name == coffee_core::Profile::FLUSH_NAME;
        self.history.observe(t, &a, flushing);
        let last = self.engine.last_shot();
        let profile = &self.engine.profile;
        let ev = self.recorder.observe(t, &a, profile, last);
        let mut force = false;
        match ev {
            // Flushes aren't shots: keep them out of history.
            Some(RecorderEvent::Started { .. }) | Some(RecorderEvent::Ended(_))
                if profile.name == coffee_core::Profile::FLUSH_NAME => {}
            Some(RecorderEvent::Started { id }) => {
                self.events.push(ServerMsg::ShotStarted {
                    id,
                    profile: profile.name.clone(),
                });
                force = true;
            }
            Some(RecorderEvent::Ended(shot))
                if shot.meta.profile == coffee_core::Profile::FLUSH_NAME => {}
            Some(RecorderEvent::Ended(shot)) => {
                self.events.push(ServerMsg::ShotEnded(shot.meta.clone()));
                let packed = shotpack::encode(&shot);
                if self.opts.persist_shots {
                    let _ = self
                        .storage
                        .save(&format!("{PREFIX_SHOTS}{:05}.cshot", shot.meta.id), &packed);
                }
                self.shots.push((shot.meta, packed));
                if self.shots.len() > self.opts.max_shots {
                    self.shots.remove(0);
                }
                force = true;
            }
            None => {}
        }
        // a lamp edge goes out at once, so the UI's front panel shows exactly what the pins do
        if force || a.lamps != self.telemetry.lamps || s.inputs != inputs_before || t - self.last_telemetry_t >= 0.04 {
            self.last_telemetry_t = t;
            self.telemetry = Telemetry::from_frame(t, &a, s.inputs, &self.engine.profile);
            self.events
                .push(ServerMsg::Telemetry(self.telemetry.clone()));
        }
        a
    }

    /// Events produced since the last call (telemetry at ~25 Hz of machine time,
    /// shot start/end). Shells forward these to WebSocket clients.
    pub fn drain_events(&mut self) -> Vec<ServerMsg> {
        core::mem::take(&mut self.events)
    }

    // ------------------------------------------------------------------ API

    fn ack(r: Result<(), impl Into<String>>) -> HttpResponse {
        json(
            200,
            &match r {
                Ok(()) => Ack::ok(),
                Err(e) => Ack::err(e),
            },
        )
    }

    /// The entire HTTP API. Shells pass requests through verbatim.
    pub fn handle_http(&mut self, method: &str, path: &str, body: &[u8]) -> HttpResponse {
        let mut r = self.prepare_http(method, path, body);
        if let PreparedHttp::Load { key } = r {
            let data = self.storage.load(&key);
            r = self.prepare_http_with(method, path, body, Some(&Loaded { key, data }));
        }
        r.finish()
    }

    /// Like `handle_http`, but leaves the JSON encoding of large replies to
    /// `PreparedHttp::finish`, to run after the caller releases the node, and never reads
    /// storage (see [`PreparedHttp::Load`]).
    pub fn prepare_http(&mut self, method: &str, path: &str, body: &[u8]) -> PreparedHttp {
        self.prepare_http_with(method, path, body, None)
    }

    /// `prepare_http`, repeated with the storage value an earlier attempt asked for.
    pub fn prepare_http_with(&mut self, method: &str, path: &str, body: &[u8], loaded: Option<&Loaded>) -> PreparedHttp {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let param = |name: &str| {
            query.split('&').find_map(|kv| {
                kv.split_once('=')
                    .filter(|(k, _)| *k == name)
                    .map(|(_, v)| v)
            })
        };
        let r = match (method, path) {
            ("GET", "/api/telemetry/history") => {
                let secs = param("seconds")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(600.0);
                return PreparedHttp::History(self.history.snapshot(secs));
            }
            ("GET", "/api/info") => json(200, &self.opts.info),
            ("GET", "/api/status") => json(200, &self.telemetry),
            ("POST", "/api/command") => match serde_json::from_slice::<Command>(body) {
                Ok(Command::SetReferenceShot { id }) => match self.find_shot(id, loaded) {
                    FoundShot::NeedLoad(key) => return PreparedHttp::Load { key },
                    FoundShot::Missing => Self::ack(Err("no such shot")),
                    FoundShot::Found(shot) => {
                        let r = self.set_reference(shot);
                        Self::ack(r)
                    }
                },
                Ok(c) => {
                    let r = self.command(c);
                    Self::ack(r)
                }
                Err(e) => json(400, &Ack::err(format!("bad command: {e}"))),
            },
            ("GET", "/api/profile") => json(200, &self.engine.profile),
            ("PUT", "/api/profile") => match serde_json::from_slice::<Profile>(body) {
                Ok(p) => match self.save_profile(p) {
                    Ok(()) => Self::ack(Ok::<(), String>(())),
                    Err(SaveError::Full(e)) => json(409, &Ack::err(e)),
                    Err(SaveError::TooLarge(e)) => json(413, &Ack::err(e)),
                    Err(SaveError::Other(e)) => Self::ack(Err(e)),
                },
                Err(e) => json(400, &Ack::err(format!("bad profile: {e}"))),
            },
            ("GET", "/api/profiles") => return PreparedHttp::Profiles(self.library.clone()),
            ("GET", "/api/config") => json(200, &self.engine.cfg),
            ("PUT", "/api/config") => match serde_json::from_slice::<EngineConfig>(body) {
                Ok(c) => {
                    let r = self
                        .engine
                        .command(EngCmd::SetConfig(c.clone()))
                        .map_err(String::from)
                        .and_then(|_| {
                            let b = serde_json::to_vec(&c).map_err(|e| e.to_string())?;
                            self.storage.save(KEY_CONFIG, &b)
                        });
                    Self::ack(r)
                }
                Err(e) => json(400, &Ack::err(format!("bad config: {e}"))),
            },
            ("GET", "/api/shots") => {
                return PreparedHttp::Shots(self.shots.iter().rev().map(|s| s.0.clone()).collect());
            }
            ("GET", "/api/shot/current") => match self.recorder.current() {
                Some(s) => return PreparedHttp::Shot(s.clone()),
                None => json(404, &Ack::err("not brewing")),
            },
            ("GET", p) if p.starts_with("/api/shots/") => {
                let id = p.trim_start_matches("/api/shots/").parse::<u32>().ok();
                match id.map(|id| self.find_shot(id, loaded)) {
                    Some(FoundShot::Found(s)) => return PreparedHttp::Shot(s),
                    Some(FoundShot::NeedLoad(key)) => return PreparedHttp::Load { key },
                    Some(FoundShot::Missing) | None => json(404, &Ack::err("no such shot")),
                }
            }
            _ => json(404, &Ack::err("no such endpoint")),
        };
        PreparedHttp::Done(r)
    }

    pub fn command(&mut self, c: Command) -> Result<(), String> {
        let r = match c {
            Command::StartBrew { force } => {
                use coffee_io::EngineState as S;
                let st = self.engine.state();
                if !force && st != S::Ready {
                    let t = &self.telemetry;
                    let why = match st {
                        S::Heating | S::Boot => format!(
                            "not ready yet: water {:.0}°C of {:.0}, group {:.0}% warm",
                            t.water_c.or(t.temp_c).unwrap_or(0.0),
                            t.setpoint_c,
                            t.heat_soak * 100.0
                        ),
                        S::Fault => String::from("machine is in a fault state"),
                        S::Standby => String::from("the machine is off: turn it on first"),
                        other => format!("machine is busy ({})", other.name()),
                    };
                    return Err(why);
                }
                self.engine.command(EngCmd::StartBrew)
            }
            Command::StopBrew => self.engine.command(EngCmd::StopBrew),
            Command::Wake => self.engine.command(EngCmd::Wake),
            Command::Standby => self.engine.command(EngCmd::Standby),
            Command::ClearFaults => self.engine.command(EngCmd::ClearFaults),
            Command::SetBrewTemp { c } => self.engine.command(EngCmd::SetBrewTemp(c)),
            Command::SetSteamTemp { c } => self.engine.command(EngCmd::SetSteamTemp(c)),
            Command::SelectProfile { name } => {
                match self.library.iter().find(|p| p.name == name).cloned() {
                    Some(p) => {
                        let r = self.engine.command(EngCmd::SetProfile(p));
                        if r.is_ok() {
                            let _ = self.storage.save(KEY_ACTIVE, name.as_bytes());
                        }
                        r
                    }
                    None => Err("no such profile"),
                }
            }
            // (the HTTP API routes this one itself, without reading storage in prepare_http)
            Command::SetReferenceShot { id } => {
                let shot = match self.find_shot(id, None) {
                    FoundShot::Found(s) => Some(s),
                    FoundShot::Missing => None,
                    FoundShot::NeedLoad(key) => self.storage.load(&key).and_then(|b| shotpack::decode(&b)),
                };
                return self.set_reference(shot.ok_or("no such shot")?);
            }
            Command::Flush { seconds } => self.engine.command(EngCmd::Flush(seconds)),
        };
        r.map_err(String::from)
    }

    /// A shot from RAM, or from a value the caller read from storage for this request;
    /// otherwise the key to read. Never touches storage itself.
    fn find_shot(&self, id: u32, loaded: Option<&Loaded>) -> FoundShot {
        if let Some(s) = self.shots.iter().find(|s| s.0.id == id) {
            return shotpack::decode(&s.1).map_or(FoundShot::Missing, FoundShot::Found);
        }
        let key = format!("{PREFIX_SHOTS}{id:05}.cshot");
        match loaded {
            Some(l) if l.key == key => l
                .data
                .as_deref()
                .and_then(shotpack::decode)
                .map_or(FoundShot::Missing, FoundShot::Found),
            _ => FoundShot::NeedLoad(key),
        }
    }

    fn set_reference(&mut self, shot: Shot) -> Result<(), String> {
        let r = shot
            .meta
            .mean_resistance
            .ok_or("that shot never reached extraction pressure")?;
        let mut p = self
            .library
            .iter()
            .find(|p| p.name == shot.meta.profile)
            .cloned()
            .ok_or("that shot's profile is no longer in the library")?;
        p.target_resistance = Some(r);
        let (key, b) = self.check_room(&p).map_err(SaveError::into_string)?;
        if self.engine.profile.name == p.name {
            self.engine
                .command(EngCmd::SetProfile(p.clone()))
                .map_err(String::from)?;
        }
        self.store_profile(p, key, &b)
    }

    /// The storage key and JSON for `p`, if the library has room for it (replacing a saved
    /// profile under the same key counts only the difference).
    fn check_room(&self, p: &Profile) -> Result<(String, Vec<u8>), SaveError> {
        let b = serde_json::to_vec(p).map_err(|e| SaveError::Other(e.to_string()))?;
        if b.len() > MAX_PROFILE_JSON {
            return Err(SaveError::TooLarge(format!(
                "profile is {} bytes of JSON; the limit is {MAX_PROFILE_JSON}",
                b.len()
            )));
        }
        let key = format!("{PREFIX_PROFILES}{}.json", slug(&p.name));
        let old = self.user_profiles.get(&key).copied();
        let count = self.user_profiles.len() + old.is_none() as usize;
        let bytes = self.user_profiles.values().sum::<usize>() - old.unwrap_or(0) + b.len();
        if count > MAX_USER_PROFILES || bytes > MAX_USER_PROFILE_BYTES {
            return Err(SaveError::Full(format!(
                "profile library full ({MAX_USER_PROFILES} saved profiles or {} KB): save over an existing one instead",
                MAX_USER_PROFILE_BYTES / 1024
            )));
        }
        Ok((key, b))
    }

    fn store_profile(&mut self, p: Profile, key: String, b: &[u8]) -> Result<(), String> {
        self.library.retain(|q| q.name != p.name);
        self.library.push(p);
        self.storage.save(&key, b)?;
        self.user_profiles.insert(key, b.len());
        Ok(())
    }

    fn save_profile(&mut self, p: Profile) -> Result<(), SaveError> {
        let (key, b) = self.check_room(&p)?;
        self.engine
            .command(EngCmd::SetProfile(p.clone()))
            .map_err(|e| SaveError::Other(e.into()))?;
        let name = p.name.clone();
        self.store_profile(p, key, &b).map_err(SaveError::Other)?;
        self.storage.save(KEY_ACTIVE, name.as_bytes()).map_err(SaveError::Other)
    }
}

fn json<T: serde::Serialize + ?Sized>(status: u16, v: &T) -> HttpResponse {
    HttpResponse {
        status,
        body: serde_json::to_vec(v).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coffee_core::sensors;
    use coffee_io::input;

    /// A node whose machine has been turned on through the API (v50: it boots into standby).
    fn node() -> Node<MemStorage> {
        let mut n = asleep_node();
        let r = n.handle_http("POST", "/api/command", br#"{"cmd":"wake"}"#);
        assert!(core::str::from_utf8(&r.body).unwrap().contains("\"ok\":true"));
        n
    }

    fn asleep_node() -> Node<MemStorage> {
        Node::new(
            MemStorage::default(),
            NodeOptions {
                info: Info {
                    name: "t".into(),
                    version: "0".into(),
                    platform: "test".into(),
                    emulated: true,
                    lab_url: None,
                },
                max_shots: 10,
                persist_shots: true,
                history_capacity: 600,
                history_hz: 5.0,
            },
        )
    }

    fn frame(i: u32, temp: f32, inputs: u8) -> SensorFrame {
        let cfg = EngineConfig::default();
        SensorFrame {
            cycle: i,
            t_us: (i as u64 * 50_000 + 1) / 3, // 60 Hz crystal grid
            // a thermocouple conversion with the board at 35 C (every tick: fine for these tests)
            tc_uv: Some(sensors::thermocouple_uv_for_c(&cfg.thermocouple, temp, 35.0).round() as i32),
            cj_cc: Some(3_500),
            pressure_mv: sensors::pressure_to_mv(&cfg.pressure_sensor, 0.0, 0.0).round() as u16,
            pressure_pp_mv: 15,
            scale_mg: 0,
            inputs,
        }
    }

    #[test]
    fn builtins_and_api_roundtrip() {
        let mut n = node();
        assert_eq!(n.library().len(), BUILTIN_PROFILES.len());
        let r = n.handle_http("GET", "/api/profiles", b"");
        assert_eq!(r.status, 200);
        let r = n.handle_http(
            "POST",
            "/api/command",
            br#"{"cmd":"select_profile","name":"Blooming"}"#,
        );
        assert!(
            core::str::from_utf8(&r.body)
                .unwrap()
                .contains("\"ok\":true")
        );
        assert_eq!(n.engine.profile.name, "Blooming");
        // Selection persists: a new node on the same storage starts on it.
        let st = core::mem::take(&mut n.storage);
        let n2 = Node::new(
            st,
            NodeOptions {
                info: n.opts.info.clone(),
                max_shots: 10,
                persist_shots: true,
                history_capacity: 600,
                history_hz: 5.0,
            },
        );
        assert_eq!(n2.engine.profile.name, "Blooming");
        assert_eq!(n.handle_http("GET", "/api/nope", b"").status, 404);
    }

    #[test]
    fn flush_runs_stops_and_is_not_a_shot() {
        let mut n = node();
        let mut i = 0;
        for _ in 0..300 {
            n.tick(&frame(i, 93.0, 0));
            i += 1;
        }
        let r = n.handle_http("POST", "/api/command", br#"{"cmd":"flush","seconds":2}"#);
        assert!(
            core::str::from_utf8(&r.body)
                .unwrap()
                .contains("\"ok\":true"),
            "{:?}",
            core::str::from_utf8(&r.body)
        );
        let mut saw_brewing = false;
        for _ in 0..1000 {
            let a = n.tick(&frame(i, 93.0, 0));
            saw_brewing |= a.status.state == coffee_io::EngineState::Brewing;
            i += 1;
        }
        assert!(saw_brewing);
        assert_eq!(
            n.recorder.next_id(),
            1,
            "a flush must not use up a shot number"
        );
        assert_eq!(
            n.engine.profile.name, "Classic 9 bar",
            "profile restored after flush"
        );
        assert_eq!(n.handle_http("GET", "/api/shots", b"").body, b"[]");
        assert!(
            !n.drain_events()
                .iter()
                .any(|e| matches!(e, ServerMsg::ShotEnded(_)))
        );
    }

    #[test]
    fn records_a_shot() {
        let mut n = node();
        let mut i = 0;
        for _ in 0..300 {
            n.tick(&frame(i, 93.0, 0));
            i += 1;
        }
        for _ in 0..200 {
            n.tick(&frame(i, 93.0, input::BREW));
            i += 1;
        }
        // Brew switch off, then the 4 s drip-settle window before the shot is filed.
        for _ in 0..600 {
            n.tick(&frame(i, 93.0, 0));
            i += 1;
        }
        let ev = n.drain_events();
        assert!(
            ev.iter()
                .any(|e| matches!(e, ServerMsg::ShotStarted { .. }))
        );
        assert!(ev.iter().any(|e| matches!(e, ServerMsg::ShotEnded(_))));
        let r = n.handle_http("GET", "/api/shots/1", b"");
        assert_eq!(r.status, 200);
        let h = n.handle_http("GET", "/api/telemetry/history?seconds=2", b"");
        let v: serde_json::Value = serde_json::from_slice(&h.body).unwrap();
        let k = v["t"].as_array().unwrap().len();
        assert!((9..=11).contains(&k), "2 s at 5 Hz, got {k}");
        assert!(n.storage.list("shots/").len() == 1);
        // Survives a restart: served from storage once it's gone from RAM.
        let st = core::mem::take(&mut n.storage);
        let mut n2 = Node::new(
            st,
            NodeOptions {
                info: n.opts.info.clone(),
                max_shots: 10,
                persist_shots: true,
                history_capacity: 600,
                history_hz: 5.0,
            },
        );
        assert_eq!(n2.handle_http("GET", "/api/shots/1", b"").status, 200);
        let list = String::from_utf8(n2.handle_http("GET", "/api/shots", b"").body).unwrap();
        assert!(
            list.contains("\"id\":1"),
            "stored shot missing from list after restart: {list}"
        );
    }

    #[test]
    fn boots_off_and_refuses_a_shot_until_woken() {
        let mut n = asleep_node();
        for i in 0..120 {
            n.tick(&frame(i, 93.0, 0));
        }
        assert_eq!(n.engine.state(), coffee_io::EngineState::Standby);
        let r = n.handle_http("POST", "/api/command", br#"{"cmd":"start_brew","force":true}"#);
        let body = String::from_utf8(r.body).unwrap();
        assert!(body.contains("\"ok\":false") && body.contains("standby"), "{body}");
        n.handle_http("POST", "/api/command", br#"{"cmd":"wake"}"#);
        for i in 120..240 {
            n.tick(&frame(i, 93.0, 0));
        }
        assert_ne!(n.engine.state(), coffee_io::EngineState::Standby);
        n.handle_http("POST", "/api/command", br#"{"cmd":"standby"}"#);
        n.tick(&frame(240, 93.0, 0));
        assert_eq!(n.engine.state(), coffee_io::EngineState::Standby);
    }

    /// Storage that counts reads, to prove `prepare_http` never touches it.
    #[derive(Default)]
    struct Counting(MemStorage, usize);

    impl Storage for Counting {
        fn load(&mut self, key: &str) -> Option<Vec<u8>> {
            self.1 += 1;
            self.0.load(key)
        }
        fn save(&mut self, key: &str, data: &[u8]) -> Result<(), String> {
            self.0.save(key, data)
        }
        fn list(&mut self, prefix: &str) -> Vec<String> {
            self.0.list(prefix)
        }
    }

    #[test]
    fn prepare_http_never_reads_storage() {
        let opts = || NodeOptions {
            info: Info { name: "t".into(), version: "0".into(), platform: "test".into(), emulated: true, lab_url: None },
            max_shots: 0, // nothing in RAM: every shot is in storage
            persist_shots: true,
            history_capacity: 60,
            history_hz: 5.0,
        };
        let mut st = Counting::default();
        let shot = Shot {
            meta: ShotMeta {
                id: 7,
                started_t: 0.0,
                profile: "Classic 9 bar".into(),
                duration_s: 25.0,
                weight_g: Some(36.0),
                pumped_ml: 50.0,
                end: "manual".into(),
                mean_resistance: Some(4.0),
                peak_pressure_bar: 9.0,
                advice: None,
            },
            phases: alloc::vec![],
            samples: alloc::vec![],
        };
        st.save("shots/00007.cshot", &shotpack::encode(&shot)).unwrap();
        let mut n = Node::new(st, opts());
        n.storage.1 = 0;
        // a missing id and a stored one: both ask for a read instead of doing it
        for path in ["/api/shots/99999", "/api/shots/7"] {
            match n.prepare_http("GET", path, b"") {
                PreparedHttp::Load { key } => assert!(key.starts_with("shots/")),
                _ => panic!("{path}: expected a Load"),
            }
        }
        let set_ref = br#"{"cmd":"set_reference_shot","id":7}"#;
        let PreparedHttp::Load { key } = n.prepare_http("POST", "/api/command", set_ref) else { panic!() };
        assert_eq!(n.storage.1, 0, "prepare_http read storage");
        // the second pass, with what the caller read
        let data = n.storage.0.load(&key);
        let r = n.prepare_http_with("POST", "/api/command", set_ref, Some(&Loaded { key, data })).finish();
        assert!(String::from_utf8(r.body).unwrap().contains("\"ok\":true"));
        assert_eq!(n.library().iter().find(|p| p.name == "Classic 9 bar").unwrap().target_resistance, Some(4.0));
        let r = n.prepare_http_with("GET", "/api/shots/99999", b"", Some(&Loaded { key: "shots/99999.cshot".into(), data: None }));
        assert_eq!(r.finish().status, 404);
        // handle_http resolves the read itself
        assert_eq!(n.handle_http("GET", "/api/shots/7", b"").status, 200);
        assert_eq!(n.handle_http("GET", "/api/shots/8", b"").status, 404);
    }

    #[test]
    fn profile_library_is_capped() {
        let mut n = node();
        let base: Profile = serde_json::from_str(BUILTIN_PROFILES[0]).unwrap();
        let put = |n: &mut Node<MemStorage>, name: &str| {
            let mut p = base.clone();
            p.name = name.into();
            n.handle_http("PUT", "/api/profile", &serde_json::to_vec(&p).unwrap())
        };
        for i in 0..MAX_USER_PROFILES {
            let r = put(&mut n, &format!("mine {i}"));
            assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        }
        let r = put(&mut n, "one too many");
        assert_eq!(r.status, 409);
        assert!(String::from_utf8(r.body).unwrap().contains("library full"));
        assert!(!n.library().iter().any(|p| p.name == "one too many"));
        // saving over an existing one still works
        assert_eq!(put(&mut n, "mine 3").status, 200);
        // a huge profile is refused on its own
        let mut big = base.clone();
        big.name = "x".repeat(MAX_PROFILE_JSON);
        let r = n.handle_http("PUT", "/api/profile", &serde_json::to_vec(&big).unwrap());
        assert_eq!(r.status, 413);
        // the caps survive a restart (sizes come back from storage)
        let st = core::mem::take(&mut n.storage);
        let mut n2 = Node::new(st, NodeOptions { info: n.opts.info.clone(), max_shots: 10, persist_shots: true, history_capacity: 60, history_hz: 5.0 });
        assert_eq!(put(&mut n2, "still too many").status, 409);
    }
}
