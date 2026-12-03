use hearth::network::{
    AccessPoint, Action, ActionRequest, ActiveConnection, ActiveState, Device, DeviceState,
    DeviceType, NetworkSnapshot, SavedConnection, SecurityKind,
};

#[test]
fn connect_request_keeps_raw_ssid_identity_and_redacts_password_debug() {
    let request: ActionRequest = serde_json::from_value(serde_json::json!({
        "owner": ":1.42",
        "action": {
            "action": "connect",
            "device": "/org/freedesktop/NetworkManager/Devices/2",
            "access_point": "/org/freedesktop/NetworkManager/AccessPoint/4",
            "ssid_bytes": [255, 104, 111, 109, 101],
            "bssid": "00:11:22:33:44:55",
            "expected_security": "wpa_psk",
            "profile": null,
            "password": "private-wifi-secret"
        }
    }))
    .expect("valid connect request");
    let debug = format!("{request:?}");
    assert!(debug.contains("255, 104, 111, 109, 101"));
    assert!(debug.contains("SecretString([redacted])"));
    assert!(!debug.contains("private-wifi-secret"));
    assert!(
        serde_json::from_value::<ActionRequest>(serde_json::json!({
            "owner": ":1.42",
            "action": {
                "action": "connect",
                "device": "/org/freedesktop/NetworkManager/Devices/2",
                "access_point": "/org/freedesktop/NetworkManager/AccessPoint/4",
                "ssid_bytes": [255],
                "bssid": "00:11:22:33:44:55",
                "expected_security": "wpa_psk",
                "profile": null,
                "password": null,
                "secret": "must be rejected"
            }
        }))
        .is_err()
    );
}

#[test]
fn snapshot_serialization_preserves_invalid_utf8_without_credentials() {
    let snapshot = NetworkSnapshot {
        owner: ":1.42".into(),
        wifi_enabled: true,
        access_points: vec![AccessPoint {
            path: "/org/freedesktop/NetworkManager/AccessPoint/4".into(),
            device: "/org/freedesktop/NetworkManager/Devices/2".into(),
            ssid: "�home".into(),
            ssid_bytes: vec![255, b'h', b'o', b'm', b'e'],
            ssid_valid_utf8: false,
            bssid: "00:11:22:33:44:55".into(),
            strength: 82,
            frequency: 5180,
            security: SecurityKind::WpaPsk,
            active: false,
        }],
        saved_connections: vec![SavedConnection {
            path: "/org/freedesktop/NetworkManager/Settings/1".into(),
            uuid: "00000000-0000-4000-8000-001122334455".into(),
            id: "home".into(),
            connection_type: "802-11-wireless".into(),
            ssid: None,
            ssid_bytes: Some(vec![255, b'h', b'o', b'm', b'e']),
        }],
        devices: vec![Device {
            path: "/org/freedesktop/NetworkManager/Devices/2".into(),
            interface: "wlan0".into(),
            device_type: DeviceType::Wifi,
            state: DeviceState::Disconnected,
            active_connection: None,
            last_scan_ms: Some(100),
        }],
        active_connections: vec![ActiveConnection {
            path: "/org/freedesktop/NetworkManager/ActiveConnection/1".into(),
            uuid: "00000000-0000-4000-8000-001122334455".into(),
            id: "home".into(),
            connection_type: "802-11-wireless".into(),
            devices: vec!["/org/freedesktop/NetworkManager/Devices/2".into()],
            state: ActiveState::Activated,
        }],
    };
    let serialized = serde_json::to_string(&snapshot).expect("snapshot is JSON serializable");
    assert!(serialized.contains("\"ssid_bytes\":[255,104,111,109,101]"));
    assert!(serialized.contains("\"ssid_valid_utf8\":false"));
    assert!(!serialized.contains("password"));
    assert!(!serialized.contains("secret"));
}

#[test]
fn radio_and_scan_actions_reject_unknown_fields() {
    assert!(
        serde_json::from_value::<Action>(serde_json::json!({
            "action": "radio", "enabled": true, "password": "bad"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Action>(serde_json::json!({
            "action": "scan", "device": "/org/freedesktop/NetworkManager/Devices/2", "retry": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Action>(serde_json::json!({
            "action": "connect",
            "device": "/org/freedesktop/NetworkManager/Devices/2",
            "access_point": "/org/freedesktop/NetworkManager/AccessPoint/4",
            "ssid_bytes": [104, 111, 109, 101],
            "bssid": "00:11:22:33:44:55",
            "profile": null,
            "password": null
        }))
        .is_err()
    );
}
