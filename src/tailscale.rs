//! Parsing and validation for `tailscale status --json`.

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::Value;

pub const MAX_PEERS: usize = 48;
pub const MAX_HEALTH: usize = 4;
pub const UNREADABLE: &str = "Cannot read Tailscale status. Check that tailscaled is running.";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peer {
    pub name: String,
    pub dns: String,
    pub ip: String,
    pub online: bool,
    pub exit_node: bool,
    pub exit_available: bool,
    pub connection: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub r#type: String,
    pub state: String,
    pub name: String,
    pub ip: String,
    pub tailnet: String,
    pub health: Vec<String>,
    pub auth_url: String,
    pub peers: Vec<Peer>,
    pub error: Option<String>,
    pub busy: bool,
    pub action_error: Option<String>,
}

impl Status {
    pub fn unreadable() -> Self {
        Self {
            r#type: "status".into(),
            state: "Unknown".into(),
            name: String::new(),
            ip: String::new(),
            tailnet: String::new(),
            health: Vec::new(),
            auth_url: String::new(),
            peers: Vec::new(),
            error: Some(UNREADABLE.into()),
            busy: false,
            action_error: None,
        }
    }
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_string()
}

fn first_ip(value: &Value) -> String {
    value
        .as_array()
        .and_then(|ips| ips.first())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn parse_peer(peer: &Value) -> Peer {
    let host = text(peer, "HostName");
    let dns = text(peer, "DNSName");
    let name = if !host.is_empty() {
        host
    } else if !dns.is_empty() {
        dns.clone()
    } else {
        "Peer".to_string()
    };
    let connection = if !text(peer, "CurAddr").is_empty() {
        "Direct"
    } else if peer["Active"] == true && !text(peer, "Relay").is_empty() {
        "Relay"
    } else {
        "Idle"
    };
    Peer {
        name,
        dns: dns.strip_suffix('.').unwrap_or(&dns).to_string(),
        ip: first_ip(&peer["TailscaleIPs"]),
        online: peer["Online"] == true,
        exit_node: peer["ExitNode"] == true,
        exit_available: peer["ExitNodeOption"] == true,
        connection: connection.into(),
    }
}

pub fn parse_status(json: &str) -> Result<Status> {
    let data: Value = serde_json::from_str(json)?;
    let Some(state) = data["BackendState"].as_str() else {
        bail!("Invalid Tailscale status");
    };
    let mut peers: Vec<Peer> = data["Peer"]
        .as_object()
        .map(|map| map.values().map(parse_peer).collect())
        .unwrap_or_default();
    peers.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    peers.truncate(MAX_PEERS);
    let ip = match first_ip(&data["TailscaleIPs"]) {
        ip if ip.is_empty() => first_ip(&data["Self"]["TailscaleIPs"]),
        ip => ip,
    };
    let auth_url = text(&data, "AuthURL");
    Ok(Status {
        r#type: "status".into(),
        state: state.into(),
        name: text(&data["Self"], "HostName"),
        ip,
        tailnet: text(&data["CurrentTailnet"], "Name"),
        health: data["Health"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .take(MAX_HEALTH)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        auth_url: if auth_url.starts_with("https://") {
            auth_url
        } else {
            String::new()
        },
        peers,
        error: None,
        busy: false,
        action_error: None,
    })
}

pub fn toggle_args(state: &str) -> Vec<String> {
    if state == "Running" {
        vec!["down".into()]
    } else {
        vec!["up".into(), "--timeout=15s".into()]
    }
}

/// An empty `ip` clears the exit node; otherwise it must name an offered one.
pub fn exit_node_args(status: &Status, ip: &str) -> Result<Vec<String>> {
    if !ip.is_empty()
        && !status
            .peers
            .iter()
            .any(|peer| peer.exit_available && peer.ip == ip)
    {
        bail!("Unknown exit node");
    }
    Ok(vec!["set".into(), format!("--exit-node={ip}")])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "BackendState": "Running",
        "AuthURL": "https://login.example/a",
        "TailscaleIPs": ["100.64.0.1", "fd7a::1"],
        "Self": {"HostName": "alpha"},
        "CurrentTailnet": {"Name": "example.net"},
        "Health": ["a", "b", "c", "d", "e"],
        "Peer": {
            "k1": {"HostName": "zulu", "DNSName": "zulu.example.net.", "TailscaleIPs": ["100.64.0.2"],
                   "Online": true, "CurAddr": "192.0.2.1:41641"},
            "k2": {"HostName": "Bravo", "DNSName": "bravo.example.net.", "TailscaleIPs": ["100.64.0.3"],
                   "Online": true, "Active": true, "Relay": "sea", "ExitNodeOption": true},
            "k3": {"HostName": "", "DNSName": "ghost.example.net.", "TailscaleIPs": [],
                   "Online": false, "ExitNode": true, "ExitNodeOption": true}
        }
    }"#;

    #[test]
    fn parses_and_sorts() -> Result<()> {
        let status = parse_status(SAMPLE)?;
        assert_eq!(status.state, "Running");
        assert_eq!(status.name, "alpha");
        assert_eq!(status.ip, "100.64.0.1");
        assert_eq!(status.tailnet, "example.net");
        assert_eq!(status.health.len(), 4);
        assert_eq!(status.auth_url, "https://login.example/a");
        let names: Vec<_> = status.peers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Bravo", "zulu", "ghost.example.net."]);
        assert_eq!(status.peers[0].connection, "Relay");
        assert_eq!(status.peers[1].connection, "Direct");
        assert_eq!(status.peers[1].dns, "zulu.example.net");
        assert_eq!(status.peers[2].connection, "Idle");
        assert!(status.peers[2].exit_node);
        Ok(())
    }

    #[test]
    fn rejects_non_https_auth_url_and_bad_documents() -> Result<()> {
        let status = parse_status(r#"{"BackendState":"NeedsLogin","AuthURL":"http://x"}"#)?;
        assert_eq!(status.auth_url, "");
        assert!(status.peers.is_empty());
        assert!(parse_status(r#"{"Peer":{}}"#).is_err());
        assert!(parse_status("not json").is_err());
        Ok(())
    }

    #[test]
    fn caps_peers() -> Result<()> {
        let peers: Vec<String> = (0..60)
            .map(|i| format!(r#""k{i}":{{"HostName":"h{i}","TailscaleIPs":["100.64.1.{i}"]}}"#))
            .collect();
        let json = format!(
            r#"{{"BackendState":"Running","Peer":{{{}}}}}"#,
            peers.join(",")
        );
        assert_eq!(parse_status(&json)?.peers.len(), MAX_PEERS);
        Ok(())
    }

    #[test]
    fn toggle_depends_on_state() {
        assert_eq!(toggle_args("Running"), ["down"]);
        assert_eq!(toggle_args("Stopped"), ["up", "--timeout=15s"]);
    }

    #[test]
    fn exit_node_must_be_offered() -> Result<()> {
        let status = parse_status(SAMPLE)?;
        assert_eq!(
            exit_node_args(&status, "100.64.0.3")?,
            ["set", "--exit-node=100.64.0.3"]
        );
        assert_eq!(exit_node_args(&status, "")?, ["set", "--exit-node="]);
        assert!(exit_node_args(&status, "100.64.0.2").is_err());
        assert!(exit_node_args(&status, "100.64.9.9").is_err());
        Ok(())
    }

    #[test]
    fn unreadable_status_is_empty() {
        let status = Status::unreadable();
        assert_eq!(status.state, "Unknown");
        assert!(status.error.is_some() && status.peers.is_empty());
    }
}
