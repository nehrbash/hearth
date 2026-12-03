use anyhow::{Context, Result, ensure};
use std::{
    io::{BufRead, BufReader},
    os::fd::AsRawFd,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use zbus::{
    blocking::{Connection, connection::Builder},
    zvariant::OwnedObjectPath,
};

const SERVICE: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const DEVICE_PREFIX: &str = "/org/freedesktop/NetworkManager/Devices";

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.0.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Bus(Child, String);

impl Bus {
    fn new() -> Result<Self> {
        let mut process = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut address = String::new();
        BufReader::new(process.stdout.take().context("private bus stdout")?)
            .read_line(&mut address)?;
        ensure!(
            !address.trim().is_empty(),
            "Private bus did not report its address"
        );
        Ok(Self(process, address.trim().into()))
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Manager(Arc<AtomicUsize>);

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        self.0.fetch_add(1, Ordering::SeqCst);
        (0..50)
            .map(|index| {
                OwnedObjectPath::try_from(format!("{DEVICE_PREFIX}/{index}")).expect("device path")
            })
            .collect()
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }
}

struct SlowDevice(Arc<AtomicUsize>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl SlowDevice {
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        if self.0.load(Ordering::SeqCst) % 2 == 1 {
            thread::sleep(Duration::from_millis(120));
        }
        99
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        30
    }

    #[zbus(property)]
    fn interface(&self) -> String {
        "test0".into()
    }

    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").expect("root path")
    }
}

struct Settings;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl Settings {
    #[zbus(property)]
    fn connections(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }
}

fn server(bus: &Bus, calls: Arc<AtomicUsize>) -> Result<Connection> {
    let mut builder = Builder::address(bus.1.as_str())?
        .name(SERVICE)?
        .serve_at(ROOT, Manager(calls.clone()))?
        .serve_at(SETTINGS, Settings)?;
    for index in 0..50 {
        builder = builder.serve_at(
            format!("{DEVICE_PREFIX}/{index}"),
            SlowDevice(calls.clone()),
        )?;
    }
    Ok(builder.build()?)
}

fn read_line(child: &mut Child, timeout: Duration) -> Result<String> {
    let stdout = child.stdout.as_mut().context("worker stdout")?;
    let fd = stdout.as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while Instant::now() < deadline {
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(100) as i32;
        if unsafe { libc::poll(&mut descriptor, 1, wait) } <= 0 {
            continue;
        }
        let count = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        if count == 1 {
            bytes.push(byte[0]);
            if byte[0] == b'\n' {
                return Ok(String::from_utf8(bytes)?);
            }
        }
    }
    anyhow::bail!("Network worker did not emit an event before the deadline")
}

#[test]
fn worker_retries_a_slow_probe_and_stops_during_the_next_probe() -> Result<()> {
    let bus = Bus::new()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let server = server(&bus, calls.clone())?;
    let mut process = Worker(
        Command::new(env!("CARGO_BIN_EXE_hearth-network"))
            .args(["--observe", "--address", &bus.1])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let worker = &mut process.0;

    let unavailable: serde_json::Value =
        serde_json::from_str(&read_line(worker, Duration::from_secs(12))?)?;
    assert_eq!(unavailable["status"], "unavailable");
    let available: serde_json::Value =
        serde_json::from_str(&read_line(worker, Duration::from_secs(8))?)?;
    assert_eq!(available["status"], "available");

    let deadline = Instant::now() + Duration::from_secs(3);
    let child_pid = loop {
        let children = std::fs::read_to_string(format!(
            "/proc/{}/task/{}/children",
            worker.id(),
            worker.id()
        ))?;
        if let Some(pid) = children.split_whitespace().next() {
            break pid.parse::<u32>()?;
        }
        ensure!(
            Instant::now() < deadline,
            "Worker did not start its next probe"
        );
        thread::sleep(Duration::from_millis(10));
    };
    unsafe {
        libc::kill(worker.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if worker.try_wait()?.is_some() {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "Network worker did not stop during a probe"
        );
        thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        !std::path::Path::new(&format!("/proc/{child_pid}")).exists(),
        "Worker left its probe child unreaped"
    );
    server.close()?;
    Ok(())
}
