//! Prints how loud what the default output plays is at each pitch, for sound visualisers.

use anyhow::{Context, Result, bail, ensure};
use hearth::spectrum::{CHANNELS, RATE, Spectrum};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{Object, Pod, Value, serialize::PodSerializer},
    },
    stream::{StreamBox, StreamFlags, StreamState},
};
use std::{
    cell::RefCell,
    io::Write,
    rc::Rc,
    time::{Duration, Instant},
};

const USAGE: &str = "Usage: hearth-spectrum [--bands N] [--channels 1|2] [--fps N]
Prints a line `0;512;1000;` whenever the sound changes: each band's loudness in 0..1000, from the bass up, the right channel after the left.";
/// PipeWire stops calling once nothing plays.
const QUIET: Duration = Duration::from_millis(250);

struct Heard {
    spectrum: Spectrum,
    last: Instant,
    shown: String,
    failed: Option<String>,
}

fn arguments() -> Result<Option<(usize, usize, u32)>> {
    let (mut bands, mut channels, mut fps) = (45, 1, 30);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = || -> Result<u32> {
            args.next()
                .and_then(|value| value.parse().ok())
                .with_context(|| format!("{arg} needs a number\n{USAGE}"))
        };
        match arg.as_str() {
            "--bands" => bands = number()? as usize,
            "--channels" => channels = number()? as usize,
            "--fps" => fps = number()?,
            "--help" => return Ok(None),
            _ => bail!("Unknown argument: {arg}\n{USAGE}"),
        }
    }
    ensure!((1..=240).contains(&fps), "--fps must be 1..240");
    Ok(Some((bands, channels, fps)))
}

fn main() -> Result<()> {
    let Some((bands, channels, fps)) = arguments()? else {
        println!("{USAGE}");
        return Ok(());
    };
    let heard = Rc::new(RefCell::new(Heard {
        spectrum: Spectrum::new(bands, channels)?,
        last: Instant::now(),
        shown: String::new(),
        failed: None,
    }));
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let stream = StreamBox::new(
        &core,
        "hearth-spectrum",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Monitor",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::STREAM_CAPTURE_SINK => "true",
            *pw::keys::STREAM_MONITOR => "true",
            // Listening must not keep an idle output awake.
            *pw::keys::NODE_PASSIVE => "true",
            *pw::keys::NODE_LATENCY => "512/48000",
        },
    )?;

    let (process, state) = (heard.clone(), heard.clone());
    let (state_loop, core_loop) = (main_loop.clone(), main_loop.clone());
    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |_, _, _, new| {
            if let StreamState::Error(error) = new {
                state.borrow_mut().failed = Some(error);
                state_loop.quit();
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let (start, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data().and_then(|all| all.get(start..start + size)) else {
                return;
            };
            let samples: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|sample| f32::from_le_bytes(*sample))
                .collect();
            let mut heard = process.borrow_mut();
            heard.spectrum.push(&samples);
            heard.last = Instant::now();
        })
        .register()?;
    let failure = heard.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, _, message| {
            failure.borrow_mut().failed = Some(message.to_owned());
            core_loop.quit();
        })
        .register();

    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS as u32);
    let format = PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )?
    .0
    .into_inner();
    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [Pod::from_bytes(&format).context("Invalid audio format")?],
    )?;

    let interval = Duration::from_secs(1) / fps;
    let (tick, tick_loop) = (heard.clone(), main_loop.clone());
    let timer = main_loop.loop_().add_timer(move |_| {
        let mut heard = tick.borrow_mut();
        if heard.last.elapsed() > QUIET {
            heard.spectrum.silence();
        }
        let line: String = heard
            .spectrum
            .step(interval.as_secs_f32())
            .iter()
            .map(|level| format!("{};", (level * 1000.0).round()))
            .collect();
        if line != heard.shown {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                tick_loop.quit();
            }
            heard.shown = line;
        }
    });
    timer
        .update_timer(Some(interval), Some(interval))
        .into_result()?;
    main_loop.run();
    match heard.borrow_mut().failed.take() {
        Some(error) => bail!("PipeWire: {error}"),
        None => Ok(()),
    }
}
