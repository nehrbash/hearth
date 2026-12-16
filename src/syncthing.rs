//! Parsing, validation and a loopback-only HTTP client for the Syncthing REST API.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;

pub const MAX_FOLDERS: usize = 24;
pub const MAX_DEVICES: usize = 24;
const MAX_RESPONSE: u64 = 4 << 20;
const TIMEOUT: Duration = Duration::from_secs(10);
const EPOCH_2000_MS: i64 = 946_684_800_000;
const LOCAL_ONLY: &str = "Use a local HTTP address, such as http://127.0.0.1:8384";

fn invalid() -> anyhow::Error {
    anyhow!("Invalid response from Syncthing")
}

pub fn api_key(xml: &str) -> Option<String> {
    let start = xml.find("<apikey>")? + "<apikey>".len();
    let end = start + xml[start..].find("</apikey>")?;
    let key = xml[start..end].trim();
    (!key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
    .then(|| key.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
pub struct GuiAddress {
    pub address: Option<String>,
    pub tls: bool,
}

/// The GUI listen address, taken from inside `<gui>` so the device
/// `<address>dynamic</address>` entries are never matched.
pub fn gui_address(xml: &str) -> Option<GuiAddress> {
    let mut from = 0;
    let open = loop {
        let at = from + xml[from..].find("<gui")?;
        if matches!(
            xml.as_bytes().get(at + 4),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
        ) {
            break at;
        }
        from = at + 4;
    };
    let tag_end = open + xml[open..].find('>')?;
    let tag = &xml[open..tag_end];
    let tls = tag.contains("tls=\"true\"") || tag.contains("tls='true'");
    if tag.ends_with('/') {
        return Some(GuiAddress { address: None, tls });
    }
    let body_start = tag_end + 1;
    let body_end = xml[body_start..]
        .find("</gui>")
        .map_or(xml.len(), |index| body_start + index);
    let body = &xml[body_start..body_end];
    let address = body.find("<address>").and_then(|index| {
        let start = index + "<address>".len();
        let end = start + body[start..].find("</address>")?;
        let value = body[start..end].trim();
        (!value.is_empty()).then(|| value.to_owned())
    });
    Some(GuiAddress { address, tls })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Bracketed for IPv6, ready for a `Host` header.
    pub host: String,
    pub port: u16,
}

pub fn local_base(value: &str) -> Result<Endpoint> {
    let url = url::Url::parse(value).map_err(|_| anyhow!(LOCAL_ONLY))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(address)) => address == Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(address)) => address == Ipv6Addr::LOCALHOST,
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    };
    if url.scheme() != "http"
        || !loopback
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!(LOCAL_ONLY);
    }
    match (url.host_str(), url.port_or_known_default()) {
        (Some(host), Some(port)) => Ok(Endpoint {
            host: host.to_owned(),
            port,
        }),
        _ => bail!(LOCAL_ONLY),
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    loop {
        let line_end = find_subslice(data, b"\r\n").ok_or_else(invalid)?;
        let line = std::str::from_utf8(&data[..line_end]).map_err(|_| invalid())?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| invalid())?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(decoded);
        }
        let end = size
            .checked_add(2)
            .filter(|end| *end <= data.len())
            .ok_or_else(invalid)?;
        decoded.extend_from_slice(&data[..size]);
        data = &data[end..];
    }
}

pub fn parse_http_response(bytes: &[u8]) -> Result<HttpResponse> {
    let split = find_subslice(bytes, b"\r\n\r\n").ok_or_else(invalid)?;
    let head = std::str::from_utf8(&bytes[..split]).map_err(|_| invalid())?;
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next().unwrap_or_default().split_whitespace();
    if !status_line
        .next()
        .is_some_and(|version| version.starts_with("HTTP/"))
    {
        return Err(invalid());
    }
    let status = status_line
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(invalid)?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    });
    let body = &bytes[split + 4..];
    let body = if chunked {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };
    Ok(HttpResponse { status, body })
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_rfc3339_ms(value: &str) -> Option<i64> {
    let bytes = value.trim().as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let number = |from: usize, len: usize| -> Option<i64> {
        let digits = bytes.get(from..from + len)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(digits).ok()?.parse().ok()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 2)?, number(8, 2)?);
    let (hour, minute, second) = (number(11, 2)?, number(14, 2)?, number(17, 2)?);
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut index = 19;
    let mut millis = 0;
    if bytes[index] == b'.' {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return None;
        }
        for (place, digit) in bytes[start..index].iter().take(3).enumerate() {
            millis += i64::from(digit - b'0') * [100, 10, 1][place];
        }
    }
    let offset_seconds = match bytes.get(index).copied()? {
        b'Z' | b'z' if index + 1 == bytes.len() => 0,
        sign @ (b'+' | b'-') if index + 6 == bytes.len() && bytes[index + 3] == b':' => {
            let seconds = (number(index + 1, 2)? * 60 + number(index + 4, 2)?) * 60;
            if sign == b'+' { seconds } else { -seconds }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds) * 1_000 + millis)
}

/// Syncthing reports "never" as the Unix epoch or Go's zero time; both map to 0.
pub fn timestamp_ms(value: &str) -> u64 {
    parse_rfc3339_ms(value)
        .filter(|millis| *millis > EPOCH_2000_MS)
        .and_then(|millis| u64::try_from(millis).ok())
        .unwrap_or(0)
}

fn number(value: &Value, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
        .max(0.0)
}

fn text<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value?.get(key)?.as_str()
}

#[derive(Debug, Default, Clone)]
pub struct FolderStatus {
    pub failed: bool,
    pub state: String,
    pub need_items: f64,
    pub global_bytes: f64,
    pub need_bytes: f64,
    pub pull_errors: f64,
    pub receive_only_items: f64,
}

impl FolderStatus {
    pub fn from_json(value: &Value) -> Self {
        Self {
            failed: false,
            state: value
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            need_items: number(value, "needTotalItems"),
            global_bytes: number(value, "globalBytes"),
            need_bytes: number(value, "needBytes"),
            pull_errors: number(value, "pullErrors"),
            receive_only_items: number(value, "receiveOnlyTotalItems"),
        }
    }

    pub fn failed() -> Self {
        Self {
            failed: true,
            ..Self::default()
        }
    }
}

pub fn folder_state(paused: bool, status: &FolderStatus) -> &'static str {
    if paused {
        "Paused"
    } else if status.failed || status.pull_errors > 0.0 || status.state == "error" {
        "Error"
    } else if matches!(status.state.as_str(), "scanning" | "scan-waiting") {
        "Scanning"
    } else if matches!(status.state.as_str(), "syncing" | "sync-waiting") {
        "Syncing"
    } else if status.need_items > 0.0 {
        "Out of sync"
    } else if status.receive_only_items > 0.0 {
        "Local changes"
    } else {
        "Up to date"
    }
}

pub fn folder_progress(paused: bool, status: &FolderStatus) -> f64 {
    if paused || status.failed {
        0.0
    } else if status.global_bytes > 0.0 {
        ((status.global_bytes - status.need_bytes) / status.global_bytes).clamp(0.0, 1.0)
    } else if status.need_items > 0.0 {
        0.0
    } else {
        1.0
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Folder {
    pub id: String,
    pub name: String,
    pub path: String,
    pub paused: bool,
    pub state: &'static str,
    pub needed: u64,
    pub remaining: u64,
    pub errors: u64,
    pub progress: f64,
    pub last_scan_ms: u64,
    pub last_change_ms: u64,
    pub last_file: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub paused: bool,
    pub connected: bool,
    pub address: String,
    pub last_seen_ms: u64,
    /// Percent, or -1 when unknown.
    pub completion: f64,
    pub needed: u64,
}

pub fn folder_view(config: &Value, status: &FolderStatus, stats: Option<&Value>) -> Option<Folder> {
    let id = config.get("id")?.as_str()?;
    let paused = config.get("paused") == Some(&Value::Bool(true));
    let last_file = stats.and_then(|stats| stats.get("lastFile"));
    Some(Folder {
        id: id.to_owned(),
        name: text(Some(config), "label")
            .filter(|label| !label.is_empty())
            .unwrap_or(id)
            .to_owned(),
        path: text(Some(config), "path").unwrap_or_default().to_owned(),
        paused,
        state: folder_state(paused, status),
        needed: status.need_items as u64,
        remaining: status.need_bytes as u64,
        errors: status.pull_errors as u64,
        progress: folder_progress(paused, status),
        last_scan_ms: timestamp_ms(text(stats, "lastScan").unwrap_or_default()),
        last_change_ms: timestamp_ms(text(last_file, "at").unwrap_or_default()),
        last_file: text(last_file, "filename").unwrap_or_default().to_owned(),
    })
}

pub fn device_view(
    config: &Value,
    connection: Option<&Value>,
    stats: Option<&Value>,
    completion: Option<&Value>,
    now_ms: u64,
) -> Option<Device> {
    let id = config.get("deviceID")?.as_str()?;
    let connected = connection.and_then(|value| value.get("connected")) == Some(&Value::Bool(true));
    Some(Device {
        id: id.to_owned(),
        name: text(Some(config), "name")
            .filter(|name| !name.is_empty())
            .unwrap_or(id)
            .to_owned(),
        paused: config.get("paused") == Some(&Value::Bool(true)),
        connected,
        address: if connected {
            text(connection, "address").unwrap_or_default().to_owned()
        } else {
            String::new()
        },
        last_seen_ms: if connected {
            now_ms
        } else {
            timestamp_ms(text(stats, "lastSeen").unwrap_or_default())
        },
        completion: completion
            .and_then(|value| value.get("completion")?.as_f64())
            .unwrap_or(-1.0),
        needed: completion.map_or(0.0, |value| {
            number(value, "needItems") + number(value, "needDeletes")
        }) as u64,
    })
}

pub fn summary(available: bool, has_error: bool, folders: &[Folder]) -> &'static str {
    let any = |predicate: &dyn Fn(&Folder) -> bool| folders.iter().any(predicate);
    if has_error {
        "Unavailable"
    } else if !available {
        "Connecting"
    } else if any(&|folder| folder.state == "Error") {
        "Sync errors"
    } else if any(&|folder| matches!(folder.state, "Syncing" | "Scanning")) {
        "Syncing"
    } else if any(&|folder| folder.state == "Out of sync") {
        "Out of sync"
    } else if any(&|folder| folder.state == "Local changes") {
        "Local changes"
    } else if any(&|folder| folder.paused) {
        "Paused"
    } else if folders.is_empty() {
        "No folders"
    } else {
        "Up to date"
    }
}

pub fn valid_response(path: &str, data: &Value) -> bool {
    let every = |key: &str| {
        data.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| item.get(key).is_some_and(Value::is_string))
        })
    };
    if !data.is_object() && !data.is_array() {
        return false;
    }
    if path == "system/status" {
        data.get("myID").is_some_and(Value::is_string)
    } else if path == "system/connections" {
        data.get("connections").is_some_and(Value::is_object)
    } else if path == "config/devices" {
        every("deviceID")
    } else if path == "config/folders" {
        every("id")
    } else if path.starts_with("db/status?") {
        data.get("state").is_some_and(Value::is_string)
    } else if path.starts_with("db/completion?") {
        data.get("completion").is_some_and(Value::is_number)
    } else {
        true
    }
}

pub struct Client {
    endpoint: Endpoint,
    key: String,
}

impl Client {
    pub fn new(endpoint: Endpoint, key: String) -> Self {
        Self { endpoint, key }
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        self.request("GET", path, None)
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let unavailable = || anyhow!("Syncthing request failed (connection unavailable)");
        let payload = match body {
            Some(value) => serde_json::to_vec(value)?,
            None => Vec::new(),
        };
        let host = self.endpoint.host.trim_matches(['[', ']']);
        let mut stream = (host, self.endpoint.port)
            .to_socket_addrs()
            .map_err(|_| unavailable())?
            .find_map(|address| TcpStream::connect_timeout(&address, TIMEOUT).ok())
            .ok_or_else(unavailable)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let head = format!(
            "{method} /rest/{path} HTTP/1.0\r\nHost: {}:{}\r\nX-API-Key: {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.endpoint.host,
            self.endpoint.port,
            self.key,
            payload.len()
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&payload))
            .map_err(|_| unavailable())?;
        let mut bytes = Vec::new();
        Read::take(&mut stream, MAX_RESPONSE + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    anyhow!("Syncthing request timed out")
                } else {
                    unavailable()
                }
            })?;
        if bytes.len() as u64 > MAX_RESPONSE {
            bail!("Syncthing response too large");
        }
        let response = parse_http_response(&bytes)?;
        match response.status {
            401 | 403 => bail!("Syncthing rejected the API key"),
            200..=299 => {}
            status => bail!("Syncthing request failed ({status})"),
        }
        let data = if response.body.iter().all(u8::is_ascii_whitespace) {
            Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_slice(&response.body).map_err(|_| invalid())?
        };
        if method == "GET" && !valid_response(path, &data) {
            bail!("Incomplete response from Syncthing");
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::TcpListener;

    const CONFIG: &str = r#"<configuration version="37">
<folder id="abcd-efgh" label="Docs" path="/home/u/docs"><device id="AAA"><address>dynamic</address></device></folder>
<device id="AAA" name="laptop"><address>dynamic</address></device>
<gui enabled="true" tls="false" debugging="false">
    <address>127.0.0.1:8384</address>
    <apikey>Ab1_-xyz</apikey>
</gui>
</configuration>"#;

    #[test]
    fn extracts_key_and_gui_address() {
        assert_eq!(api_key(CONFIG).as_deref(), Some("Ab1_-xyz"));
        assert_eq!(api_key("<apikey>bad key</apikey>"), None);
        assert_eq!(api_key("<apikey></apikey>"), None);
        assert_eq!(
            gui_address(CONFIG),
            Some(GuiAddress {
                address: Some("127.0.0.1:8384".into()),
                tls: false
            })
        );
        let tls =
            gui_address("<gui enabled=\"true\" tls=\"true\"><address>[::1]:9</address></gui>");
        assert_eq!(
            tls,
            Some(GuiAddress {
                address: Some("[::1]:9".into()),
                tls: true
            })
        );
        assert_eq!(
            gui_address("<guid x=\"1\"><address>a</address></guid>"),
            None
        );
        assert_eq!(
            gui_address("<gui tls=\"false\"/><device><address>dynamic</address></device>"),
            Some(GuiAddress {
                address: None,
                tls: false
            })
        );
    }

    #[test]
    fn local_base_accepts_loopback_only() -> Result<()> {
        for good in [
            "http://127.0.0.1:8384",
            "http://localhost:8384",
            "http://[::1]:8384",
            "http://127.0.0.1:8384/",
        ] {
            local_base(good)?;
        }
        let endpoint = local_base("http://[::1]:8384")?;
        assert_eq!(endpoint.host, "[::1]");
        assert_eq!(endpoint.port, 8384);
        for bad in [
            "https://127.0.0.1:8384",
            "http://192.168.1.2:8384",
            "http://0.0.0.0:8384",
            "http://example.com",
            "http://127.0.0.1:8384/x",
            "http://user@127.0.0.1:8384",
            "http://127.0.0.1.evil.test:8384",
            "127.0.0.1:8384",
            "",
        ] {
            assert!(local_base(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode_component("a b/c&d=é"), "a%20b%2Fc%26d%3D%C3%A9");
        assert_eq!(encode_component("AB-cd_1.2~"), "AB-cd_1.2~");
    }

    #[test]
    fn parses_plain_and_chunked_responses() -> Result<()> {
        let plain = parse_http_response(b"HTTP/1.0 200 OK\r\nContent-Type: x\r\n\r\n{\"a\":1}")?;
        assert_eq!(plain.status, 200);
        assert_eq!(plain.body, b"{\"a\":1}");
        let chunked = parse_http_response(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n4\r\n{\"a\"\r\n3;ext=1\r\n:1}\r\n0\r\n\r\n",
        )?;
        assert_eq!(chunked.body, b"{\"a\":1}");
        let forbidden = parse_http_response(b"HTTP/1.0 403 Forbidden\r\n\r\n")?;
        assert_eq!(forbidden.status, 403);
        assert!(parse_http_response(b"HTTP/1.0 200 OK\r\n").is_err());
        assert!(parse_http_response(b"garbage\r\n\r\n").is_err());
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffff\r\nx")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn parses_timestamps() {
        assert_eq!(timestamp_ms("2024-01-01T00:00:00Z"), 1_704_067_200_000);
        assert_eq!(timestamp_ms("2000-01-01T00:00:01Z"), 946_684_801_000);
        assert_eq!(
            timestamp_ms("2024-03-05T12:00:00.5+02:00"),
            timestamp_ms("2024-03-05T10:00:00.500Z")
        );
        assert_eq!(
            timestamp_ms("2024-01-02T03:04:05.123456789-08:00"),
            1_704_067_200_000 + ((24 + 3 + 8) * 3600 + 4 * 60 + 5) * 1000 + 123
        );
        assert_eq!(
            timestamp_ms("2024-02-29T00:00:00Z") - timestamp_ms("2024-02-28T00:00:00Z"),
            86_400_000
        );
        assert_eq!(timestamp_ms("0001-01-01T00:00:00Z"), 0);
        assert_eq!(timestamp_ms("1970-01-01T00:00:00Z"), 0);
        assert_eq!(timestamp_ms("2000-01-01T00:00:00Z"), 0);
        assert_eq!(timestamp_ms(""), 0);
        assert_eq!(timestamp_ms("yesterday"), 0);
        assert_eq!(timestamp_ms("2024-13-01T00:00:00Z"), 0);
        assert_eq!(timestamp_ms("2024-01-01T00:00:00"), 0);
    }

    fn status(state: &str) -> FolderStatus {
        FolderStatus {
            state: state.into(),
            ..FolderStatus::default()
        }
    }

    #[test]
    fn classifies_folders() {
        assert_eq!(folder_state(true, &FolderStatus::failed()), "Paused");
        assert_eq!(folder_state(false, &FolderStatus::failed()), "Error");
        assert_eq!(folder_state(false, &status("error")), "Error");
        let pulling = FolderStatus {
            pull_errors: 2.0,
            ..status("idle")
        };
        assert_eq!(folder_state(false, &pulling), "Error");
        assert_eq!(folder_state(false, &status("scan-waiting")), "Scanning");
        assert_eq!(folder_state(false, &status("sync-waiting")), "Syncing");
        let needed = FolderStatus {
            need_items: 3.0,
            ..status("idle")
        };
        assert_eq!(folder_state(false, &needed), "Out of sync");
        let local = FolderStatus {
            receive_only_items: 1.0,
            ..status("idle")
        };
        assert_eq!(folder_state(false, &local), "Local changes");
        assert_eq!(folder_state(false, &status("idle")), "Up to date");
    }

    #[test]
    fn computes_progress() {
        let half = FolderStatus {
            global_bytes: 200.0,
            need_bytes: 100.0,
            ..status("syncing")
        };
        assert!((folder_progress(false, &half) - 0.5).abs() < 1e-9);
        assert_eq!(folder_progress(true, &half), 0.0);
        assert_eq!(folder_progress(false, &FolderStatus::failed()), 0.0);
        assert_eq!(folder_progress(false, &status("idle")), 1.0);
        let waiting = FolderStatus {
            need_items: 1.0,
            ..status("idle")
        };
        assert_eq!(folder_progress(false, &waiting), 0.0);
    }

    #[test]
    fn builds_views_and_summary() -> Result<()> {
        let config = json!({"id": "f1", "label": "", "path": "/p", "paused": false});
        let stats = json!({"lastScan": "2024-01-01T00:00:00Z",
                           "lastFile": {"at": "2024-01-01T00:00:10Z", "filename": "a.txt"}});
        let folder =
            folder_view(&config, &status("idle"), Some(&stats)).ok_or_else(|| anyhow!("folder"))?;
        assert_eq!(folder.name, "f1");
        assert_eq!(folder.last_scan_ms, 1_704_067_200_000);
        assert_eq!(folder.last_change_ms, 1_704_067_210_000);
        assert_eq!(folder.last_file, "a.txt");
        assert_eq!(
            summary(true, false, std::slice::from_ref(&folder)),
            "Up to date"
        );
        assert_eq!(summary(true, false, &[]), "No folders");
        assert_eq!(summary(false, false, &[]), "Connecting");
        assert_eq!(summary(false, true, &[]), "Unavailable");
        let paused = Folder {
            paused: true,
            state: "Paused",
            ..folder.clone()
        };
        assert_eq!(summary(true, false, &[folder.clone(), paused]), "Paused");
        let broken = Folder {
            state: "Error",
            ..folder
        };
        assert_eq!(summary(true, false, &[broken]), "Sync errors");

        let device = json!({"deviceID": "D1", "name": "laptop", "paused": false});
        let connection = json!({"connected": true, "address": "10.0.0.2:22000"});
        let completion = json!({"completion": 87.5, "needItems": 2, "needDeletes": 1});
        let view = device_view(&device, Some(&connection), None, Some(&completion), 42)
            .ok_or_else(|| anyhow!("device"))?;
        assert!(view.connected);
        assert_eq!((view.last_seen_ms, view.needed), (42, 3));
        assert_eq!(view.completion, 87.5);
        let stats = json!({"lastSeen": "2024-01-01T00:00:00Z"});
        let idle =
            device_view(&device, None, Some(&stats), None, 42).ok_or_else(|| anyhow!("device"))?;
        assert_eq!(
            (idle.last_seen_ms, idle.completion),
            (1_704_067_200_000, -1.0)
        );
        assert!(idle.address.is_empty());
        Ok(())
    }

    #[test]
    fn validates_response_shapes() {
        assert!(valid_response("system/status", &json!({"myID": "X"})));
        assert!(!valid_response("system/status", &json!({})));
        assert!(valid_response(
            "config/devices",
            &json!([{"deviceID": "X"}])
        ));
        assert!(!valid_response("config/devices", &json!([{"id": "X"}])));
        assert!(!valid_response("config/folders", &json!({"id": "X"})));
        assert!(valid_response(
            "system/connections",
            &json!({"connections": {}})
        ));
        assert!(!valid_response(
            "system/connections",
            &json!({"connections": []})
        ));
        assert!(valid_response(
            "db/status?folder=a",
            &json!({"state": "idle"})
        ));
        assert!(!valid_response(
            "db/completion?device=a",
            &json!({"completion": "1"})
        ));
        assert!(!valid_response("stats/folder", &json!(3)));
    }

    #[test]
    fn client_talks_to_a_local_server() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server = std::thread::spawn(move || -> std::io::Result<String> {
            let mut seen = String::new();
            for reply in [
                "HTTP/1.0 200 OK\r\n\r\n{\"myID\":\"X\"}".to_string(),
                "HTTP/1.0 401 Unauthorized\r\n\r\n".to_string(),
            ] {
                let (mut socket, _) = listener.accept()?;
                let mut buffer = [0u8; 2048];
                let count = socket.read(&mut buffer)?;
                if seen.is_empty() {
                    seen = String::from_utf8_lossy(&buffer[..count]).into_owned();
                }
                socket.write_all(reply.as_bytes())?;
            }
            Ok(seen)
        });
        let client = Client::new(
            local_base(&format!("http://127.0.0.1:{port}"))?,
            "KEY".into(),
        );
        assert_eq!(client.get("system/status")?["myID"], "X");
        let error = client.get("system/status").err().map(|e| e.to_string());
        assert_eq!(error.as_deref(), Some("Syncthing rejected the API key"));
        let request = server.join().map_err(|_| anyhow!("server panicked"))??;
        assert!(request.starts_with("GET /rest/system/status HTTP/1.0\r\n"));
        assert!(request.contains("X-API-Key: KEY\r\n"));
        assert!(request.contains("Connection: close\r\n"));
        Ok(())
    }
}
