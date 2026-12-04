//! Shared state: the flash key/value store and network status. (The node itself is
//! owned by the control task; see `link.rs` for how the network side reaches it.)
//!
//! - The key/value store (`coffee_board::kv::SharedKv`) sits on the `storage` partition.
//!   Saves go to its RAM index and `flusher` writes them to flash a little later, one key
//!   at a time, and only while the machine isn't moving water (`BUSY`): an erase stalls
//!   the CPU for tens of milliseconds.
//! - No critical section is held across flash work: the flash side is behind an async lock
//!   that only the low-priority tasks here and in `net.rs` wait on. The control task never
//!   touches flash after start-up (the node's saves only update the RAM index, and its
//!   storage reads come back to the HTTP worker as `PreparedHttp::Load`).
//! - Wi-Fi credentials are a key in the same store (`wifi.json`).
//! - OTA writes go straight to the next app partition, via the store's flash.
//! - The running image is marked valid (for a rollback-capable bootloader) only after it
//!   has proven itself: see `validator`.

use alloc::string::String;
use coffee_board::KvStorage;
use coffee_board::kv::{Kv, SharedKv};
use coffee_node::Node;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, Ordering};
use critical_section::Mutex as CsMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embedded_storage::nor_flash::NorFlash;
use esp_bootloader_esp_idf::ota::OtaImageState;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::{self, DataPartitionSubType, PartitionType};
use esp_storage::FlashStorage;
use serde::{Deserialize, Serialize};
use static_cell::StaticCell;

pub type Flash = FlashStorage<'static>;
pub type Store = SharedKv<Flash>;
pub type NodeT = Node<KvStorage<'static, Flash>>;

static KV: StaticCell<Store> = StaticCell::new();
static KV_REF: CsMutex<Cell<Option<&'static Store>>> = CsMutex::new(Cell::new(None));

/// The machine is moving water (pump or valve on, a brew or hot-water draw, or within a few
/// seconds of one: `coffee_board::Activity`): flash erases wait, and an OTA upload aborts.
pub static BUSY: AtomicBool = AtomicBool::new(false);
/// OTA physical-presence gate: set by the control loop (coffee_board::OtaGate) only after the steam
/// rocker and then the brew rocker have been held on for 3 s with the pump and valve idle (in steam
/// mode the brew rocker does nothing, so normal use never arms it). Nobody on the network can flip a
/// rocker, so a LAN client can't replace the firmware.
pub static OTA_ARMED: AtomicBool = AtomicBool::new(false);
/// Wi-Fi credentials changed (console `wifi set` / `wifi clear`).
pub static WIFI_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

const KEY_WIFI: &str = "wifi.json";

#[derive(Serialize, Deserialize, Clone)]
pub struct WifiCreds {
    pub ssid: String,
    pub password: String,
}

/// Live network state for `status`.
#[derive(Clone, Default, Serialize)]
pub struct NetState {
    pub configured: bool,
    pub ssid: Option<String>,
    pub connected: bool,
    pub ip: Option<String>,
    pub rssi: Option<i32>,
    pub last_error: Option<String>,
}

pub static NET: CsMutex<RefCell<Option<NetState>>> = CsMutex::new(RefCell::new(None));

pub fn net_state() -> NetState {
    critical_section::with(|cs| NET.borrow_ref(cs).clone().unwrap_or_default())
}

pub fn update_net(f: impl FnOnce(&mut NetState)) {
    critical_section::with(|cs| {
        let mut n = NET.borrow_ref_mut(cs);
        f(n.get_or_insert_with(NetState::default));
    })
}

/// Open the key/value store on the `storage` partition. A missing partition table
/// means the board was flashed without `partitions.csv`: that panics with a clear
/// message over USB rather than running without storage. A corrupted store is
/// erased (settings lost, machine still works).
pub fn init(flash: esp_hal::peripherals::FLASH<'static>) -> &'static Store {
    let mut flash = FlashStorage::new(flash);
    let mut buf = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let range = {
        let pt = partitions::read_partition_table(&mut flash, &mut buf)
            .expect("no partition table: flash with `coffee flash` (uses partitions.csv)");
        let part = pt
            .find_partition(PartitionType::Data(DataPartitionSubType::Spiffs))
            .ok()
            .flatten()
            .expect("no `storage` partition: flash with `coffee flash` (uses partitions.csv)");
        part.offset()..part.offset() + part.len()
    };
    let kv = Kv::open(flash, range).expect("storage partition unusable");
    let store: &'static Store = KV.init(kv.into_shared());
    critical_section::with(|cs| KV_REF.borrow(cs).set(Some(store)));
    store
}

pub fn store() -> &'static Store {
    critical_section::with(|cs| KV_REF.borrow(cs).get()).expect("store not initialised")
}

pub async fn wifi_creds() -> Option<WifiCreds> {
    let b = store().get(KEY_WIFI).await?;
    serde_json::from_slice(&b).ok()
}

pub async fn set_wifi(c: Option<&WifiCreds>) -> Result<(), String> {
    match c {
        Some(c) => store().put(KEY_WIFI, &serde_json::to_vec(c).map_err(|e| alloc::format!("{e}"))?),
        None => store().remove(KEY_WIFI),
    }
    // Provisioning is a deliberate act: persist now, not at the next idle moment.
    flush_pending().await?;
    WIFI_CHANGED.signal(());
    Ok(())
}

/// Write every pending save, one key per step. Nothing here disables interrupts beyond a
/// single flash command, so the control loop keeps ticking (and feeding the watchdog)
/// between and during the steps.
async fn flush_pending() -> Result<(), String> {
    while store().flush_one().await.map_err(|e| alloc::format!("{e}"))? {
        Timer::after(Duration::from_millis(20)).await; // let the other tasks run between keys
    }
    Ok(())
}

/// Write pending saves to flash, one key at a time, while the machine isn't moving water.
#[embassy_executor::task]
pub async fn flusher() {
    loop {
        Timer::after(Duration::from_secs(2)).await;
        while !BUSY.load(Ordering::Relaxed) && store().pending() > 0 {
            if let Err(e) = store().flush_one().await {
                crate::usb::event(&alloc::format!(r#"{{"event":"storage_error","error":"{e}"}}"#));
                break;
            }
            Timer::after(Duration::from_millis(50)).await; // let the network breathe between erases
        }
    }
}

/// Flush everything and reset (pending saves survive the reboot).
pub async fn reboot() -> ! {
    let _ = flush_pending().await;
    esp_hal::system::software_reset()
}

/// Ticks the control loop must have completed before this image is called good (10 s).
const VALID_AFTER_TICKS: u32 = 600;
/// How long to wait for Wi-Fi to come up (when credentials are stored) before calling the
/// image good anyway: the network may simply be down.
const VALID_WIFI_TIMEOUT: Duration = Duration::from_secs(120);

/// Mark the running image valid once it has shown it works: the control loop has run
/// `VALID_AFTER_TICKS` ticks and (in machine mode, with credentials stored) Wi-Fi has
/// connected, or `VALID_WIFI_TIMEOUT` has passed.
///
/// With a rollback-enabled bootloader (`CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`) a fresh OTA
/// image boots in `PendingVerify`; if it resets before this runs (a crash, a watchdog reset,
/// a power cut), the bootloader marks it aborted and boots the previous image. The bootloader
/// espflash installs is built without rollback: it boots the newest valid slot regardless of
/// this state, so there a bad image stays until it is reflashed. See the README.
#[embassy_executor::task]
pub async fn validator() {
    let start = Instant::now();
    loop {
        Timer::after(Duration::from_secs(1)).await;
        let ticks_ok = crate::control::GOOD_TICKS.load(Ordering::Relaxed) >= VALID_AFTER_TICKS;
        let net = net_state();
        let net_ok = net.connected || !net.configured || start.elapsed() >= VALID_WIFI_TIMEOUT;
        if ticks_ok && net_ok {
            break;
        }
    }
    let r = store()
        .with_flash(|f| {
            let mut buf = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
            let mut ota = OtaUpdater::new(f, &mut buf).map_err(|e| alloc::format!("{e:?}"))?;
            match ota.current_ota_state() {
                Ok(OtaImageState::New | OtaImageState::PendingVerify) => {
                    ota.set_current_ota_state(OtaImageState::Valid).map_err(|e| alloc::format!("{e:?}"))?;
                    Ok("marked valid")
                }
                Ok(_) => Ok("already valid"),
                Err(e) => Err(alloc::format!("{e:?}")),
            }
        })
        .await;
    let msg = match r {
        Ok(m) => alloc::format!(r#"{{"event":"boot_valid","result":"{m}"}}"#),
        Err(e) => alloc::format!(r#"{{"event":"boot_valid","error":{e:?}}}"#),
    };
    crate::usb::event(&msg);
}

/// The app slot an OTA image goes to: (flash offset, size).
pub async fn ota_target() -> Result<(u32, u32), String> {
    store()
        .with_flash(|f| {
            let mut buf = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
            let sub = {
                let mut ota = OtaUpdater::new(f, &mut buf).map_err(|e| alloc::format!("no OTA partitions: {e:?}"))?;
                ota.next_partition().map_err(|e| alloc::format!("{e:?}"))?.1
            };
            let mut buf = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
            let pt = partitions::read_partition_table(f, &mut buf).map_err(|e| alloc::format!("{e:?}"))?;
            let e = pt
                .find_partition(PartitionType::App(sub))
                .map_err(|e| alloc::format!("{e:?}"))?
                .ok_or_else(|| String::from("next OTA slot missing"))?;
            Ok((e.offset(), e.len()))
        })
        .await
}

/// Erase-and-write one sector-aligned chunk of an OTA image (absolute address).
pub async fn ota_write(addr: u32, data: &[u8]) -> Result<(), String> {
    let sector = FlashStorage::SECTOR_SIZE;
    store()
        .with_flash(|f| {
            if addr.is_multiple_of(sector) {
                NorFlash::erase(f, addr, addr + sector).map_err(|e| alloc::format!("erase: {e:?}"))?;
            }
            // Pad the tail to the 4-byte write size with erased bytes.
            let mut tmp;
            let d = if data.len().is_multiple_of(4) {
                data
            } else {
                tmp = alloc::vec::Vec::from(data);
                tmp.resize(data.len().next_multiple_of(4), 0xFF);
                &tmp
            };
            NorFlash::write(f, addr, d).map_err(|e| alloc::format!("write: {e:?}"))
        })
        .await
}

/// An aborted upload: erase the slot's first sector, so the partial image there can never
/// pass for a bootable one (it was never activated; this makes that unambiguous).
pub async fn ota_invalidate(base: u32) {
    let sector = FlashStorage::SECTOR_SIZE;
    let _ = store().with_flash(|f| NorFlash::erase(f, base, base + sector)).await;
}

/// Switch the bootloader to the freshly written slot.
pub async fn ota_activate() -> Result<(), String> {
    store()
        .with_flash(|f| {
            let mut buf = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
            let mut ota = OtaUpdater::new(f, &mut buf).map_err(|e| alloc::format!("{e:?}"))?;
            ota.activate_next_partition().map_err(|e| alloc::format!("{e:?}"))?;
            ota.set_current_ota_state(OtaImageState::New).map_err(|e| alloc::format!("{e:?}"))
        })
        .await
}
