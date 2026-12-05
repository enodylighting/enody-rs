//! EP01 firmware update helpers.
//!
//! This module finds EP01 hosts on USB serial ports and asks the firmware on
//! each for its identifier and version. For the host chosen, it fetches the
//! versions offered to that identifier from `api.enody.lighting`, writes a
//! version's `recover` install with `espflash` through the chip's ROM
//! bootloader, and waits for the host to come back running that version.
//!
//! A host whose firmware does not answer reports no identifier, so no firmware
//! can be fetched for it. It can only be given a local image.
//!
//! Firmware older than [`crate::message::FIRMWARE_VERSION_MIN`] keeps its
//! settings in a layout only that version migrates. Updating such a host
//! writes `FIRMWARE_VERSION_MIN` first and waits for the host to come back
//! running it, then writes the version asked for.

use crate::{
    environment::Environment,
    host::remote::RemoteHost,
    message::{HostInfo, Version, FIRMWARE_VERSION_MIN},
    runtime::remote::RemoteRuntime,
    usb::serialport::{SerialPortBackend, SerialPortDevice},
    usb::UsbEnvironment,
    Error, Identifier,
};
use serde::Deserialize;
use std::{
    borrow::Cow,
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(1);
const FIRMWARE_FLASH_OFFSET: u32 = 0x0002_0000;
const API_URL: &str = "https://api.enody.lighting";
/// The API logs it beside the host, so its logs show which clients each host
/// is updated with.
const USER_AGENT: &str = concat!("enody/", env!("CARGO_PKG_VERSION"));

/// EP01's flash.
const FLASH_SIZE: u32 = 8 * 1024 * 1024;

/// `SPI_SET_PARAMS` for [`FLASH_SIZE`]. espflash sends the size only after it
/// detects the flash, which Secure Download Mode forbids, so there the ESP32-C6
/// ROM keeps its built-in 2 MiB. It then refuses `FLASH_BEGIN` for a region
/// that ends past 2 MiB with status `0x0106`, before it erases anything.
fn rom_flash_size() -> espflash::command::Command<'static> {
    espflash::command::Command::SpiSetParams {
        spi_params: espflash::flasher::SpiSetParams::default(FLASH_SIZE),
    }
}

/// `GET /hosts/{host}/firmware`.
#[derive(Deserialize)]
struct Offer {
    versions: Vec<FirmwareVersion>,
}

/// A firmware version `api.enody.lighting` offers a host.
#[derive(Clone, Debug, Deserialize)]
pub struct FirmwareVersion {
    version: String,
    installs: Vec<Install>,
}

/// The API's contract has a client skip an install whose method it does not
/// know.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
enum Install {
    Recover {
        regions: Vec<Region>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Deserialize)]
struct Region {
    name: String,
    offset: u32,
    length: u32,
    sha256: String,
    href: String,
}

impl FirmwareVersion {
    /// Returns the version string from the offer.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The version a host reports once it runs this version.
    fn parsed(&self) -> Result<Version, Error> {
        let version = &self.version;
        version
            .parse()
            .map_err(|_| Error::Debug(format!("Version {version} is not major.minor.patch")))
    }

    /// The regions of this version's `recover` install, in the order they are
    /// written.
    fn regions(&self) -> Result<&[Region], Error> {
        self.installs
            .iter()
            .find_map(|install| match install {
                Install::Recover { regions } => Some(regions.as_slice()),
                Install::Unknown => None,
            })
            .ok_or_else(|| Error::Debug(format!("{} has no recover install.", self.version)))
    }
}

enum ResolvedFirmware {
    LocalFile(PathBuf),
    /// Each version to write in turn, with its payloads.
    Releases(Vec<(Version, Vec<(u32, Vec<u8>)>)>),
}

/// Device selected for firmware update: any ESP USB Serial/JTAG host.
#[derive(Clone, Default)]
pub struct UpdateTarget {
    info: HostInfo,
    ports: Vec<(String, serialport::UsbPortInfo)>,
}

impl UpdateTarget {
    /// On Linux the `cdc_acm` kernel driver must be bound to the CDC ACM
    /// interfaces for `/dev/ttyACMx` to exist. If a previous rusb session
    /// detached the driver (or the VM host never triggered binding in the
    /// first place), we need to kick the driver into life.
    ///
    /// Strategy: open the device via rusb, which detaches the kernel driver
    /// and claims the interface, then immediately close and re-attach. After
    /// this the `cdc_acm` driver binds and the serial port appears.
    #[cfg(target_os = "linux")]
    fn ensure_serial_ports() {
        use crate::usb::rusb::RusbBackend;
        use crate::usb::UsbBackend;

        // Only kick if there are no serial ports yet.
        if SerialPortBackend::attached_ports()
            .map(|p| !p.is_empty())
            .unwrap_or(false)
        {
            return;
        }

        log::debug!("No serial ports found — attempting to bind cdc_acm via rusb cycle");
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(1);
        let Ok(backend) = RusbBackend::init(event_tx) else {
            return;
        };
        let Ok(devices) = backend.attached() else {
            return;
        };

        // For each matching device, open → claim → release → re-attach drivers.
        // The RusbDeviceConnection::open + close cycle handles this.
        for device in devices {
            // connect() opens the handle, detaches drivers, claims interface
            let rt_handle = match tokio::runtime::Handle::try_current() {
                Ok(h) => h,
                Err(_) => continue,
            };
            if let Err(e) = tokio::task::block_in_place(|| rt_handle.block_on(device.connect())) {
                log::debug!("Failed to connect for driver rebind: {:?}", e);
                continue;
            }
            // disconnect() releases interface and re-attaches kernel drivers
            let _ = tokio::task::block_in_place(|| rt_handle.block_on(device.disconnect()));
        }

        // Give the kernel a moment to bind cdc_acm and create tty devices
        std::thread::sleep(Duration::from_millis(100));

        let count = SerialPortBackend::attached_ports()
            .map(|p| p.len())
            .unwrap_or(0);
        log::debug!("After driver rebind: {} serial port(s) found", count);
    }

    /// Discover attached devices without querying firmware. Uses the USB
    /// serial number (MAC address) to deduplicate ports belonging to the same
    /// physical device. Returns targets with a nil host UUID and zero
    /// version — useful when firmware is broken and cannot respond to
    /// HostInfo queries.
    pub fn attached_raw() -> Vec<Self> {
        // On Linux, ensure the cdc_acm driver is bound so serial ports exist.
        #[cfg(target_os = "linux")]
        Self::ensure_serial_ports();

        let Ok(matches) = SerialPortBackend::attached_ports() else {
            return vec![];
        };

        let mut hosts = Vec::<Self>::new();
        for (port_name, port_info) in matches {
            // if we cannot get a valid serialnumber the USB device is not
            // reliable enough to attempt update
            let Some(serial) = port_info.serial_number.as_deref() else {
                continue;
            };

            // determine if the host already exists
            let mut existing_host = None;
            for host in hosts.iter_mut() {
                for (_, port_info) in &mut host.ports {
                    if Some(serial.into()) == port_info.serial_number {
                        existing_host = Some(host);
                        break;
                    }
                }
                if existing_host.is_some() {
                    break;
                }
            }

            // if the host doesn't exist, add to vec
            if existing_host.is_none() {
                hosts.push(UpdateTarget::default());
                existing_host = hosts.last_mut();
            }

            // add the port
            existing_host.unwrap().ports.push((port_name, port_info));
        }

        hosts
    }

    /// Discover attached devices and query each for its HostInfo.
    ///
    /// Calls [`attached_raw`](Self::attached_raw) to enumerate and
    /// deduplicate by serial number, then connects to each target to
    /// retrieve the firmware-reported host identifier and version.
    /// Targets that fail to respond retain the nil/zero defaults from
    /// `attached_raw`.
    pub async fn attached() -> Vec<Self> {
        let mut targets = Self::attached_raw();

        for target in &mut targets {
            let Some((port_name, port_info)) = target.ports.first() else {
                continue;
            };

            let device = SerialPortDevice::new(port_name.clone(), port_info.serial_number.clone());
            let runtime = RemoteRuntime::new(Box::new(device));
            if runtime.connect().await.is_err() {
                log::warn!("failed to connect to device: {:?}", port_info.serial_number);
                continue;
            }

            let host_result = tokio::time::timeout(
                CONNECTION_TIMEOUT,
                RemoteHost::from_runtime(runtime.clone()),
            )
            .await;

            let _ = runtime.disconnect().await;

            match host_result {
                Ok(Ok(host)) => {
                    target.info = HostInfo {
                        version: host.version(),
                        identifier: host.identifier(),
                    };
                }
                _ => {
                    log::warn!(
                        "failed to collect HostInfo from device: {:?}",
                        port_info.serial_number
                    );
                }
            }
        }

        targets
    }

    /// Returns the host metadata collected for this update target.
    pub fn info(&self) -> &HostInfo {
        &self.info
    }

    /// USB serial number of the device, on EP01 this is the ESP32-C6 MAC address
    pub fn mac_address(&self) -> Option<&str> {
        self.ports
            .first()
            .and_then(|(_, pi)| pi.serial_number.as_deref())
    }

    fn preferred_port(&self) -> (String, serialport::UsbPortInfo) {
        let mut sorted = self.ports.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));

        if let Some(preferred) = sorted.iter().find(|(name, _)| name.contains("/cu.")) {
            return preferred.clone();
        }

        sorted[0].clone()
    }

    /// Flashes a single firmware image at the default application offset.
    pub fn flash_firmware_image(&self, firmware_path: &Path) -> Result<(), Error> {
        let image = std::fs::read(firmware_path).map_err(|e| {
            Error::Debug(format!(
                "Failed to read firmware image {}: {e}",
                firmware_path.display()
            ))
        })?;
        self.flash_payloads(&[(FIRMWARE_FLASH_OFFSET, image)])
    }

    /// Flashes one or more `(offset, data)` payloads.
    pub fn flash_payloads(&self, payloads: &[(u32, Vec<u8>)]) -> Result<(), Error> {
        use espflash::cli::EspflashProgress;
        use espflash::connection::{Connection, ResetAfterOperation, ResetBeforeOperation};
        use espflash::flasher::Flasher;
        use espflash::image_format::Segment;
        use espflash::target::Chip;
        use serialport::FlowControl;

        if payloads.is_empty() {
            return Ok(());
        }

        let (port_name, port_info) = self.preferred_port();

        let serial = serialport::new(&port_name, 115_200)
            .flow_control(FlowControl::None)
            .open_native()
            .map_err(|e| Error::Debug(format!("Failed to open serial port {}: {e}", port_name)))?;

        let connection = Connection::new(
            serial,
            port_info.clone(),
            ResetAfterOperation::HardReset,
            ResetBeforeOperation::DefaultReset,
            115_200,
        );
        let mut flasher =
            Flasher::connect(connection, true, false, false, Some(Chip::Esp32c6), None).map_err(
                |e| {
                    Error::Debug(format!(
                        "Failed to connect with espflash on {}: {:?}",
                        port_name, e
                    ))
                },
            )?;
        if flasher.secure_download_mode() {
            flasher
                .connection()
                .command(rom_flash_size())
                .map_err(|e| {
                    Error::Debug(format!(
                        "The ROM did not take the flash size; nothing was written: {e:?}"
                    ))
                })?;
        }

        let mut progress = EspflashProgress::default();

        let mut segments = Vec::with_capacity(payloads.len());
        for (i, (offset, data)) in payloads.iter().enumerate() {
            println!(
                "  Writing payload {}/{} ({} bytes at offset {:#x})...",
                i + 1,
                payloads.len(),
                data.len(),
                offset
            );

            let mut segment = Segment {
                addr: *offset,
                data: Cow::Borrowed(data.as_slice()),
            };
            let size = segment.data.len();
            if size % 4 != 0 {
                segment.data.to_mut().resize(size + (4 - size % 4), 0xFF);
            }
            segments.push(segment);
        }

        flasher
            .write_bins_to_flash(&segments, &mut progress)
            .map_err(|e| Error::Debug(format!("Failed to flash firmware: {:?}", e)))?;

        drop(flasher);
        std::thread::sleep(Duration::from_millis(300));

        let serial = serialport::new(&port_name, 115_200)
            .flow_control(FlowControl::None)
            .open_native()
            .map_err(|e| {
                Error::Debug(format!("Failed to reopen serial port {}: {e}", port_name))
            })?;
        let mut connection = Connection::new(
            serial,
            port_info,
            ResetAfterOperation::HardReset,
            ResetBeforeOperation::NoResetNoSync,
            115_200,
        );
        connection.reset().map_err(|e| {
            Error::Debug(format!(
                "Failed to reset device into running mode after flash: {:?}",
                e
            ))
        })?;

        Ok(())
    }

    /// Fetches firmware versions available for this target.
    pub async fn available_firmware(&self) -> Result<Vec<FirmwareVersion>, Error> {
        fetch_firmware_offer(&self.info.identifier).await
    }

    /// Returns whether a version newer than the host runs is offered.
    pub async fn update_available(&self) -> Result<bool, Error> {
        let versions = fetch_firmware_offer(&self.info.identifier).await?;
        let current = &self.info.version;
        Ok(versions
            .iter()
            .any(|fv| fv.version.parse::<Version>().is_ok_and(|v| v > *current)))
    }

    /// Downloads, flashes, and verifies a specific firmware version: the host
    /// must come back running it. A host on firmware older than
    /// [`FIRMWARE_VERSION_MIN`] asked for a later version takes
    /// [`FIRMWARE_VERSION_MIN`] first, and must come back running that too.
    pub async fn update_device(&self, version: &str) -> Result<(), Error> {
        let api = Api::new()?;
        let versions = api.offer(&self.info.identifier).await?;
        let selected = versions
            .iter()
            .find(|fv| fv.version == version)
            .ok_or_else(|| Error::Debug(format!("Version {} not found", version)))?;
        for (version, payloads) in download_releases(&api, &self.info, &versions, selected).await? {
            self.install(&version, &payloads).await?;
        }
        Ok(())
    }

    /// Writes `payloads`, then waits for the host to come back running
    /// `version`.
    async fn install(&self, version: &Version, payloads: &[(u32, Vec<u8>)]) -> Result<(), Error> {
        println!("Flashing {} payload(s) of {version}...", payloads.len());
        self.flash_payloads(payloads)?;
        println!("Flash complete. Verifying {version}...");
        self.verify_running(Some(version)).await
    }

    /// Waits for the updated host to reappear over USB.
    pub async fn verify_updated_host(&self) -> Result<(), Error> {
        self.verify_running(None).await
    }

    /// Waits for the updated host to reappear over USB running `version`, or
    /// any version for `None`. A host that answers with another version still
    /// runs an image the write did not replace.
    async fn verify_running(&self, version: Option<&Version>) -> Result<(), Error> {
        let timeout = Duration::from_secs(30);
        let interval = Duration::from_secs(3);
        let start = Instant::now();
        let host_identifier = self.info.identifier;
        let mut running = None;

        loop {
            let environment = UsbEnvironment::new();
            for runtime in environment.runtimes() {
                let Ok(host) = runtime.host().await else {
                    continue;
                };

                if host.identifier() != host_identifier {
                    continue;
                }
                running = Some(host.version());
                if version.is_none_or(|version| *version == host.version()) {
                    println!(
                        "Verified hostInfo for {} (version {}).",
                        host.identifier(),
                        host.version()
                    );
                    return Ok(());
                }
            }

            if start.elapsed() >= timeout {
                break;
            }

            tokio::time::sleep(interval).await;
        }

        Err(Error::Debug(match (running, version) {
            (Some(running), Some(version)) => {
                format!("The host came back running {running}, not {version}.")
            }
            _ => "Timed out waiting for update verification.".into(),
        }))
    }
}

/// Fetches the firmware versions `api.enody.lighting` offers a host.
pub async fn fetch_firmware_offer(host_id: &Identifier) -> Result<Vec<FirmwareVersion>, Error> {
    Api::new()?.offer(host_id).await
}

/// `api.enody.lighting`, or a stand-in for it at `base`.
struct Api {
    base: reqwest::Url,
    client: reqwest::Client,
}

impl Api {
    fn new() -> Result<Self, Error> {
        Self::at(API_URL)
    }

    fn at(base: &str) -> Result<Self, Error> {
        let base = reqwest::Url::parse(base)
            .map_err(|e| Error::Debug(format!("Firmware API URL {base}: {e}")))?;
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| Error::Debug(format!("Failed to start an HTTP client: {e}")))?;
        Ok(Self { base, client })
    }

    /// `href`, resolved against the API, as it answers `GET` with 200.
    async fn get(&self, href: &str, accept: &str) -> Result<reqwest::Response, Error> {
        let url = self.base.join(href).map_err(|e| {
            log::debug!("Firmware href {href}: {e}");
            Error::Debug(format!("Failed to resolve {href}"))
        })?;
        let request = self.client.get(url.clone());
        let request = request.header(reqwest::header::ACCEPT, accept);
        let response = request.send().await.map_err(|e| {
            log::debug!("Firmware request error: {e}");
            Error::Debug(format!("Failed to fetch {url}"))
        })?;
        match response.status() {
            reqwest::StatusCode::OK => Ok(response),
            status => Err(Error::Debug(format!("Failed to fetch {url}: {status}"))),
        }
    }

    async fn offer(&self, host_id: &Identifier) -> Result<Vec<FirmwareVersion>, Error> {
        println!("Fetching the firmware offered to {host_id}...");
        let path = format!("/hosts/{host_id}/firmware");
        let response = self.get(&path, "application/json").await?;
        let offer: Offer = response.json().await.map_err(|e| {
            log::debug!("Firmware offer parse error: {e:?}");
            Error::Debug(format!("Failed to read the firmware offered at {path}"))
        })?;
        Ok(offer.versions)
    }

    async fn region(&self, region: &Region) -> Result<Vec<u8>, Error> {
        let response = self.get(&region.href, "application/octet-stream").await?;
        let data = response.bytes().await.map_err(|e| {
            log::debug!("Region read error for {}: {e}", region.href);
            Error::Debug(format!("Failed to download {}", region.name))
        })?;
        check_region(region, &data)?;
        Ok(data.to_vec())
    }
}

/// Refuses `data` unless it has the length and SHA-256 the offer gives
/// `region`.
fn check_region(region: &Region, data: &[u8]) -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let name = &region.name;
    if data.len() != region.length as usize {
        return Err(Error::Debug(format!(
            "Region {name} size mismatch: expected {} bytes, got {}",
            region.length,
            data.len()
        )));
    }
    let hash = format!("{:x}", Sha256::digest(data));
    if hash != region.sha256 {
        return Err(Error::Debug(format!(
            "Region {name} SHA-256 mismatch: expected {}, got {hash}",
            region.sha256
        )));
    }
    Ok(())
}

/// The offered versions to write in turn to take a host running `current` to
/// `selected`, each with the version the host then reports. Firmware older
/// than [`FIRMWARE_VERSION_MIN`] keeps its settings where only that version
/// moves them from, so such a host asked for a later version takes it first.
fn plan<'a>(
    current: &Version,
    versions: &'a [FirmwareVersion],
    selected: &'a FirmwareVersion,
) -> Result<Vec<(Version, &'a FirmwareVersion)>, Error> {
    let target = selected.parsed()?;
    if *current >= FIRMWARE_VERSION_MIN || target <= FIRMWARE_VERSION_MIN {
        return Ok(vec![(target, selected)]);
    }
    let bridge = versions
        .iter()
        .find(|fv| fv.version.parse::<Version>() == Ok(FIRMWARE_VERSION_MIN))
        .ok_or_else(|| {
            Error::Debug(format!(
                "Firmware {current} needs {FIRMWARE_VERSION_MIN} first, \
                 which is not offered."
            ))
        })?;
    Ok(vec![(FIRMWARE_VERSION_MIN, bridge), (target, selected)])
}

/// Downloads the `recover` install of each version [`plan`] writes to take
/// `host` to `selected`, each region checked against the offer, all before
/// anything is written.
async fn download_releases(
    api: &Api,
    host: &HostInfo,
    versions: &[FirmwareVersion],
    selected: &FirmwareVersion,
) -> Result<Vec<(Version, Vec<(u32, Vec<u8>)>)>, Error> {
    let plan = plan(&host.version, versions, selected)?;
    if plan.len() > 1 {
        let current = &host.version;
        println!(
            "Firmware {current} goes through {FIRMWARE_VERSION_MIN} first, \
             which moves its settings."
        );
    }
    let mut installs = Vec::new();
    for (version, entry) in plan {
        installs.push((version, entry.regions()?));
    }
    let mut releases = Vec::new();
    for (version, regions) in installs {
        println!("Downloading firmware version {version}...");
        let mut payloads = Vec::new();
        for region in regions {
            let (name, length, offset) = (&region.name, region.length, region.offset);
            println!("  Downloading {name} ({length} bytes at offset {offset:#x})...");
            payloads.push((offset, api.region(region).await?));
        }
        releases.push((version, payloads));
    }
    Ok(releases)
}

/// The offered versions a host can report, newest first, each with its index
/// in `versions`.
fn newest_first(versions: &[FirmwareVersion]) -> Vec<(usize, Version)> {
    let mut indexed: Vec<(usize, Version)> = versions
        .iter()
        .enumerate()
        .filter_map(|(i, fv)| fv.version.parse::<Version>().ok().map(|v| (i, v)))
        .collect();
    indexed.sort_by(|a, b| b.1.cmp(&a.1));
    indexed
}

/// The choice an empty answer makes from `newest_first`: the newest version,
/// and only when the host runs an older one, so that the default never takes
/// a host back to older firmware or writes the version it runs again.
fn default_choice(newest_first: &[(usize, Version)], current: &Version) -> Option<usize> {
    let (_, newest) = newest_first.first()?;
    (newest > current).then_some(1)
}

/// The version `answer` picks from `newest_first`, as its index in the offered
/// versions: the one it numbers, or [`default_choice`] when it is empty. `None`
/// picks nothing, and nothing is written.
fn choose(
    newest_first: &[(usize, Version)],
    current: &Version,
    answer: &str,
) -> Result<Option<usize>, Error> {
    let count = newest_first.len();
    let answer = answer.trim();
    let number = if answer.is_empty() {
        match default_choice(newest_first, current) {
            Some(number) => number,
            None => return Ok(None),
        }
    } else {
        answer.parse::<usize>().map_err(|_| {
            Error::Debug(format!(
                "Invalid selection '{answer}'. Expected a number between 1 and {count}."
            ))
        })?
    };
    if !(1..=count).contains(&number) {
        return Err(Error::Debug(format!(
            "Selection {number} is out of range. Expected 1..={count}."
        )));
    }
    Ok(Some(newest_first[number - 1].0))
}

fn select_firmware_version(
    versions: &[FirmwareVersion],
    current_version: &Version,
) -> Result<Option<usize>, Error> {
    if versions.is_empty() {
        return Err(Error::Debug("No firmware is offered for this host.".into()));
    }

    let indexed = newest_first(versions);
    if indexed.is_empty() {
        return Err(Error::Debug(
            "No firmware versions with valid semver found.".into(),
        ));
    }

    let default = default_choice(&indexed, current_version);

    println!("Available firmware versions:");
    for (display_idx, (orig_idx, ver)) in indexed.iter().enumerate() {
        let mut markers = Vec::new();
        if default == Some(display_idx + 1) {
            markers.push("recommended");
        }
        if ver == current_version {
            markers.push("current");
        }
        let marker_str = if markers.is_empty() {
            String::new()
        } else {
            format!(" ({})", markers.join(", "))
        };
        println!(
            "  {}. {}{}",
            display_idx + 1,
            versions[*orig_idx].version,
            marker_str
        );
    }

    if default.is_none() {
        println!("Nothing newer than {current_version} is offered.");
    }
    let range = match (indexed.len(), default) {
        (1, Some(_)) => " [default: 1]".into(),
        (1, None) => " [1, default: none]".into(),
        (count, Some(_)) => format!(" [1-{count}, default: 1]"),
        (count, None) => format!(" [1-{count}, default: none]"),
    };
    print!("Select version{}: ", range);
    io::stdout()
        .flush()
        .map_err(|e| Error::Debug(format!("Failed to flush stdout: {e}")))?;

    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error::Debug(format!("Failed to read version selection: {e}")))?;

    choose(&indexed, current_version, &line)
}

async fn resolve_firmware(
    host: &HostInfo,
    firmware: Option<PathBuf>,
) -> Result<Option<ResolvedFirmware>, Error> {
    if let Some(path) = firmware {
        let absolute_path = std::fs::canonicalize(&path).map_err(|e| {
            Error::Debug(format!(
                "Failed to resolve firmware image path {}: {e}",
                path.display()
            ))
        })?;
        if !absolute_path.is_file() {
            return Err(Error::Debug(format!(
                "Firmware image path is not a file: {}",
                absolute_path.display()
            )));
        }
        return Ok(Some(ResolvedFirmware::LocalFile(absolute_path)));
    }

    let api = Api::new()?;
    let versions = api.offer(&host.identifier).await?;
    let Some(selected) = select_firmware_version(&versions, &host.version)? else {
        return Ok(None);
    };
    let releases = download_releases(&api, host, &versions, &versions[selected]).await?;
    Ok(Some(ResolvedFirmware::Releases(releases)))
}

fn select_update_target(mut hosts: Vec<UpdateTarget>) -> Result<UpdateTarget, Error> {
    if hosts.is_empty() {
        return Err(Error::Debug("No EP01 devices available.".into()));
    }

    // print selection prompt to screen
    println!("Available devices:");
    for (idx, host) in hosts.iter().enumerate() {
        println!(
            "  {}. {} (version {})",
            idx + 1,
            host.info.identifier,
            host.info.version
        );
    }
    let selection_counter = if hosts.len() > 1 {
        format!(" [1-{}", hosts.len())
    } else {
        "".into()
    };
    print!("Select device{}: ", selection_counter);
    io::stdout()
        .flush()
        .map_err(|e| Error::Debug(format!("Failed to flush stdout for selection prompt: {e}")))?;

    // wait for user selection
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error::Debug(format!("Failed to read host selection: {e}")))?;

    // parse user input
    let parsed = line.trim().parse::<usize>().map_err(|_| {
        Error::Debug(format!(
            "Invalid selection '{}'. Expected a number between 1 and {}.",
            line.trim(),
            hosts.len()
        ))
    })?;

    if parsed < 1 || parsed > hosts.len() {
        return Err(Error::Debug(format!(
            "Selection {} is out of range. Expected 1..={}.",
            parsed,
            hosts.len()
        )));
    }

    let selected_index = parsed - 1;
    Ok(hosts.remove(selected_index))
}

/// Interactive firmware update flow used by the CLI.
pub async fn update_remote_host(firmware: Option<PathBuf>, force: bool) -> Result<(), Error> {
    let hosts = UpdateTarget::attached().await;

    // Warn about unresponsive devices (nil identifier means HostInfo query failed)
    let unresponsive: Vec<&UpdateTarget> = hosts
        .iter()
        .filter(|h| h.info().identifier == Identifier::nil())
        .collect();

    if !unresponsive.is_empty() && !force {
        println!("Warning: The following device(s) did not respond to host identification:");
        for host in &unresponsive {
            let mac = host.mac_address().unwrap_or("unknown");
            println!("  - MAC address: {}", mac);
        }
        println!("Verify only EP01 devices are attached to this computer before force updating.");
        print!("Continue? [y/N]: ");
        io::stdout()
            .flush()
            .map_err(|e| Error::Debug(format!("Failed to flush stdout: {e}")))?;

        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|e| Error::Debug(format!("Failed to read confirmation: {e}")))?;

        let trimmed = line.trim();
        if !trimmed.eq_ignore_ascii_case("y") {
            println!("Update aborted.");
            return Ok(());
        }
    }

    let selected_host = select_update_target(hosts)?;
    let host_info = selected_host.info.clone();
    let host_identifier = host_info.identifier;
    let current_version = &host_info.version;
    println!(
        "Updating host {} (current version {}).",
        host_identifier, current_version
    );

    let Some(resolved) = resolve_firmware(&host_info, firmware).await? else {
        println!("Nothing written: {host_identifier} stays on {current_version}.");
        return Ok(());
    };

    match &resolved {
        ResolvedFirmware::LocalFile(path) => {
            println!("Using firmware image {}.", path.display());
            println!("Flashing selected device...");
            selected_host.flash_firmware_image(path)?;
            println!("Flash complete. Verifying update...");
            selected_host.verify_updated_host().await?;
        }
        ResolvedFirmware::Releases(releases) => {
            for (version, payloads) in releases {
                selected_host.install(version, payloads).await?;
            }
        }
    }

    println!("Update verified.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    const HOST: &str = "01234567-89ab-4cde-8f01-23456789abcd";

    #[test]
    fn the_rom_hears_eight_mebibytes() {
        let mut frame = Vec::new();
        rom_flash_size().write(&mut frame).unwrap();
        // The ROM takes SPI_SET_PARAMS only with a 24-byte payload, total size second.
        assert_eq!(frame[..4], [0, 0x0b, 24, 0]);
        assert_eq!(frame[12..16], 0x0080_0000u32.to_le_bytes());
    }

    /// Answers a `GET` of each path in `routes` with its body, and of any
    /// other with 404, on a loopback port, one connection per request.
    /// Returns the port's URL and the head of every request.
    fn serve(routes: Vec<(String, Vec<u8>)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = String::new();
                let mut reader = BufReader::new(&stream);
                while reader.read_line(&mut head).unwrap_or(0) > 2 {}
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                seen.lock().unwrap().push(head);
                let (status, body) = match routes.iter().find(|(route, _)| *route == path) {
                    Some((_, body)) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", &[][..]),
                };
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (url, heads)
    }

    /// An offer as `api.enody.lighting` writes one, with a member and a method
    /// this client does not know, and the bytes served for its regions: 0.3.0's
    /// app is not the one the offer names.
    fn stand_in() -> Vec<(String, Vec<u8>)> {
        let offer = r#"{"versions": [
            {"version": "0.3.1", "secure_version": 0, "href": "/hosts/{host}/firmware/0.3.1",
             "installs": [
                {"method": "update", "slots": [{"offset": 3276800, "length": 4}]},
                {"method": "recover", "regions": [
                    {"name": "bootloader", "offset": 0, "length": 4, "sha256": "{boot}",
                     "href": "/hosts/{host}/firmware/0.3.1/regions/0x0", "treatment": "signed"},
                    {"name": "app", "offset": 131072, "length": 4, "sha256": "{app}",
                     "href": "/hosts/{host}/firmware/0.3.1/regions/0x20000"}]}]},
            {"version": "0.3.0", "secure_version": 0, "href": "/hosts/{host}/firmware/0.3.0",
             "installs": [{"method": "recover", "regions": [
                    {"name": "app", "offset": 131072, "length": 4, "sha256": "{app}",
                     "href": "/hosts/{host}/firmware/0.3.0/regions/0x20000"}]}]}],
          "links": {"host": "/hosts/{host}"}}"#;
        let sha256 = |data: &[u8]| format!("{:x}", Sha256::digest(data));
        let offer = offer
            .replace("{host}", HOST)
            .replace("{boot}", &sha256(b"boot"))
            .replace("{app}", &sha256(b"app!"));
        let path = |rest: &str| format!("/hosts/{HOST}/firmware{rest}");
        vec![
            (path(""), offer.into_bytes()),
            (path("/0.3.1/regions/0x0"), b"boot".to_vec()),
            (path("/0.3.1/regions/0x20000"), b"app!".to_vec()),
            (path("/0.3.0/regions/0x20000"), b"app?".to_vec()),
        ]
    }

    #[tokio::test]
    async fn an_offer_is_read_as_the_contract_says() {
        let (url, _) = serve(stand_in());
        let versions = Api::at(&url).unwrap().offer(&HOST.parse().unwrap()).await;
        let versions = versions.unwrap();
        let listed: Vec<&str> = versions.iter().map(FirmwareVersion::version).collect();
        assert_eq!(listed, ["0.3.1", "0.3.0"]);
        let offsets = |version: &FirmwareVersion| -> Vec<u32> {
            let regions = version.regions().unwrap();
            regions.iter().map(|region| region.offset).collect()
        };
        assert_eq!(offsets(&versions[0]), [0, 0x20000]);
        assert_eq!(offsets(&versions[1]), [0x20000]);
    }

    #[tokio::test]
    async fn an_install_downloads_only_as_offered() {
        let (url, heads) = serve(stand_in());
        let api = Api::at(&url).unwrap();
        let identifier = HOST.parse().unwrap();
        let versions = api.offer(&identifier).await.unwrap();
        let host = |version: &str| HostInfo {
            identifier,
            version: version.parse().unwrap(),
        };
        let (current, older) = (host("0.3.0"), host("0.2.5"));
        let releases = download_releases(&api, &current, &versions, &versions[0]);
        let payloads = vec![(0, b"boot".to_vec()), (0x20000, b"app!".to_vec())];
        assert_eq!(releases.await.unwrap(), [(Version::new(0, 3, 1), payloads)]);
        let changed = |result: Result<_, Error>| match result {
            Err(Error::Debug(e)) => e.starts_with("Region app SHA-256"),
            _ => false,
        };
        let direct = download_releases(&api, &current, &versions, &versions[1]);
        assert!(changed(direct.await));
        let bridged = download_releases(&api, &older, &versions, &versions[0]);
        assert!(changed(bridged.await));

        let heads = heads.lock().unwrap();
        let paths: Vec<&str> = heads.iter().filter_map(|h| h.split(' ').nth(1)).collect();
        let fetched = ["", "/0.3.1/regions/0x0", "/0.3.1/regions/0x20000"];
        let refused = ["/0.3.0/regions/0x20000"; 2];
        let expected: Vec<String> = [&fetched[..], &refused[..]]
            .concat()
            .iter()
            .map(|rest| format!("/hosts/{HOST}/firmware{rest}"))
            .collect();
        assert_eq!(paths, expected);
        let offer = heads[0].to_lowercase();
        assert!(offer.contains("accept: application/json\r\n"));
        let agent = concat!("user-agent: enody/", env!("CARGO_PKG_VERSION"), "\r\n");
        assert!(heads.iter().all(|head| head.to_lowercase().contains(agent)));
    }

    #[test]
    fn a_region_is_the_bytes_the_offer_names() {
        let region = Region {
            name: "app".into(),
            offset: 0x20000,
            length: 4,
            sha256: format!("{:x}", Sha256::digest(b"app!")),
            href: String::new(),
        };
        assert!(check_region(&region, b"app!").is_ok());
        assert!(check_region(&region, b"app").is_err());
        assert!(check_region(&region, b"app?").is_err());
    }

    fn offered(versions: &[&str]) -> Vec<FirmwareVersion> {
        let entry = |version: &&str| FirmwareVersion {
            version: version.to_string(),
            installs: Vec::new(),
        };
        versions.iter().map(entry).collect()
    }

    /// The entries [`plan`] writes, by name, after checking that each reports
    /// the version it is named for.
    fn planned(current: &str, versions: &[FirmwareVersion], selected: &str) -> Option<Vec<String>> {
        let selected = versions.iter().find(|fv| fv.version == selected).unwrap();
        let plan = plan(&current.parse().unwrap(), versions, selected).ok()?;
        let named = |(version, fv): (Version, &FirmwareVersion)| {
            assert_eq!(version.to_string(), fv.version);
            fv.version.clone()
        };
        Some(plan.into_iter().map(named).collect())
    }

    #[test]
    fn older_firmware_goes_through_the_minimum() {
        let versions = offered(&["0.3.1", "0.3.0", "0.2.5"]);
        let bridged = planned("0.2.5", &versions, "0.3.1").unwrap();
        assert_eq!(bridged, ["0.3.0", "0.3.1"]);
        // One write when the minimum is the version asked for, when the host
        // runs it or later, and when the host stays below it.
        assert_eq!(planned("0.2.5", &versions, "0.3.0").unwrap(), ["0.3.0"]);
        assert_eq!(planned("0.3.0", &versions, "0.3.1").unwrap(), ["0.3.1"]);
        assert_eq!(planned("0.2.4", &versions, "0.2.5").unwrap(), ["0.2.5"]);
    }

    #[test]
    fn older_firmware_takes_nothing_without_the_minimum() {
        let versions = offered(&["0.3.1", "0.2.5", "latest"]);
        assert_eq!(planned("0.2.5", &versions, "0.3.1"), None);
        assert_eq!(planned("0.3.0", &versions, "0.3.1").unwrap(), ["0.3.1"]);
        // Nothing could check that a host came back running it.
        assert_eq!(planned("0.3.0", &versions, "latest"), None);
    }

    #[test]
    fn the_default_never_goes_back() {
        let versions = offered(&["0.3.0", "0.3.1", "0.2.5"]);
        let indexed = newest_first(&versions);
        let chosen = |current: &str| {
            let choice = choose(&indexed, &current.parse().unwrap(), "\n").unwrap()?;
            Some(versions[choice].version.as_str())
        };
        assert_eq!(chosen("0.3.0"), Some("0.3.1"));
        assert_eq!(chosen("0.2.3"), Some("0.3.1"));
        assert_eq!(chosen("0.3.1"), None);
        assert_eq!(chosen("0.3.97"), None);
    }

    #[test]
    fn a_number_picks_any_offered_version() {
        let versions = offered(&["0.3.0", "0.3.1", "0.2.5"]);
        let indexed = newest_first(&versions);
        let current = "0.3.97".parse().unwrap();
        let chosen = |answer: &str| {
            let choice = choose(&indexed, &current, answer)?;
            Ok::<_, Error>(choice.map(|choice| versions[choice].version.as_str()))
        };
        assert_eq!(chosen("3\n").unwrap(), Some("0.2.5"));
        assert_eq!(chosen(" 1 ").unwrap(), Some("0.3.1"));
        assert!(chosen("0").is_err());
        assert!(chosen("4").is_err());
        assert!(chosen("latest").is_err());
    }
}
