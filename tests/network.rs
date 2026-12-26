use hearth::network::ActionRequest;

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
