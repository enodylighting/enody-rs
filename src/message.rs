//! Shared command/event protocol and topology wire types.
//!
//! All remote transports exchange [`crate::message::Message`] values. Commands carry a command
//! UUID in [`crate::message::CommandMessage::identifier`], and response events use that UUID as
//! their [`crate::message::EventMessage::context`] so `runtime::remote::RemoteRuntime`
//! can match replies to pending commands.

#![allow(clippy::large_enum_variant)]
use alloc::boxed::Box;
use core::{ops::RangeInclusive, time::Duration};

use heapless::{String, Vec};
use serde::{Deserialize, Serialize};

use crate::{spectral::SpectralSample, subject::Filter, Identifier, Measurement};

/// Maximum number of spectral samples returned by one sample-batch response.
pub const SPECTRAL_SAMPLE_BATCH_SIZE: usize = 32;
const LOG_EVENT_BUFFER_SIZE: usize = 256;

/// Target luminous flux.
#[derive(Clone, Debug, PartialEq, PartialOrd, Deserialize, Serialize)]
pub enum Flux {
    /// Relative flux, usually normalized between `0.0` and `1.0`.
    Relative(Measurement),
}

/// CIE 1931 xy chromaticity coordinate.
#[derive(Clone, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Chromaticity {
    /// CIE x coordinate.
    pub x: Measurement,
    /// CIE y coordinate.
    pub y: Measurement,
}

/// Requested output configuration for a fixture or source.
#[derive(Clone, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum Configuration {
    /// Flux-only command without a new color target.
    Flux,
    /// Blackbody color temperature in kelvin.
    Blackbody(Measurement),
    /// Chromaticity target.
    Chromatic(Chromaticity),
    /// Spectral target mode.
    Spectral,
    /// Manual emitter mix mode.
    Manual,
}

/// Interpolation mode for a long-running transition.
///
/// Transition commands are sent as a single protocol message. The receiving
/// runtime performs the interpolation locally and reports start and end events
/// with the original command context.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum TransitionMethod {
    /// Linearly interpolate from the current state to the target over `Duration`.
    Linear(Duration),
}

impl TransitionMethod {
    /// Returns the wall-clock duration of this transition method.
    pub fn duration(&self) -> Duration {
        match self {
            Self::Linear(duration) => *duration,
        }
    }
}

/// A target state plus the interpolation method used to reach it.
///
/// `State` is usually [`FixtureState`] or [`SourceState`]. The transition does
/// not include a starting state because the runtime samples the current state
/// when the command arrives and reports it in `TransitionStart`.
#[derive(Clone, Debug, PartialEq, PartialOrd, Deserialize, Serialize)]
pub struct Transition<State> {
    /// Target state at the end of the transition.
    pub target: State,
    /// Interpolation method used between the sampled current state and target.
    pub method: TransitionMethod,
}

/// Semantic firmware or protocol version.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Version {
    major: u8,
    minor: u8,
    patch: u16,
}

/// The oldest firmware this SDK speaks to. Older firmware numbers its commands
/// differently and would misread them, but it answers [`HostCommand::Info`] the
/// same way, so a client can tell it apart and update it over USB.
pub const FIRMWARE_VERSION_MIN: Version = Version::new(0, 3, 0);

impl Version {
    /// Creates a version from major, minor, and patch components.
    pub const fn new(major: u8, minor: u8, patch: u16) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl core::fmt::Display for Version {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl core::str::FromStr for Version {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split('.');
        let major = parts
            .next()
            .ok_or("missing major")?
            .parse::<u8>()
            .map_err(|_| "invalid major")?;
        let minor = parts
            .next()
            .ok_or("missing minor")?
            .parse::<u8>()
            .map_err(|_| "invalid minor")?;
        let patch = parts
            .next()
            .ok_or("missing patch")?
            .parse::<u16>()
            .map_err(|_| "invalid patch")?;
        if parts.next().is_some() {
            return Err("too many version parts");
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

/// Top-level wire message sent over a transport.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Message {
    /// Command sent to a runtime or resource.
    Command(CommandMessage),
    /// Event sent by a runtime or resource.
    Event(EventMessage),
}

/// Command envelope with routing and response-correlation metadata.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CommandMessage {
    /// Unique command identifier.
    pub identifier: Identifier,
    /// Optional parent command identifier.
    pub context: Option<Identifier>,
    /// Optional resource identifier targeted by this command.
    pub resource: Option<Identifier>,
    /// Command payload.
    pub command: Command,
}

impl CommandMessage {
    /// Creates a root command with a new identifier and no parent context.
    pub fn root(command: Command, resource: Option<Identifier>) -> Self {
        Self {
            identifier: uuid::Uuid::new_v4(),
            context: None,
            resource,
            command,
        }
    }

    /// Creates a child command whose context is this command's identifier.
    pub fn child(&self, command: Command, resource: Option<Identifier>) -> Self {
        Self {
            identifier: uuid::Uuid::new_v4(),
            context: Some(self.identifier),
            resource,
            command,
        }
    }

    /// Returns this command's unique identifier.
    pub fn identifier(&self) -> &Identifier {
        &self.identifier
    }

    /// Returns the parent command context, if any.
    pub fn context(&self) -> Option<Identifier> {
        self.context
    }

    /// Returns the targeted resource identifier, if any.
    pub fn resource(&self) -> Option<Identifier> {
        self.resource
    }

    /// Returns the command payload.
    pub fn action(&self) -> &Command {
        &self.command
    }
}

/// Command payload grouped by protocol resource.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Command {
    /// Internal command reserved for implementation use.
    Internal,
    /// Host-level command.
    Host(HostCommand),
    /// Runtime-level command.
    Runtime(RuntimeCommand),
    /// Environment-level command.
    Environment(EnvironmentCommand),
    /// Fixture-level command.
    Fixture(FixtureCommand),
    /// Source-level command.
    Source(SourceCommand),
    /// Emitter-level command.
    Emitter(EmitterCommand),
}

/// Event envelope with routing and command-correlation metadata.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EventMessage {
    /// Unique event identifier.
    pub identifier: Identifier,
    /// Command identifier this event responds to, if any.
    pub context: Option<Identifier>,
    /// Resource identifier that emitted the event, if any.
    pub resource: Option<Identifier>,
    /// Event payload.
    pub event: Event,
}

impl EventMessage {
    /// Creates a response event for a command, preserving the command's resource.
    pub fn response_to(command: &CommandMessage, event: Event) -> Self {
        Self {
            identifier: uuid::Uuid::new_v4(),
            context: Some(command.identifier),
            resource: command.resource,
            event,
        }
    }
}

/// Event payload grouped by protocol resource.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Event {
    /// Error response.
    Error(crate::Error),
    /// Internal event reserved for implementation use.
    Internal,
    /// Host-level event.
    Host(HostEvent),
    /// Runtime-level event.
    Runtime(RuntimeEvent),
    /// Environment-level event.
    Environment(EnvironmentEvent),
    /// Fixture-level event.
    Fixture(FixtureEvent),
    /// Source-level event.
    Source(SourceEvent),
    /// Emitter-level event.
    Emitter(EmitterEvent),
}

/// Maximum number of network filters in a scan command.
pub const NETWORK_SCAN_FILTER_MAX_LEN: usize = 4;
/// Maximum number of network results in a scan-complete event.
pub const NETWORK_SCAN_RESULT_MAX_LEN: usize = 16;

/// Commands accepted by a host.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum HostCommand {
    /// Request host metadata.
    Info,
    /// Fixture commands.
    Fixture(HostFixtureCommand),
    /// Networking commands.
    Network(NetworkCommand),
}

/// Events emitted by a host.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum HostEvent {
    /// Host metadata response.
    Info(HostInfo),
    /// Fixture responses.
    Fixture(HostFixtureEvent),
    /// Networking responses.
    Network(NetworkEvent),
}

/// Commands for the fixtures a host owns.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum HostFixtureCommand {
    /// Request the number of fixtures.
    Count,
    /// Request metadata for the fixture at the given index.
    Info(u32),
}

/// Responses about the fixtures a host owns.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum HostFixtureEvent {
    /// Fixture count response.
    Count(u32),
    /// Fixture metadata response.
    Info(FixtureInfo),
}

/// Commands for a host's networking.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum NetworkCommand {
    /// Commands for the interfaces the host reaches networks through.
    Interface(NetworkInterfaceCommand),
    /// Scan networks matching the supplied filters through an interface.
    Scan(NetworkInterface, Vec<Network, NETWORK_SCAN_FILTER_MAX_LEN>),
    /// Join a network with credentials through an interface.
    Join(NetworkInterface, Network, NetworkCredentials),
}

/// Responses about a host's networking.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum NetworkEvent {
    /// Responses about the host's network interfaces.
    Interface(NetworkInterfaceEvent),
    /// Network scan started.
    ScanStart(Vec<Network, NETWORK_SCAN_FILTER_MAX_LEN>),
    /// Network scan completed. Boxed so the rare large result does not size every queued event.
    ScanComplete(Box<Vec<Network, NETWORK_SCAN_RESULT_MAX_LEN>>),
    /// Network join started.
    JoinStart(Network),
    /// Network join completed.
    JoinComplete(Network),
}

/// Commands for the interfaces a host reaches networks through.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum NetworkInterfaceCommand {
    /// Request the number of interfaces.
    Count,
    /// Request metadata for the interface at the given index.
    Info(u32),
}

/// Responses about the interfaces a host reaches networks through.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum NetworkInterfaceEvent {
    /// Interface count response.
    Count(u32),
    /// Interface metadata response.
    Info(NetworkInterfaceInfo),
}

/// A kind of link a host reaches networks through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum NetworkInterface {
    /// USB, to the computer the host is plugged into.
    Usb,
    /// WiFi.
    Wifi,
    /// Bluetooth LE, the setup link a host offers in its setup window.
    Bluetooth,
}

/// Metadata describing a network interface.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkInterfaceInfo {
    /// What kind of interface this is.
    pub interface: NetworkInterface,
}

/// Metadata describing a product host.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostInfo {
    /// Firmware version reported by the host.
    pub version: Version,
    /// Stable host identifier.
    pub identifier: Identifier,
}

/// Network descriptor used for scanning and joining.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Network {
    /// WiFi network.
    Wifi(WifiNetwork),
}

/// Credentials for joining a network.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum NetworkCredentials {
    /// No credentials, used for open networks.
    None,
    /// WiFi credentials.
    Wifi(WifiCredentials),
}

/// Maximum SSID length accepted by the wire protocol.
pub const WIFI_SSID_MAX_LEN: usize = 32;
/// Maximum WiFi password length accepted by the wire protocol.
pub const WIFI_PASSWORD_MAX_LEN: usize = 64;

/// WiFi authentication class reported by a scan result.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum WifiAuth {
    /// Authentication type was not reported.
    Unknown,
    /// Open network.
    Open,
    /// Secured network.
    Secured,
}

/// WiFi network scan filter or scan result.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WifiNetwork {
    /// Service set identifier.
    pub ssid: Option<String<WIFI_SSID_MAX_LEN>>,
    /// Basic service set identifier.
    pub bssid: Option<[u8; 6]>,
    /// WiFi channel.
    pub channel: Option<u8>,
    /// Signal strength in dBm.
    pub rssi: Option<i8>,
    /// Authentication class.
    pub auth: Option<WifiAuth>,
}

/// WiFi-specific credentials.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum WifiCredentials {
    /// WPA/WPA2-style password.
    Password(String<WIFI_PASSWORD_MAX_LEN>),
}

/// Commands accepted by a fixture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FixtureCommand {
    /// Request fixture metadata.
    Info,
    /// Display a configuration at a target flux.
    Display(Configuration, Flux),
    /// Commands for the fixture's sources.
    Source(FixtureSourceCommand),
    /// Request the fixture's current target state.
    State,
    /// Transition fixture state over time.
    Transition(Transition<FixtureState>),
}

/// Events emitted by a fixture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FixtureEvent {
    /// Fixture metadata response.
    Info(FixtureInfo),
    /// Display command response.
    Display(Configuration, Flux),
    /// Responses about the fixture's sources.
    Source(FixtureSourceEvent),
    /// Fixture state response.
    ///
    /// Subscribers are pushed the state the fixture shows: each new one at
    /// once, and periodically while it changes.
    State(FixtureState),
    /// Transition start response.
    ///
    /// The first argument is the state sampled when the command began. The
    /// second argument is the transition supplied by the command.
    ///
    /// Subscribers are pushed each transition the fixture starts, whether a
    /// command or a touch on the fixture started it. A display is a
    /// transition of no length, and so is a stop, to where the fixture
    /// stopped. A hold that ramps the fixture is pushed as the straight legs
    /// it makes: one as it starts, and one more at each bounce.
    TransitionStart(FixtureState, Transition<FixtureState>),
    /// Transition terminal response.
    ///
    /// The first argument is the transition supplied by the command. The
    /// second argument is the receiver's final state. For uninterrupted
    /// transitions this state equals the transition target; for interrupted
    /// transitions it is the state at the time of interruption.
    TransitionEnd(Transition<FixtureState>, FixtureState),
}

/// Commands for the sources of a fixture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FixtureSourceCommand {
    /// Request the number of sources.
    Count,
    /// Request metadata for the source at the given index.
    Info(u32),
}

/// Responses about the sources of a fixture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FixtureSourceEvent {
    /// Source count response.
    Count(u32),
    /// Source metadata response.
    Info(SourceInfo),
}

/// Metadata describing a fixture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FixtureInfo {
    /// Stable fixture identifier.
    pub identifier: Identifier,
}

/// Current target state reported by a fixture.
#[derive(Clone, Debug, PartialEq, PartialOrd, Deserialize, Serialize)]
pub struct FixtureState {
    /// Target output configuration.
    pub configuration: Configuration,
    /// Target luminous flux.
    pub flux: Flux,
}

impl FixtureState {
    /// Creates fixture state.
    pub fn new(configuration: Configuration, flux: Flux) -> Self {
        Self {
            configuration,
            flux,
        }
    }
}

/// Commands accepted by a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SourceCommand {
    /// Request source metadata.
    Info,
    /// Display a configuration at a target flux.
    Display(Configuration, Flux),
    /// Commands for the source's emitters.
    Emitter(SourceEmitterCommand),
    /// Request the source's current target state.
    State,
    /// Transition source state over time.
    Transition(Transition<SourceState>),
}

/// Events emitted by a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SourceEvent {
    /// Source metadata response.
    Info(SourceInfo),
    /// Display command response.
    Display(Configuration, Flux),
    /// Responses about the source's emitters.
    Emitter(SourceEmitterEvent),
    /// Source state response.
    State(SourceState),
    /// Transition start response.
    ///
    /// The first argument is the state sampled when the command began. The
    /// second argument is the transition supplied by the command.
    TransitionStart(SourceState, Transition<SourceState>),
    /// Transition terminal response.
    ///
    /// The first argument is the transition supplied by the command. The
    /// second argument is the receiver's final state. For uninterrupted
    /// transitions this state equals the transition target; for interrupted
    /// transitions it is the state at the time of interruption.
    TransitionEnd(Transition<SourceState>, SourceState),
}

/// Commands for the emitters of a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SourceEmitterCommand {
    /// Request the number of emitters.
    Count,
    /// Request metadata for the emitter at the given index.
    Info(u32),
}

/// Responses about the emitters of a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SourceEmitterEvent {
    /// Emitter count response.
    Count(u32),
    /// Emitter metadata response.
    Info(EmitterInfo),
}

/// Metadata describing a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceInfo {
    /// Stable source identifier.
    pub identifier: Identifier,
}

/// Current target state reported by a source.
#[derive(Clone, Debug, PartialEq, PartialOrd, Deserialize, Serialize)]
pub struct SourceState {
    /// Target output configuration.
    pub configuration: Configuration,
    /// Target luminous flux.
    pub flux: Flux,
}

impl SourceState {
    /// Creates source state.
    pub fn new(configuration: Configuration, flux: Flux) -> Self {
        Self {
            configuration,
            flux,
        }
    }
}

/// Commands accepted by an emitter.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EmitterCommand {
    /// Request emitter metadata.
    Info,
    /// Set the target flux.
    FluxSet(Flux),
    /// Request spectral data.
    SpectralData(SpectralDataCommand),
    /// Request the emitter's current target flux.
    State,
}

/// Events emitted by an emitter.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EmitterEvent {
    /// Emitter metadata response.
    Info(EmitterInfo),
    /// Flux set response.
    FluxSet(Flux),
    /// Spectral data response.
    SpectralData(SpectralDataEvent),
    /// Emitter state response.
    State(EmitterState),
}

/// Metadata describing an emitter.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EmitterInfo {
    identifier: Identifier,
    flux_range: RangeInclusive<Flux>,
}

impl EmitterInfo {
    /// Creates emitter metadata for an identifier and the flux it supports.
    pub fn new(identifier: Identifier, flux_range: RangeInclusive<Flux>) -> Self {
        Self {
            identifier,
            flux_range,
        }
    }
}

impl EmitterInfo {
    /// Returns the emitter identifier.
    pub fn identifier(&self) -> Identifier {
        self.identifier
    }

    /// Returns the flux the emitter supports.
    pub fn flux_range(&self) -> &RangeInclusive<Flux> {
        &self.flux_range
    }
}

/// Current target state reported by an emitter.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EmitterState {
    /// Target relative flux as a ratio from `0.0` to `1.0`.
    pub flux: Measurement,
}

impl EmitterState {
    /// Creates emitter state.
    pub fn new(flux: Measurement) -> Self {
        Self { flux }
    }
}

/// Commands accepted by an emitter's spectral data endpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SpectralDataCommand {
    /// Request spectral data metadata.
    Info,
    /// Request one sample by index.
    Sample(u32),
    /// Request samples in the half-open index range `[start, end)`.
    SampleBatch(u32, u32),
}

/// Events emitted by an emitter's spectral data endpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SpectralDataEvent {
    /// Spectral data metadata response.
    Info(SpectralDataInfo),
    /// One spectral sample.
    Sample(SpectralSample),
    /// Batch of spectral samples.
    SampleBatch(Vec<SpectralSample, SPECTRAL_SAMPLE_BATCH_SIZE>),
}

/// Metadata describing a spectral data resource.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SpectralDataInfo {
    identifier: Identifier,
    domain: RangeInclusive<Measurement>,
    sample_count: u32,
}

impl SpectralDataInfo {
    /// Creates spectral data metadata for an identifier, the wavelengths its
    /// samples cover and the number of samples.
    pub fn new(
        identifier: Identifier,
        domain: RangeInclusive<Measurement>,
        sample_count: u32,
    ) -> Self {
        Self {
            identifier,
            domain,
            sample_count,
        }
    }

    /// Returns the spectral data identifier.
    pub fn identifier(&self) -> Identifier {
        self.identifier
    }

    /// Returns the wavelengths the samples cover.
    pub fn domain(&self) -> &RangeInclusive<Measurement> {
        &self.domain
    }

    /// Returns the number of samples available.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }
}

/// Commands accepted by a runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum RuntimeCommand {
    /// Request runtime metadata.
    Info,
    /// Request the host metadata.
    Host,
    /// Environment commands.
    Environment(RuntimeEnvironmentCommand),
    /// Stored setting commands.
    Setting(SettingCommand),
    /// WiFi authentication token commands.
    Token(TokenCommand),
    /// Commands for the subscriptions of the link this arrives on.
    Subscription(SubscriptionCommand),
}

/// Events emitted by a runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum RuntimeEvent {
    /// Runtime metadata response.
    Info(RuntimeInfo),
    /// Runtime log output.
    Log(LogEvent),
    /// Host metadata response.
    Host(HostInfo),
    /// Environment responses.
    Environment(RuntimeEnvironmentEvent),
    /// Stored setting responses.
    Setting(SettingEvent),
    /// WiFi authentication token responses.
    Token(TokenEvent),
    /// Responses about the subscriptions of the link.
    Subscription(SubscriptionEvent),
    /// A gesture made on the runtime's device, pushed to subscribers.
    Gesture(GestureEvent),
}

/// Metadata describing a runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuntimeInfo {
    /// Runtime firmware or protocol version.
    pub version: Version,
    /// Stable runtime identifier.
    pub identifier: Identifier,
}

/// Commands for the environments a runtime knows.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum RuntimeEnvironmentCommand {
    /// Request the number of environments.
    Count,
    /// Request metadata for the environment at the given index.
    Info(u32),
}

/// Responses about the environments a runtime knows.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum RuntimeEnvironmentEvent {
    /// Environment count response.
    Count(u32),
    /// Environment metadata response.
    Info(EnvironmentInfo),
}

/// Commands for a runtime's stored settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SettingCommand {
    /// Read a stored setting.
    Get(SettingKey),
    /// Write a stored setting.
    Set(SettingKey, SettingValue),
    /// Delete a stored setting.
    Delete(SettingKey),
    /// Reset settings to device defaults.
    Reset,
}

/// Responses about a runtime's stored settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SettingEvent {
    /// Stored setting response.
    Get(SettingKey, StoredSetting),
    /// Stored setting write response.
    Set(SettingKey),
    /// Stored setting delete response.
    Delete(SettingKey),
    /// Settings reset response.
    Reset,
}

/// Commands for WiFi authentication tokens.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum TokenCommand {
    /// Generate a WiFi authentication token.
    Generate,
    /// Revoke a WiFi authentication token.
    Revoke(TokenKeyId),
    /// Revoke every WiFi authentication token.
    RevokeAll,
}

/// Responses about WiFi authentication tokens.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum TokenEvent {
    /// Token generation has started.
    GenerateStart,
    /// Token generation requires the given physical approval instruction.
    GenerateApproval(TokenApprovalMethod),
    /// Token generation completed.
    Generated(Token),
    /// Token revocation completed.
    Revoked(TokenKeyId),
    /// Revocation of every token completed.
    RevokedAll,
}

/// Commands for the subscriptions of the link a command arrives on. Events
/// matching any subscribed filter are pushed with no context: over Wi-Fi until
/// the session ends, over USB until they are removed or the fixture restarts.
/// Commands are not pushed, so a filter for commands alone is refused.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SubscriptionCommand {
    /// Request the number of filters held.
    Count,
    /// Request the filter at the given index, oldest first.
    Info(u32),
    /// Add a filter. Refused with `Unsupported` when the filter matches
    /// nothing the runtime pushes, and with `Busy` when the link has no room
    /// for another. A filter already held stays as it is.
    Add(Filter),
    /// Remove a filter, if it is held.
    Remove(Filter),
    /// Remove every filter.
    Clear,
}

/// Responses about the subscriptions of a link.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SubscriptionEvent {
    /// Filter count response.
    Count(u32),
    /// The filter at the requested index.
    Info(Filter),
    /// Add response: the filter, now held.
    Add(Filter),
    /// Remove response: the filter, no longer held.
    Remove(Filter),
    /// Clear response: nothing is held.
    Clear,
}

/// Gestures made on the device a runtime runs on. A hold is announced with the
/// taps that start it and ends with `HoldEnd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum GestureEvent {
    /// This many taps in a row.
    Tap(u8),
    /// This many taps in a row, the last held.
    Hold(u8),
    /// The end of a hold.
    HoldEnd,
}

/// Log output emitted by a remote runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LogEvent {
    /// Log severity.
    pub level: LogLevel,
    /// Log message text.
    pub output: String<LOG_EVENT_BUFFER_SIZE>,
}

/// Runtime log severity.
#[repr(u8)]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum LogLevel {
    /// Error-level log message.
    Error = 1,
    /// Warning-level log message.
    Warn,
    /// Informational log message.
    Info,
    /// Debug log message.
    Debug,
    /// Trace log message.
    Trace,
}

/// Maximum stored setting key length.
pub const SETTING_KEY_MAX_LEN: usize = 64;
/// Stored setting key.
pub type SettingKey = String<SETTING_KEY_MAX_LEN>;

/// Maximum serialized stored setting value length.
pub const SETTING_VALUE_MAX_LEN: usize = 128;
/// Serialized stored setting value.
pub type SettingValue = Vec<u8, SETTING_VALUE_MAX_LEN>;

/// Stored setting visibility and value state.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum StoredSetting {
    /// The setting does not exist.
    Missing,
    /// The setting is public and carries serialized bytes.
    Public(SettingValue),
    /// The setting exists but cannot be read by this caller.
    Private,
}

/// Maximum token key identifier string length.
pub const TOKEN_STRING_MAX_LEN: usize = 64;
/// Maximum token key material length.
pub const TOKEN_DATA_MAX_LEN: usize = 32;

type TokenKeyId = String<TOKEN_STRING_MAX_LEN>;
type TokenApprovalMethod = String<TOKEN_STRING_MAX_LEN>;

/// WiFi authentication token.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Token {
    /// Host identifier this token authenticates to.
    pub host_id: crate::Identifier,
    /// Token key identifier sent in the WiFi hello frame.
    pub key_id: TokenKeyId,
    /// Shared key material.
    pub data: Vec<u8, TOKEN_DATA_MAX_LEN>,
}

/// Commands accepted by an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentCommand {
    /// Request environment metadata.
    Info,
    /// Display a configuration across the environment.
    Display(Configuration, Flux),
    /// Commands for the environment's runtimes.
    Runtime(EnvironmentRuntimeCommand),
    /// Commands for the fixtures across the environment.
    Fixture(EnvironmentFixtureCommand),
}

/// Events emitted by an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentEvent {
    /// Environment metadata response.
    Info(EnvironmentInfo),
    /// Environment display response.
    Display(Configuration, Flux),
    /// Responses about the environment's runtimes.
    Runtime(EnvironmentRuntimeEvent),
    /// Responses about the fixtures across the environment.
    Fixture(EnvironmentFixtureEvent),
}

/// Commands for the runtimes of an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentRuntimeCommand {
    /// Request the number of runtimes.
    Count,
    /// Request metadata for the runtime at the given index.
    Info(u32),
}

/// Responses about the runtimes of an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentRuntimeEvent {
    /// Runtime count response.
    Count(u32),
    /// Runtime metadata response.
    Info(RuntimeInfo),
}

/// Commands for the fixtures across an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentFixtureCommand {
    /// Request the number of fixtures.
    Count,
    /// Request metadata for the fixture at the given index.
    Info(u32),
}

/// Responses about the fixtures across an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum EnvironmentFixtureEvent {
    /// Fixture count response.
    Count(u32),
    /// Fixture metadata response and its runtime index.
    Info(FixtureInfo, u32),
}

/// Metadata describing an environment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EnvironmentInfo {
    /// Stable environment identifier.
    pub identifier: Identifier,
}
