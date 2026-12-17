use hearth::capture::{CaptureAgent, CapturePaths, CommandOutput, CommandRunner};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
struct Calls {
    args: Vec<(String, Vec<String>)>,
    clipboard: Vec<u8>,
}

struct FakeCommands {
    calls: Arc<Mutex<Calls>>,
    region: Vec<u8>,
    point: Vec<u8>,
    pixel_png: Vec<u8>,
    image_png: Vec<u8>,
    cancel_select: bool,
}

impl FakeCommands {
    fn record(&self, program: &OsStr, args: &[OsString]) {
        self.calls.lock().expect("calls").args.push((
            program.to_string_lossy().into_owned(),
            args.iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
        ));
    }

    fn output(status: i32, stdout: Vec<u8>) -> Option<CommandOutput> {
        Some(CommandOutput {
            status: ExitStatus::from_raw(status),
            stdout,
            stderr: Vec::new(),
        })
    }
}

impl CommandRunner for FakeCommands {
    fn output(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        _stop_fd: i32,
        _timeout: Duration,
    ) -> anyhow::Result<Option<CommandOutput>> {
        self.record(program, args);
        match program.to_str() {
            Some("slurp") if args.iter().any(|arg| arg == "-p") => Ok(Self::output(
                if self.cancel_select { 256 } else { 0 },
                self.point.clone(),
            )),
            Some("slurp") => Ok(Self::output(
                if self.cancel_select { 256 } else { 0 },
                self.region.clone(),
            )),
            Some("grim") => {
                let path = PathBuf::from(args.last().expect("grim output path"));
                let pixel = args.iter().any(|arg| arg.to_string_lossy().contains("1x1"));
                fs::write(
                    path,
                    if pixel {
                        &self.pixel_png
                    } else {
                        &self.image_png
                    },
                )?;
                Ok(Self::output(0, Vec::new()))
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    fn input_bytes(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        bytes: &[u8],
        _stop_fd: i32,
        _timeout: Duration,
    ) -> anyhow::Result<Option<CommandOutput>> {
        self.record(program, args);
        self.calls.lock().expect("calls").clipboard = bytes.to_vec();
        Ok(Self::output(0, Vec::new()))
    }

    fn input_file(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        path: &Path,
        _stop_fd: i32,
        _timeout: Duration,
    ) -> anyhow::Result<Option<CommandOutput>> {
        self.record(program, args);
        let mut bytes = Vec::new();
        fs::File::open(path)?.read_to_end(&mut bytes)?;
        self.calls.lock().expect("calls").clipboard = bytes;
        Ok(Self::output(0, Vec::new()))
    }
}

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("hearth-capture-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).expect("create test directory");
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn png(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        let pixels = pixel.repeat((width * height) as usize);
        writer.write_image_data(&pixels).expect("pixels");
    }
    bytes
}

fn agent(
    directory: &TempDir,
    calls: Arc<Mutex<Calls>>,
    region: &[u8],
    point: &[u8],
    cancel_select: bool,
) -> CaptureAgent<FakeCommands> {
    CaptureAgent::new(
        CapturePaths::new(
            directory.0.join("cache/hearth/screenshots"),
            directory.0.join("Pictures/Screenshots"),
        ),
        FakeCommands {
            calls,
            region: region.to_vec(),
            point: point.to_vec(),
            pixel_png: png(1, 1, [0x12, 0xab, 0xef, 255]),
            image_png: png(4, 3, [3, 5, 7, 255]),
            cancel_select,
        },
    )
}

#[test]
fn region_capture_uses_documented_geometry_and_streams_png_to_fake_clipboard() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut agent = agent(&directory, calls.clone(), b"-1920,12 640x480\n", b"", false);
    let result = agent
        .execute("capture_region", None, -1)
        .expect("capture")
        .expect("result");
    assert_eq!(result.status, "captured");
    let item = result.item.expect("history item");
    assert!(Path::new(&item.path).starts_with(directory.0.join("cache/hearth/screenshots")));
    assert_eq!(
        fs::read(&item.path).expect("screenshot"),
        png(4, 3, [3, 5, 7, 255])
    );

    let calls = calls.lock().expect("calls");
    assert_eq!(calls.args[0].0, "slurp");
    assert_eq!(
        calls.args[0]
            .1
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["-f", "%x,%y %wx%h"]
    );
    assert_eq!(calls.args[1].0, "grim");
    let grim_args: Vec<_> = calls.args[1].1.iter().map(String::as_str).collect();
    assert_eq!(&grim_args[..2], &["-g", "-1920,12 640x480"]);
    assert!(grim_args[2].starts_with('/'));
    assert_eq!(calls.args[2].0, "wl-copy");
    assert_eq!(
        calls.args[2]
            .1
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["--type", "image/png"]
    );
    assert_eq!(calls.clipboard, png(4, 3, [3, 5, 7, 255]));
}

#[test]
fn point_pick_decodes_one_pixel_and_copies_only_validated_hex() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut agent = agent(&directory, calls.clone(), b"", b"-10,22\n", false);
    let result = agent
        .execute("pick_color", None, -1)
        .expect("pick")
        .expect("result");
    assert_eq!(result.status, "color_picked");
    assert_eq!(result.color.as_deref(), Some("#12abef"));
    let calls = calls.lock().expect("calls");
    assert_eq!(
        calls.args[0]
            .1
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["-p", "-f", "%x,%y"]
    );
    let grim_args: Vec<_> = calls.args[1].1.iter().map(String::as_str).collect();
    assert_eq!(&grim_args[..4], &["-s", "1", "-g", "-10,22 1x1"]);
    assert!(grim_args[4].starts_with('/'));
    assert_eq!(
        calls.args[2]
            .1
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["--type", "text/plain;charset=utf-8"]
    );
    assert_eq!(calls.clipboard, b"#12abef");
}

#[test]
fn selector_cancel_and_malformed_geometry_never_run_grim_or_clipboard() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut cancelled = agent(&directory, calls.clone(), b"", b"", true);
    assert_eq!(
        cancelled
            .execute("capture_region", None, -1)
            .expect("cancel")
            .expect("result")
            .status,
        "cancelled"
    );
    assert_eq!(calls.lock().expect("calls").args.len(), 1);

    let bad_calls = Arc::new(Mutex::new(Calls::default()));
    let mut malformed = agent(
        &directory,
        bad_calls.clone(),
        b"1,2 3x4;touch /tmp/pwned\n",
        b"",
        false,
    );
    assert!(malformed.execute("capture_region", None, -1).is_err());
    assert_eq!(bad_calls.lock().expect("calls").args.len(), 1);
}

#[test]
fn saving_never_replaces_an_existing_file_and_stale_ids_are_rejected() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut agent = agent(&directory, calls, b"", b"", false);
    let captured = agent
        .execute("capture_full", None, -1)
        .expect("capture")
        .expect("result");
    let item = captured.item.expect("item");
    let stale = item.id.clone();
    let snapshot = agent.snapshot().expect("snapshot");
    assert_eq!(snapshot.items.len(), 1);
    let item = &snapshot.items[0];
    let occupied = directory
        .0
        .join("Pictures/Screenshots")
        .join(Path::new(&item.name).with_extension("png"));
    fs::create_dir_all(occupied.parent().expect("parent")).expect("directory");
    fs::write(&occupied, b"keep existing user file").expect("occupied target");

    let saved = agent
        .execute("save", Some(&item.id), -1)
        .expect("save")
        .expect("result");
    assert_eq!(saved.status, "saved");
    let saved_item = saved.item.expect("saved item");
    assert!(saved_item.saved);
    assert!(saved_item.name.ends_with("-1.png"));
    assert_eq!(
        fs::read(occupied).expect("preserved file"),
        b"keep existing user file"
    );
    assert!(!Path::new(&item.path).exists());
    assert!(agent.execute("copy_image", Some(&stale), -1).is_err());
}

#[test]
fn replacing_a_history_file_invalidates_its_actions() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut agent = agent(&directory, calls.clone(), b"", b"", false);
    let item = agent
        .execute("capture_full", None, -1)
        .expect("capture")
        .expect("result")
        .item
        .expect("item");
    let replacement = Path::new(&item.path).with_extension("replacement");
    let replacement_bytes = png(2, 2, [9, 8, 7, 255]);
    fs::write(&replacement, &replacement_bytes).expect("replacement");
    fs::rename(replacement, &item.path).expect("replace history file");
    let count = calls.lock().expect("calls").args.len();
    for action in ["copy_image", "save", "delete"] {
        assert!(agent.execute(action, Some(&item.id), -1).is_err());
    }
    assert_eq!(
        fs::read(&item.path).expect("preserved replacement"),
        replacement_bytes
    );
    assert_eq!(calls.lock().expect("calls").args.len(), count);
}
