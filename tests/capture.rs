use hearth::{
    capture::{
        CaptureAgent, CapturePaths, CommandOutput, CommandRunner, Params, PauseState, pixel_rect,
        recorder_state,
    },
    recording::Recording,
};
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

    fn spawn(&mut self, program: &OsStr, args: &[OsString]) -> anyhow::Result<()> {
        self.record(program, args);
        Ok(())
    }
}

#[test]
fn a_frozen_frame_is_cropped_at_physical_resolution_and_annotated() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let frames = directory.0.join("frames");
    fs::create_dir(&frames).expect("frames");
    let mut agent =
        agent(&directory, calls.clone(), b"", b"", false).with_frames(Some(frames.clone()));
    let params = Params {
        output: Some("DP-1".into()),
        ..Params::default()
    };
    let frozen = agent
        .execute_with("freeze", &params, -1)
        .expect("freeze")
        .expect("result");
    let frame = frozen.frame.expect("frame");
    assert_eq!((frame.width, frame.height, frame.tiles.len()), (4, 3, 1));
    let file = frame.tiles[0]
        .asset
        .strip_prefix("hearth-frames:")
        .expect("asset root");
    assert!(frames.join(file).is_file());

    // The output is shown at half its pixel size.
    let params = Params {
        region: Some([0.0, 0.0, 1.0, 1.0]),
        logical: Some([2.0, 1.5]),
        ..Params::default()
    };
    let result = agent
        .execute_with("capture_frame", &params, -1)
        .expect("crop")
        .expect("result");
    let item = result.item.expect("history item");
    let header = fs::read(&item.path).expect("crop file");
    assert_eq!(&header[16..24], [0, 0, 0, 2, 0, 0, 0, 2]);
    let calls = calls.lock().expect("calls");
    let programs: Vec<_> = calls
        .args
        .iter()
        .map(|(program, _)| program.as_str())
        .collect();
    assert_eq!(programs, ["grim", "wl-copy", "satty"]);
}

#[test]
fn clipboard_only_captures_notify_instead_of_opening_the_editor() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let mut agent = agent(&directory, calls.clone(), b"", b"", false);
    let params = Params {
        geometry: Some("0,0 4x3".into()),
        clipboard_only: true,
        ..Params::default()
    };
    agent
        .execute_with("capture_geometry", &params, -1)
        .expect("capture")
        .expect("result");
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.args.last().expect("call").0, "notify-send");
    assert!(calls.args.iter().all(|(program, _)| program != "satty"));
}

#[test]
fn thumbnails_are_made_one_at_a_time_and_ids_survive_a_refresh() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let frames = directory.0.join("frames");
    fs::create_dir(&frames).expect("frames");
    let mut agent = agent(&directory, calls, b"", b"", false).with_frames(Some(frames));
    for _ in 0..2 {
        agent.execute("capture_full", None, -1).expect("capture");
    }
    let before = agent.snapshot().expect("snapshot");
    assert!(before.items.iter().all(|item| item.thumb.is_none()));
    assert!(agent.thumbnail_step());
    let after = agent.snapshot().expect("snapshot");
    assert_eq!(after.items.iter().filter(|i| i.thumb.is_some()).count(), 1);
    assert_eq!(before.items[0].id, after.items[0].id);
    assert!(agent.thumbnail_step());
    assert!(!agent.thumbnail_step());
}

#[test]
fn a_large_noisy_frame_is_tiled_within_the_asset_limits() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let frames = directory.0.join("frames");
    fs::create_dir(&frames).expect("frames");
    let (width, height) = (3840u32, 2160u32);
    let mut seed = 0x9e37_79b9u32;
    let pixels: Vec<u8> = (0..width * height * 4)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 24) as u8
        })
        .collect();
    let mut noise = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut noise, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&pixels).expect("pixels");
    }
    let mut agent = CaptureAgent::new(
        CapturePaths::new(directory.0.join("cache"), directory.0.join("saved")),
        FakeCommands {
            calls,
            region: Vec::new(),
            point: Vec::new(),
            pixel_png: Vec::new(),
            image_png: noise,
            cancel_select: false,
        },
    )
    .with_frames(Some(frames.clone()));
    let params = Params {
        output: Some("DP-1".into()),
        ..Params::default()
    };
    let frame = agent
        .execute_with("freeze", &params, -1)
        .expect("freeze")
        .expect("result")
        .frame
        .expect("frame");
    for tile in &frame.tiles {
        assert!(tile.width <= 2048 && tile.height <= 2048);
        let file = tile.asset.strip_prefix("hearth-frames:").expect("root");
        let bytes = fs::metadata(frames.join(file)).expect("tile").len();
        assert!(bytes <= hearth::image_data::MAX_ASSET_FILE_BYTES, "{bytes}");
    }
}

#[test]
fn previews_of_a_deleted_screenshot_are_removed() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let frames = directory.0.join("frames");
    fs::create_dir(&frames).expect("frames");
    let mut agent = agent(&directory, calls, b"", b"", false).with_frames(Some(frames.clone()));
    for _ in 0..2 {
        agent.execute("capture_full", None, -1).expect("capture");
    }
    while agent.thumbnail_step() {}
    let items = agent.snapshot().expect("snapshot").items;
    let count = || fs::read_dir(&frames).expect("frames").count();
    agent
        .execute("preview", Some(&items[0].id), -1)
        .expect("preview");
    assert_eq!(count(), 3);
    agent
        .execute("delete", Some(&items[0].id), -1)
        .expect("delete");
    assert_eq!(count(), 1, "its thumbnail and view go with it");
    fs::remove_file(&items[1].path).expect("removed outside");
    agent.snapshot().expect("snapshot");
    assert_eq!(count(), 0);
}

#[test]
fn a_stopped_command_takes_its_process_group_with_it() {
    use std::{io::Write, os::fd::AsRawFd, os::unix::net::UnixStream, process::Command};
    let (read, mut write) = UnixStream::pair().expect("pipe");
    write.write_all(b"x").expect("stop");
    let directory = TempDir::new();
    let marker = directory.0.join("survived");
    let mut command = Command::new("sh");
    command
        .args(["-c", "(sleep 1; touch \"$0\") & sleep 5"])
        .arg(&marker);
    let started = std::time::Instant::now();
    let out = hearth::capture::run_cancellable(
        &mut command,
        read.as_raw_fd(),
        Duration::from_secs(10),
        Duration::ZERO,
    )
    .expect("run");
    assert!(out.is_none());
    assert!(started.elapsed() < Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!marker.exists(), "the helper was killed too");
}

#[test]
fn recordings_list_newest_first_and_only_listed_ones_can_be_deleted() {
    let directory = TempDir::new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let videos = directory.0.join("Recordings");
    fs::create_dir(&videos).expect("videos");
    for name in [
        "recording_20260101_10-00-00.mp4",
        "recording-20260301-090000.mp4",
        "holiday.mp4",
    ] {
        fs::write(videos.join(name), b"video").expect("video");
    }
    let mut agent =
        agent(&directory, calls.clone(), b"", b"", false).with_recordings(Some(videos.clone()));
    let listed = agent.snapshot().expect("snapshot").recordings;
    let names: Vec<_> = listed.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "recording-20260301-090000.mp4",
            "recording_20260101_10-00-00.mp4"
        ]
    );
    assert_eq!(listed[0].stamp.as_deref(), Some("20260301090000"));
    agent
        .execute("play_recording", Some(&listed[0].id), -1)
        .expect("play");
    assert_eq!(calls.lock().expect("calls").args[0].0, "xdg-open");
    assert!(agent.execute("delete_recording", Some("r0-0"), -1).is_err());
    agent
        .execute("delete_recording", Some(&listed[0].id), -1)
        .expect("delete");
    assert!(!videos.join(names[0]).exists());
    assert!(videos.join("holiday.mp4").exists());
}

#[test]
fn elapsed_time_stops_while_paused() {
    let paused = PauseState::default().toggled(5_000);
    assert_eq!(paused.elapsed_ms(1_000, 60_000), 4_000);
    let resumed = paused.toggled(9_000);
    assert_eq!(resumed.elapsed_ms(1_000, 10_000), 5_000);
    let recording = Recording {
        pid: 1,
        path: "/v/r.mp4".into(),
        target: "DP-1".into(),
        started_at_ms: 1_000,
    };
    let state = recorder_state(Some(&recording), paused, 8_000);
    assert_eq!((state.state, state.elapsed_ms), ("paused", 4_000));
    assert_eq!(recorder_state(None, paused, 8_000).state, "idle");
}

#[test]
fn frame_regions_scale_and_clamp_to_the_frame() {
    assert_eq!(
        pixel_rect([100.0, 50.0, 200.0, 100.0], [1920.0, 1080.0], (3840, 2160)),
        Some((200, 100, 400, 200))
    );
    assert_eq!(
        pixel_rect([-10.0, 0.0, 30.0, 2000.0], [1920.0, 1080.0], (1920, 1080)),
        Some((0, 0, 20, 1080))
    );
    assert_eq!(
        pixel_rect([0.0, 0.0, 0.0, 5.0], [10.0, 10.0], (10, 10)),
        None
    );
    assert_eq!(
        pixel_rect([0.0, 0.0, 5.0, 5.0], [0.0, 10.0], (10, 10)),
        None
    );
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
    let mut agent = agent(&directory, calls.clone(), b"", b"", false);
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
    let (program, args) = calls
        .lock()
        .expect("calls")
        .args
        .last()
        .cloned()
        .expect("call");
    assert_eq!(program, "notify-send");
    assert_eq!(args[4], "Saved");
    assert!(args[5].starts_with("Kept in "));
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
