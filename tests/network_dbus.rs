use anyhow::Result;
use hearth::network::{Action, ActionOutcome, ActionRequest, NetworkClient};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use zbus::{
    blocking::{Connection, connection::Builder},
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const SERVICE: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/2";
const AP: &str = "/org/freedesktop/NetworkManager/AccessPoint/4";
const PROFILE: &str = "/org/freedesktop/NetworkManager/Settings/1";
const ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/1";
const SECRET_PROFILE: &str = "/org/freedesktop/NetworkManager/Settings/99";
const SECRET_ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/99";

struct Bus {
    child: Child,
    address: String,
}

impl Bus {
    fn new() -> Result<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let result = (|| -> Result<String> {
            let mut address = String::new();
            BufReader::new(child.stdout.take().expect("private bus stdout"))
                .read_line(&mut address)?;
            anyhow::ensure!(
                !address.trim().is_empty(),
                "Private bus did not report its address"
            );
            Ok(address.trim().into())
        })();
        match result {
            Ok(address) => Ok(Self { child, address }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn client(&self) -> Result<Connection> {
        Ok(Builder::address(self.address.as_str())?
            .method_timeout(Duration::from_millis(300))
            .build()?)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Calls = Arc<Mutex<Vec<String>>>;
type Settings = HashMap<String, HashMap<String, OwnedValue>>;

#[derive(Clone)]
struct Shared {
    wifi_enabled: Arc<Mutex<bool>>,
    ssid: Arc<Mutex<Vec<u8>>>,
    security_flags: Arc<Mutex<u32>>,
    calls: Calls,
    secret_seen: Arc<Mutex<bool>>,
    volatile: Arc<Mutex<bool>>,
}

impl Shared {
    fn record(&self, call: &str) {
        self.calls.lock().expect("calls mutex").push(call.into());
    }
}

struct Manager(Shared);

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(DEVICE).expect("device path")]
    }

    fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
    ) -> OwnedObjectPath {
        self.0
            .record(&format!("activate:{connection}:{device}:{specific_object}"));
        OwnedObjectPath::try_from(ACTIVE).expect("active path")
    }

    fn add_and_activate_connection2(
        &self,
        settings: Settings,
        device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
        options: HashMap<String, OwnedValue>,
    ) -> (
        OwnedObjectPath,
        OwnedObjectPath,
        HashMap<String, OwnedValue>,
    ) {
        let psk = settings
            .get("802-11-wireless-security")
            .and_then(|group| group.get("psk"))
            .and_then(|value| <&str>::try_from(value).ok());
        *self.0.secret_seen.lock().expect("secret mutex") = psk == Some("private-fixture-password");
        let persist = options
            .get("persist")
            .and_then(|value| <&str>::try_from(value).ok());
        *self.0.volatile.lock().expect("volatile mutex") = persist == Some("volatile");
        self.0
            .record(&format!("add_activate:{device}:{specific_object}"));
        (
            OwnedObjectPath::try_from(SECRET_PROFILE).expect("secret profile path"),
            OwnedObjectPath::try_from(SECRET_ACTIVE).expect("secret active path"),
            HashMap::new(),
        )
    }

    fn deactivate_connection(&self, active: OwnedObjectPath) {
        self.0.record(&format!("deactivate:{active}"));
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        *self.0.wifi_enabled.lock().expect("radio mutex")
    }

    #[zbus(property)]
    fn set_wireless_enabled(&self, value: bool) {
        *self.0.wifi_enabled.lock().expect("radio mutex") = value;
        self.0.record(&format!("radio:{value}"));
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(ACTIVE).expect("active path")]
    }
}

struct DeviceObject;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl DeviceObject {
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        30
    }
    #[zbus(property)]
    fn interface(&self) -> &str {
        "wlan0"
    }
    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(ACTIVE).expect("active path")
    }
}

struct Wifi(Shared);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wifi {
    fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(AP).expect("AP path")]
    }

    fn request_scan(&self, _options: HashMap<String, OwnedValue>) {
        self.0.record("scan");
    }

    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").expect("root path")
    }
    #[zbus(property)]
    fn last_scan(&self) -> i64 {
        100
    }
}

struct AccessPoint(Shared);

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl AccessPoint {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.0.ssid.lock().expect("SSID mutex").clone()
    }
    #[zbus(property)]
    fn hw_address(&self) -> &str {
        "00:11:22:33:44:55"
    }
    #[zbus(property)]
    fn strength(&self) -> u8 {
        82
    }
    #[zbus(property)]
    fn frequency(&self) -> u32 {
        5180
    }
    #[zbus(property)]
    fn flags(&self) -> u32 {
        if *self.0.security_flags.lock().expect("security mutex") == 0 {
            0
        } else {
            1
        }
    }
    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        *self.0.security_flags.lock().expect("security mutex")
    }
    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        0
    }
}

struct SettingsObject;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl SettingsObject {
    #[zbus(property)]
    fn connections(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PROFILE).expect("profile path")]
    }
}

struct Profile;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Profile {
    fn get_settings(&self) -> Settings {
        let connection = HashMap::from([
            (
                "id".into(),
                OwnedValue::try_from(Value::from("Home Wi-Fi")).expect("id"),
            ),
            (
                "uuid".into(),
                OwnedValue::try_from(Value::from("00000000-0000-4000-8000-001122334455"))
                    .expect("uuid"),
            ),
            (
                "type".into(),
                OwnedValue::try_from(Value::from("802-11-wireless")).expect("type"),
            ),
        ]);
        let wireless = HashMap::from([(
            "ssid".into(),
            OwnedValue::try_from(Value::from(b"home".to_vec())).expect("SSID"),
        )]);
        HashMap::from([
            ("connection".into(), connection),
            ("802-11-wireless".into(), wireless),
        ])
    }
}

struct Active;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl Active {
    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(PROFILE).expect("profile path")
    }
    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(DEVICE).expect("device path")]
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "Home Wi-Fi"
    }
    #[zbus(property)]
    fn r#type(&self) -> &str {
        "802-11-wireless"
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        2
    }
}

fn server(bus: &Bus, shared: Shared) -> Result<Connection> {
    Ok(Builder::address(bus.address.as_str())?
        .name(SERVICE)?
        .serve_at(ROOT, Manager(shared.clone()))?
        .serve_at(DEVICE, DeviceObject)?
        .serve_at(DEVICE, Wifi(shared.clone()))?
        .serve_at(AP, AccessPoint(shared))?
        .serve_at("/org/freedesktop/NetworkManager/Settings", SettingsObject)?
        .serve_at(PROFILE, Profile)?
        .serve_at(ACTIVE, Active)?
        .build()?)
}

fn shared() -> Shared {
    Shared {
        wifi_enabled: Arc::new(Mutex::new(true)),
        ssid: Arc::new(Mutex::new(b"home".to_vec())),
        security_flags: Arc::new(Mutex::new(0x100)),
        calls: Arc::new(Mutex::new(Vec::new())),
        secret_seen: Arc::new(Mutex::new(false)),
        volatile: Arc::new(Mutex::new(false)),
    }
}

#[test]
fn private_bus_observes_and_executes_only_fresh_network_actions() -> Result<()> {
    let bus = Bus::new()?;
    let connection = bus.client()?;
    let shared = shared();
    assert!(
        NetworkClient::with_address(&bus.address)?
            .inspect()
            .is_err()
    );
    let server = server(&bus, shared.clone())?;
    let snapshot = NetworkClient::with_address(&bus.address)?.inspect()?;
    assert!(snapshot.owner.starts_with(':'));
    assert_eq!(snapshot.access_points[0].ssid_bytes, b"home");
    assert_eq!(
        snapshot.access_points[0].security,
        hearth::network::SecurityKind::WpaPsk
    );
    assert_eq!(
        snapshot.saved_connections[0].ssid_bytes.as_deref(),
        Some(b"home".as_slice())
    );
    assert!(!serde_json::to_string(&snapshot)?.contains("password"));

    let owner = snapshot.owner.clone();
    let client = NetworkClient::with_address(&bus.address)?;
    client.execute(ActionRequest {
        owner: owner.clone(),
        action: Action::Radio { enabled: false },
    })?;
    assert!(!*shared.wifi_enabled.lock().expect("radio mutex"));
    client.execute(ActionRequest {
        owner: owner.clone(),
        action: Action::Scan {
            device: DEVICE.into(),
        },
    })?;
    assert!(
        shared
            .calls
            .lock()
            .expect("calls mutex")
            .contains(&"scan".into())
    );

    client.execute(ActionRequest {
        owner: owner.clone(),
        action: Action::Connect {
            device: DEVICE.into(),
            access_point: AP.into(),
            ssid_bytes: b"home".to_vec(),
            bssid: "00:11:22:33:44:55".into(),
            expected_security: hearth::network::SecurityKind::WpaPsk,
            profile: Some(PROFILE.into()),
            password: None,
        },
    })?;
    assert!(
        shared
            .calls
            .lock()
            .expect("calls mutex")
            .iter()
            .any(|call| call == &format!("activate:{PROFILE}:{DEVICE}:{AP}"))
    );

    assert_eq!(
        client.execute(ActionRequest {
            owner: owner.clone(),
            action: Action::Connect {
                device: DEVICE.into(),
                access_point: AP.into(),
                ssid_bytes: b"home".to_vec(),
                bssid: "00:11:22:33:44:55".into(),
                expected_security: hearth::network::SecurityKind::WpaPsk,
                profile: None,
                password: None,
            },
        })?,
        ActionOutcome::NeedsPassword
    );
    let before_downgrade = shared.calls.lock().expect("calls mutex").len();
    *shared.security_flags.lock().expect("security mutex") = 0;
    assert!(
        client
            .execute(ActionRequest {
                owner: owner.clone(),
                action: Action::Connect {
                    device: DEVICE.into(),
                    access_point: AP.into(),
                    ssid_bytes: b"home".to_vec(),
                    bssid: "00:11:22:33:44:55".into(),
                    expected_security: hearth::network::SecurityKind::WpaPsk,
                    profile: None,
                    password: None,
                },
            })
            .is_err()
    );
    assert_eq!(
        shared.calls.lock().expect("calls mutex").len(),
        before_downgrade
    );

    assert!(
        client
            .execute(ActionRequest {
                owner: owner.clone(),
                action: Action::Connect {
                    device: DEVICE.into(),
                    access_point: AP.into(),
                    ssid_bytes: b"home".to_vec(),
                    bssid: "00:11:22:33:44:55".into(),
                    expected_security: hearth::network::SecurityKind::WpaPsk,
                    profile: None,
                    password: Some(
                        serde_json::from_value(serde_json::Value::from("private-fixture-password"))
                            .expect("password"),
                    ),
                },
            })
            .is_err()
    );
    assert_eq!(
        shared.calls.lock().expect("calls mutex").len(),
        before_downgrade
    );
    *shared.security_flags.lock().expect("security mutex") = 0x100;

    client.execute(ActionRequest {
        owner: owner.clone(),
        action: Action::Connect {
            device: DEVICE.into(),
            access_point: AP.into(),
            ssid_bytes: b"home".to_vec(),
            bssid: "00:11:22:33:44:55".into(),
            expected_security: hearth::network::SecurityKind::WpaPsk,
            profile: None,
            password: Some(
                serde_json::from_value(serde_json::Value::from("private-fixture-password"))
                    .expect("password"),
            ),
        },
    })?;
    assert!(*shared.secret_seen.lock().expect("secret mutex"));
    assert!(*shared.volatile.lock().expect("volatile mutex"));
    let after_secret_activation = client.inspect()?;
    assert_eq!(after_secret_activation.saved_connections.len(), 1);
    assert!(
        !serde_json::to_string(&after_secret_activation)
            .expect("snapshot JSON")
            .contains("private-fixture-password")
    );

    client.execute(ActionRequest {
        owner: owner.clone(),
        action: Action::Disconnect {
            device: DEVICE.into(),
            active_connection: ACTIVE.into(),
        },
    })?;
    assert!(
        shared
            .calls
            .lock()
            .expect("calls mutex")
            .iter()
            .any(|call| call == &format!("deactivate:{ACTIVE}"))
    );

    *shared.ssid.lock().expect("SSID mutex") = b"changed".to_vec();
    let before = shared.calls.lock().expect("calls mutex").len();
    assert!(
        client
            .execute(ActionRequest {
                owner: owner.clone(),
                action: Action::Connect {
                    device: DEVICE.into(),
                    access_point: AP.into(),
                    ssid_bytes: b"home".to_vec(),
                    bssid: "00:11:22:33:44:55".into(),
                    expected_security: hearth::network::SecurityKind::WpaPsk,
                    profile: None,
                    password: Some(
                        serde_json::from_value(serde_json::Value::from("private-fixture-password"))
                            .expect("password")
                    ),
                },
            })
            .is_err()
    );
    assert_eq!(shared.calls.lock().expect("calls mutex").len(), before);

    *shared.ssid.lock().expect("SSID mutex") = b"home".to_vec();
    *shared.security_flags.lock().expect("security mutex") = 0x200;
    let enterprise = client.inspect()?;
    assert_eq!(
        enterprise.access_points[0].security,
        hearth::network::SecurityKind::Enterprise
    );
    let before = shared.calls.lock().expect("calls mutex").len();
    assert!(
        client
            .execute(ActionRequest {
                owner: owner.clone(),
                action: Action::Connect {
                    device: DEVICE.into(),
                    access_point: AP.into(),
                    ssid_bytes: b"home".to_vec(),
                    bssid: "00:11:22:33:44:55".into(),
                    expected_security: hearth::network::SecurityKind::WpaPsk,
                    profile: None,
                    password: Some(
                        serde_json::from_value(serde_json::Value::from("private-fixture-password"))
                            .expect("password")
                    ),
                },
            })
            .is_err()
    );
    assert_eq!(shared.calls.lock().expect("calls mutex").len(), before);

    *shared.security_flags.lock().expect("security mutex") = 0x100;
    *shared.ssid.lock().expect("SSID mutex") = vec![0xff, 0xfe];
    let invalid_utf8 = client.inspect()?;
    assert_eq!(invalid_utf8.access_points[0].ssid_bytes, [0xff, 0xfe]);
    assert!(!invalid_utf8.access_points[0].ssid_valid_utf8);
    let before = shared.calls.lock().expect("calls mutex").len();
    assert!(
        client
            .execute(ActionRequest {
                owner,
                action: Action::Connect {
                    device: DEVICE.into(),
                    access_point: AP.into(),
                    ssid_bytes: "��".as_bytes().to_vec(),
                    bssid: "00:11:22:33:44:55".into(),
                    expected_security: hearth::network::SecurityKind::WpaPsk,
                    profile: None,
                    password: Some(
                        serde_json::from_value(serde_json::Value::from("private-fixture-password"))
                            .expect("password")
                    ),
                },
            })
            .is_err()
    );
    assert_eq!(shared.calls.lock().expect("calls mutex").len(), before);
    server.close()?;
    drop(connection);
    Ok(())
}

#[test]
fn network_manager_owner_change_rejects_old_action_identity() -> Result<()> {
    let bus = Bus::new()?;
    let old = shared();
    let old_server = server(&bus, old.clone())?;
    let client = NetworkClient::with_address(&bus.address)?;
    let old_owner = client.inspect()?.owner;
    old_server.close()?;
    let replacement = shared();
    let _new_server = server(&bus, replacement.clone())?;
    assert!(
        client
            .execute(ActionRequest {
                owner: old_owner,
                action: Action::Radio { enabled: false }
            })
            .is_err()
    );
    assert!(replacement.calls.lock().expect("calls mutex").is_empty());
    Ok(())
}
