use crate::{
    audio::AudioSnapshot,
    bluetooth::BluetoothSnapshot,
    network::NetworkSnapshot,
    services::{ServiceEnvelope, Status},
    tray::TraySnapshot,
    upower::UpowerSnapshot,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const MAX_STATUS_AGE: Duration = Duration::from_secs(15);

pub struct BarStatus {
    pub active_window: ServiceEnvelope<ActiveWindow>,
    pub tray: ServiceEnvelope<TraySnapshot>,
    pub audio: ServiceEnvelope<AudioSnapshot>,
    pub network: ServiceEnvelope<NetworkSnapshot>,
    pub bluetooth: ServiceEnvelope<BluetoothSnapshot>,
    pub power: ServiceEnvelope<UpowerSnapshot>,
    pub tasks: ServiceEnvelope<crate::tasks::TasksSnapshot>,
    pub task_remaining_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindow {
    pub title: String,
    pub class: String,
}

impl BarStatus {
    pub fn unavailable() -> Self {
        Self {
            active_window: unavailable_envelope("active-window"),
            tray: unavailable_envelope("tray"),
            audio: unavailable_envelope("audio"),
            network: unavailable_envelope("network"),
            bluetooth: unavailable_envelope("bluetooth"),
            power: unavailable_envelope("upower"),
            tasks: unavailable_envelope("tasks"),
            task_remaining_seconds: 0,
        }
    }

    pub fn expire_stale(&mut self, now_ms: u64) {
        expire(&mut self.active_window, now_ms);
        expire(&mut self.tray, now_ms);
        expire(&mut self.audio, now_ms);
        expire(&mut self.network, now_ms);
        expire(&mut self.bluetooth, now_ms);
        expire(&mut self.power, now_ms);
        expire(&mut self.tasks, now_ms);
    }
}

fn unavailable_envelope<T: serde::Serialize>(service: &str) -> ServiceEnvelope<T> {
    ServiceEnvelope::observed_service(service, Err(anyhow::anyhow!("No observation")))
}

fn expire<T>(envelope: &mut ServiceEnvelope<T>, now_ms: u64) {
    let age = now_ms.saturating_sub(envelope.observed_at_ms);
    let future = envelope.observed_at_ms.saturating_sub(now_ms);
    if age > MAX_STATUS_AGE.as_millis() as u64 || future > 2_000 {
        envelope.status = Status::Unavailable;
        envelope.state = None;
        envelope.error = Some("Observation expired".into());
    }
}

pub fn available<T>(envelope: &ServiceEnvelope<T>) -> Option<&T> {
    (envelope.version == 1 && envelope.status == Status::Available)
        .then_some(envelope.state.as_ref())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_observations_drop_their_state() {
        let mut status = BarStatus::unavailable();
        status.active_window = ServiceEnvelope::observed_service(
            "active-window",
            Ok(super::ActiveWindow {
                title: "Editor — Draft".into(),
                class: "editor".into(),
            }),
        );
        assert!(super::available(&status.active_window).is_some());

        status.expire_stale(status.active_window.observed_at_ms + 15_001);

        assert!(super::available(&status.active_window).is_none());
    }
}
