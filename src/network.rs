use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt, time::Duration};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder},
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};
use zeroize::Zeroize;

const SERVICE: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const CONNECTION: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
type Properties = HashMap<String, OwnedValue>;
type SettingsMap = HashMap<String, Properties>;

struct SensitiveSettings(SettingsMap);

impl Drop for SensitiveSettings {
    fn drop(&mut self) {
        if let Some(value) = self
            .0
            .get_mut("802-11-wireless-security")
            .and_then(|values| values.remove("psk"))
            && let Ok(mut secret) = String::try_from(value)
        {
            secret.zeroize();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSnapshot {
    pub owner: String,
    pub wifi_enabled: bool,
    pub access_points: Vec<AccessPoint>,
    pub saved_connections: Vec<SavedConnection>,
    pub devices: Vec<Device>,
    pub active_connections: Vec<ActiveConnection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessPoint {
    pub path: String,
    pub device: String,
    pub ssid: String,
    pub ssid_bytes: Vec<u8>,
    pub ssid_valid_utf8: bool,
    pub bssid: String,
    pub strength: u8,
    pub frequency: u32,
    pub security: SecurityKind,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedConnection {
    pub path: String,
    pub uuid: String,
    pub id: String,
    pub connection_type: String,
    pub ssid: Option<String>,
    pub ssid_bytes: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityKind {
    Open,
    Wep,
    WpaPsk,
    Enterprise,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub path: String,
    pub interface: String,
    pub device_type: DeviceType,
    pub state: DeviceState,
    pub active_connection: Option<String>,
    pub last_scan_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceType {
    Ethernet,
    Wifi,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Unknown,
    Unmanaged,
    Unavailable,
    Disconnected,
    Prepare,
    Config,
    NeedAuth,
    IpConfig,
    IpCheck,
    Secondaries,
    Activated,
    Deactivating,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveConnection {
    pub path: String,
    pub uuid: String,
    pub id: String,
    pub connection_type: String,
    pub devices: Vec<String>,
    pub state: ActiveState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveState {
    Unknown,
    Activating,
    Activated,
    Deactivating,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub owner: String,
    pub action: Action,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Radio {
        enabled: bool,
    },
    Scan {
        device: String,
    },
    Connect {
        device: String,
        access_point: String,
        ssid_bytes: Vec<u8>,
        bssid: String,
        expected_security: SecurityKind,
        profile: Option<String>,
        password: Option<SecretString>,
    },
    Ethernet {
        device: String,
        connect: bool,
    },
    Disconnect {
        device: String,
        active_connection: String,
    },
}

#[derive(Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString([redacted])")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

fn property<'a, T>(values: &'a Properties, name: &str) -> Result<T>
where
    T: TryFrom<&'a OwnedValue>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    T::try_from(
        values
            .get(name)
            .with_context(|| format!("Missing NetworkManager {name}"))?,
    )
    .with_context(|| format!("Invalid NetworkManager {name}"))
}

fn text(values: &Properties, name: &str) -> Result<String> {
    let value: &str = property(values, name)?;
    ensure!(
        value.len() <= 4096,
        "NetworkManager {name} exceeds 4096 bytes"
    );
    Ok(value.into())
}

fn path(values: &Properties, name: &str) -> Result<String> {
    let value: OwnedObjectPath = values
        .get(name)
        .context("Missing NetworkManager object path")?
        .try_clone()?
        .try_into()
        .context("Invalid NetworkManager object path")?;
    Ok(value.to_string())
}

fn properties(
    connection: &Connection,
    owner: &str,
    path: &str,
    interface: &str,
) -> Result<Properties> {
    Ok(
        Proxy::new(connection, owner, path, "org.freedesktop.DBus.Properties")?
            .call("GetAll", &(interface,))?,
    )
}

fn manager_owner(connection: &Connection) -> Result<String> {
    Ok(Proxy::new(
        connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )?
    .call("GetNameOwner", &(SERVICE,))?)
}

fn device_state(state: u32) -> DeviceState {
    match state {
        10 => DeviceState::Unmanaged,
        20 => DeviceState::Unavailable,
        30 => DeviceState::Disconnected,
        40 => DeviceState::Prepare,
        50 => DeviceState::Config,
        60 => DeviceState::NeedAuth,
        70 => DeviceState::IpConfig,
        80 => DeviceState::IpCheck,
        90 => DeviceState::Secondaries,
        100 => DeviceState::Activated,
        110 => DeviceState::Deactivating,
        120 => DeviceState::Failed,
        _ => DeviceState::Unknown,
    }
}

fn active_state(state: u32) -> ActiveState {
    match state {
        1 => ActiveState::Activating,
        2 => ActiveState::Activated,
        3 => ActiveState::Deactivating,
        _ => ActiveState::Unknown,
    }
}

fn string_setting(settings: &SettingsMap, group: &str, key: &str) -> Result<Option<String>> {
    settings.get(group).map_or(Ok(None), |values| {
        values.get(key).map_or(Ok(None), |value| {
            let bytes: Vec<u8> = value
                .try_clone()?
                .try_into()
                .context("Invalid profile text")?;
            ensure!(bytes.len() <= 32, "Profile SSID exceeds 32 bytes");
            Ok(String::from_utf8(bytes).ok())
        })
    })
}

/// A NetworkManager client whose method calls have a short transport deadline.
pub struct NetworkClient {
    connection: Connection,
}

impl NetworkClient {
    pub fn system() -> Result<Self> {
        Self::connect(Builder::system()?)
    }

    pub fn with_address(address: &str) -> Result<Self> {
        Self::connect(Builder::address(address)?)
    }

    fn connect(builder: Builder) -> Result<Self> {
        Ok(Self {
            connection: builder.method_timeout(Duration::from_millis(500)).build()?,
        })
    }

    pub fn inspect(&self) -> Result<NetworkSnapshot> {
        let owner = manager_owner(&self.connection)?;
        let root = properties(&self.connection, &owner, ROOT, SERVICE)?;
        let wifi_enabled = property(&root, "WirelessEnabled")?;
        let (device_paths,): (Vec<OwnedObjectPath>,) =
            Proxy::new(&self.connection, owner.as_str(), ROOT, SERVICE)?
                .call("GetAllDevices", &())?;
        ensure!(
            device_paths.len() <= 64,
            "NetworkManager device inventory exceeds limit"
        );
        let mut devices = Vec::new();
        let mut access_points = Vec::new();
        for device_path in device_paths {
            let device_path = device_path.to_string();
            let values = properties(&self.connection, &owner, &device_path, DEVICE)?;
            let device_type = match property::<u32>(&values, "DeviceType")? {
                1 => DeviceType::Ethernet,
                2 => DeviceType::Wifi,
                _ => DeviceType::Other,
            };
            let state = device_state(property(&values, "State")?);
            let active = path(&values, "ActiveConnection")?;
            let active_connection = (active != "/").then_some(active);
            devices.push(Device {
                path: device_path.clone(),
                interface: text(&values, "Interface")?,
                device_type,
                state,
                active_connection,
                last_scan_ms: None,
            });
            if device_type != DeviceType::Wifi {
                continue;
            }
            let (ap_paths,): (Vec<OwnedObjectPath>,) =
                Proxy::new(&self.connection, owner.as_str(), device_path.as_str(), WIFI)?
                    .call("GetAllAccessPoints", &())?;
            ensure!(
                ap_paths.len() <= 512,
                "NetworkManager access point inventory exceeds limit"
            );
            let wifi = properties(&self.connection, &owner, &device_path, WIFI)?;
            let last_scan: i64 = property(&wifi, "LastScan")?;
            if let Some(device) = devices.iter_mut().find(|item| item.path == device_path) {
                device.last_scan_ms = (last_scan >= 0).then_some(last_scan);
            }
            let active_ap = path(&wifi, "ActiveAccessPoint")?;
            for ap_path in ap_paths {
                let ap_path = ap_path.to_string();
                let ap = properties(&self.connection, &owner, &ap_path, ACCESS_POINT)?;
                let ssid_bytes: Vec<u8> = ap
                    .get("Ssid")
                    .context("Missing access point SSID")?
                    .try_clone()?
                    .try_into()?;
                ensure!(ssid_bytes.len() <= 32, "SSID exceeds 32 bytes");
                let ssid = String::from_utf8_lossy(&ssid_bytes).into_owned();
                ensure!(ssid.len() <= 128, "SSID text exceeds limit");
                let wpa: u32 = property(&ap, "WpaFlags")?;
                let rsn: u32 = property(&ap, "RsnFlags")?;
                let keys = wpa | rsn;
                let security = if keys == 0 {
                    if property::<u32>(&ap, "Flags")? & 1 == 0 {
                        SecurityKind::Open
                    } else {
                        SecurityKind::Wep
                    }
                } else if keys & (0x400 | 0x800 | 0x1000 | 0x2000) != 0 {
                    SecurityKind::Unsupported
                } else if keys & 0x200 != 0 {
                    SecurityKind::Enterprise
                } else if keys & 0x100 != 0 && keys & 0xff00 == 0x100 {
                    SecurityKind::WpaPsk
                } else {
                    SecurityKind::Unsupported
                };
                access_points.push(AccessPoint {
                    path: ap_path.clone(),
                    device: device_path.clone(),
                    ssid,
                    ssid_valid_utf8: std::str::from_utf8(&ssid_bytes).is_ok(),
                    ssid_bytes,
                    bssid: text(&ap, "HwAddress")?,
                    strength: property(&ap, "Strength")?,
                    frequency: property(&ap, "Frequency")?,
                    security,
                    active: ap_path == active_ap,
                });
            }
        }
        let settings = properties(
            &self.connection,
            &owner,
            "/org/freedesktop/NetworkManager/Settings",
            SETTINGS,
        )?;
        let connection_paths: Vec<OwnedObjectPath> = settings
            .get("Connections")
            .context("Missing saved connections")?
            .try_clone()?
            .try_into()?;
        ensure!(
            connection_paths.len() <= 512,
            "NetworkManager saved profile inventory exceeds limit"
        );
        let mut saved_connections = Vec::new();
        for connection_path in connection_paths {
            let connection_path = connection_path.to_string();
            let profile_proxy = Proxy::new(
                &self.connection,
                owner.as_str(),
                connection_path.as_str(),
                CONNECTION,
            )?;
            let (profile,): (SettingsMap,) = profile_proxy.call("GetSettings", &())?;
            let values = profile
                .get("connection")
                .context("Profile lacks connection settings")?;
            let uuid: &str = values
                .get("uuid")
                .context("Profile lacks UUID")?
                .try_into()?;
            let id: &str = values.get("id").context("Profile lacks ID")?.try_into()?;
            let connection_type: &str = values
                .get("type")
                .context("Profile lacks type")?
                .try_into()?;
            ensure!(
                uuid.len() <= 64 && id.len() <= 4096 && connection_type.len() <= 128,
                "Profile field exceeds limit"
            );
            let ssid = string_setting(&profile, "802-11-wireless", "ssid")?;
            saved_connections.push(SavedConnection {
                path: connection_path.clone(),
                uuid: uuid.into(),
                id: id.into(),
                connection_type: connection_type.into(),
                ssid,
                ssid_bytes: profile
                    .get("802-11-wireless")
                    .and_then(|values| values.get("ssid"))
                    .map(|value| -> Result<Vec<u8>> { Ok(value.try_clone()?.try_into()?) })
                    .transpose()?,
            });
            drop(profile_proxy);
        }
        let manager = Proxy::new(&self.connection, owner.as_str(), ROOT, SERVICE)?;
        let active_paths: Vec<OwnedObjectPath> = manager.get_property("ActiveConnections")?;
        ensure!(
            active_paths.len() <= 128,
            "NetworkManager active inventory exceeds limit"
        );
        let mut active_connections = Vec::new();
        for active_path in active_paths {
            let active_path = active_path.to_string();
            let values = properties(&self.connection, &owner, &active_path, ACTIVE)?;
            let connection_path = path(&values, "Connection")?;
            let profile = saved_connections
                .iter()
                .find(|profile| profile.path == connection_path);
            let devices: Vec<OwnedObjectPath> = values
                .get("Devices")
                .context("Missing active devices")?
                .try_clone()?
                .try_into()?;
            ensure!(
                devices.len() <= 64,
                "Active connection device list exceeds limit"
            );
            active_connections.push(ActiveConnection {
                path: active_path,
                uuid: profile.map_or_else(String::new, |item| item.uuid.clone()),
                id: text(&values, "Id")?,
                connection_type: text(&values, "Type")?,
                devices: devices.into_iter().map(|value| value.to_string()).collect(),
                state: active_state(property(&values, "State")?),
            });
        }
        drop(manager);
        ensure!(
            manager_owner(&self.connection)? == owner,
            "NetworkManager owner changed during inspection"
        );
        access_points.sort_by(|a, b| {
            (
                a.ssid.as_str(),
                std::cmp::Reverse(a.strength),
                a.bssid.as_str(),
            )
                .cmp(&(
                    b.ssid.as_str(),
                    std::cmp::Reverse(b.strength),
                    b.bssid.as_str(),
                ))
        });
        devices.sort_by(|a, b| a.path.cmp(&b.path));
        saved_connections.sort_by(|a, b| a.id.cmp(&b.id));
        active_connections.sort_by(|a, b| a.path.cmp(&b.path));
        let snapshot = NetworkSnapshot {
            owner,
            wifi_enabled,
            access_points,
            saved_connections,
            devices,
            active_connections,
        };
        ensure!(
            serde_json::to_vec(&snapshot)?.len() <= 120 * 1024,
            "NetworkManager snapshot exceeds 120 KiB"
        );
        Ok(snapshot)
    }

    pub fn execute(&self, request: ActionRequest) -> Result<ActionOutcome> {
        validate_owner(&request.owner)?;
        let snapshot = self.inspect()?;
        ensure!(
            snapshot.owner == request.owner,
            "NetworkManager owner changed"
        );
        match request.action {
            Action::Radio { enabled } => {
                Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                    .set_property("WirelessEnabled", enabled)?;
            }
            Action::Scan { device } => {
                let current = snapshot
                    .devices
                    .iter()
                    .find(|item| item.path == device && item.device_type == DeviceType::Wifi)
                    .context("Wi-Fi device changed; refresh before scanning")?;
                let _ = current;
                Proxy::new(
                    &self.connection,
                    request.owner.as_str(),
                    device.as_str(),
                    WIFI,
                )?
                .call::<_, _, ()>("RequestScan", &(HashMap::<String, OwnedValue>::new(),))?;
            }
            Action::Connect {
                device,
                access_point,
                ssid_bytes,
                bssid,
                expected_security,
                profile,
                password,
            } => {
                let ap = snapshot
                    .access_points
                    .iter()
                    .find(|item| item.path == access_point && item.device == device)
                    .context("Access point changed; refresh before connecting")?;
                ensure!(
                    ap.ssid_bytes == ssid_bytes && ap.bssid.eq_ignore_ascii_case(&bssid),
                    "Access point identity changed; refresh before connecting"
                );
                ensure!(
                    ap.security == expected_security,
                    "Access point security changed; refresh before connecting"
                );
                ensure!(
                    snapshot
                        .devices
                        .iter()
                        .any(|item| item.path == device && item.device_type == DeviceType::Wifi),
                    "Wi-Fi device changed"
                );
                if let Some(profile) = profile {
                    let saved = snapshot
                        .saved_connections
                        .iter()
                        .find(|item| {
                            item.path == profile
                                && item.ssid_bytes.as_deref() == Some(&ap.ssid_bytes)
                        })
                        .context("Saved profile changed; refresh before connecting")?;
                    ensure!(
                        saved.connection_type == "802-11-wireless",
                        "Saved profile is not wireless"
                    );
                    let profile_path = OwnedObjectPath::try_from(profile.as_str())?;
                    let device_path = OwnedObjectPath::try_from(device.as_str())?;
                    let ap_path = OwnedObjectPath::try_from(access_point.as_str())?;
                    Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                        .call::<_, _, (OwnedObjectPath,)>(
                            "ActivateConnection",
                            &(profile_path, device_path, ap_path),
                        )?;
                } else {
                    if ap.security == SecurityKind::Wep
                        || ap.security == SecurityKind::Enterprise
                        || ap.security == SecurityKind::Unsupported
                    {
                        bail!("This access point requires a saved NetworkManager profile");
                    }
                    if ap.security == SecurityKind::WpaPsk && password.is_none() {
                        return Ok(ActionOutcome::NeedsPassword);
                    }
                    let settings = SensitiveSettings(wireless_settings(ap, password.as_ref())?);
                    Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                        .call::<_, _, (
                            OwnedObjectPath,
                            OwnedObjectPath,
                            HashMap<String, OwnedValue>,
                        )>(
                            "AddAndActivateConnection2",
                            &(
                                &settings.0,
                                OwnedObjectPath::try_from(device.as_str())?,
                                OwnedObjectPath::try_from(access_point.as_str())?,
                                HashMap::from([("persist".to_owned(), owned("volatile")?)]),
                            ),
                        )?;
                }
            }
            Action::Disconnect {
                device,
                active_connection,
            } => {
                ensure!(
                    snapshot
                        .devices
                        .iter()
                        .any(|item| item.path == device && item.device_type == DeviceType::Wifi),
                    "Wi-Fi device changed; refresh before disconnecting"
                );
                ensure!(
                    snapshot.active_connections.iter().any(
                        |item| item.path == active_connection && item.devices.contains(&device)
                    ),
                    "Active connection changed; refresh before disconnecting"
                );
                Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                    .call::<_, _, ()>(
                        "DeactivateConnection",
                        &(OwnedObjectPath::try_from(active_connection.as_str())?,),
                    )?;
            }
            Action::Ethernet { device, connect } => {
                let ethernet = snapshot
                    .devices
                    .iter()
                    .find(|item| item.path == device && item.device_type == DeviceType::Ethernet)
                    .context("Ethernet device changed; refresh before acting")?;
                if connect {
                    ensure!(
                        ethernet.active_connection.is_none(),
                        "Ethernet device is already connected"
                    );
                    Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                        .call::<_, _, (OwnedObjectPath,)>(
                            "ActivateConnection",
                            &(
                                OwnedObjectPath::try_from("/")?,
                                OwnedObjectPath::try_from(device.as_str())?,
                                OwnedObjectPath::try_from("/")?,
                            ),
                        )?;
                } else {
                    let active = ethernet
                        .active_connection
                        .as_deref()
                        .context("Ethernet device is not connected")?;
                    ensure!(
                        snapshot
                            .active_connections
                            .iter()
                            .any(|item| { item.path == active && item.devices.contains(&device) }),
                        "Active Ethernet connection changed"
                    );
                    Proxy::new(&self.connection, request.owner.as_str(), ROOT, SERVICE)?
                        .call::<_, _, ()>(
                            "DeactivateConnection",
                            &(OwnedObjectPath::try_from(active)?,),
                        )?;
                }
            }
        }
        Ok(ActionOutcome::Executed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Executed,
    NeedsPassword,
}

fn validate_owner(owner: &str) -> Result<()> {
    ensure!(
        owner.starts_with(':') && owner.len() <= 255,
        "Invalid NetworkManager owner"
    );
    Ok(())
}

fn owned(value: impl Into<Value<'static>>) -> Result<OwnedValue> {
    Ok(OwnedValue::try_from(value.into())?)
}

fn wireless_settings(ap: &AccessPoint, password: Option<&SecretString>) -> Result<SettingsMap> {
    let mut connection = HashMap::from([
        ("id".to_owned(), owned(ap.ssid.clone())?),
        (
            "uuid".to_owned(),
            owned(format!(
                "00000000-0000-4000-8000-{}",
                ap.bssid
                    .chars()
                    .filter(|c| c.is_ascii_hexdigit())
                    .collect::<String>()
                    .to_ascii_lowercase()
            ))?,
        ),
        ("type".to_owned(), owned("802-11-wireless")?),
        ("autoconnect".to_owned(), owned(false)?),
    ]);
    let wireless = HashMap::from([
        ("ssid".to_owned(), owned(ap.ssid_bytes.clone())?),
        ("mode".to_owned(), owned("infrastructure")?),
        ("bssid".to_owned(), owned(ap.bssid.clone())?),
    ]);
    let mut settings = HashMap::from([
        ("connection".to_owned(), std::mem::take(&mut connection)),
        ("802-11-wireless".to_owned(), wireless),
    ]);
    if ap.security == SecurityKind::WpaPsk {
        let secret = password.context("Password required for secured access point")?;
        ensure!(
            !secret.expose().is_empty() && secret.expose().len() <= 1024,
            "Password length is invalid"
        );
        settings.insert(
            "802-11-wireless-security".to_owned(),
            HashMap::from([
                ("key-mgmt".to_owned(), owned("wpa-psk")?),
                ("psk".to_owned(), owned(secret.expose().to_owned())?),
            ]),
        );
    }
    Ok(settings)
}

pub fn inspect_with_address(address: &str) -> Result<NetworkSnapshot> {
    NetworkClient::with_address(address)?.inspect()
}

pub fn inspect() -> Result<NetworkSnapshot> {
    NetworkClient::system()?.inspect()
}
