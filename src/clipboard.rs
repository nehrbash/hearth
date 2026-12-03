use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use smithay_client_toolkit::data_device_manager::{
    ReadPipe, WritePipe, data_offer::SelectionOffer,
};

pub const MAX_PASTE_BYTES: usize = 256 * 1024;
const MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
const READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct PasteResult {
    pub focus_epoch: u64,
    pub channel_epoch: u64,
    pub channel_seq: u64,
    pub focused_key: String,
    pub text: String,
}

#[derive(Debug)]
struct WorkerResult {
    request_id: u64,
    focus_epoch: u64,
    channel_epoch: u64,
    channel_seq: u64,
    focused_key: String,
    text: Option<String>,
}

pub struct Clipboard {
    next_request_id: u64,
    active_request: Option<u64>,
    results_tx: mpsc::Sender<WorkerResult>,
    results_rx: Receiver<WorkerResult>,
    wake_reader: UnixStream,
    wake_writer: UnixStream,
    writers: Arc<AtomicUsize>,
}

impl Clipboard {
    pub fn new() -> io::Result<Self> {
        let (wake_reader, wake_writer) = UnixStream::pair()?;
        wake_reader.set_nonblocking(true)?;
        wake_writer.set_nonblocking(true)?;
        let (results_tx, results_rx) = mpsc::channel();
        Ok(Self {
            next_request_id: 0,
            active_request: None,
            results_tx,
            results_rx,
            wake_reader,
            wake_writer,
            writers: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn wake_fd(&self) -> i32 {
        self.wake_reader.as_raw_fd()
    }

    pub fn send_text(&self, mut pipe: WritePipe, text: Arc<str>) -> io::Result<()> {
        if self
            .writers
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 4).then_some(count + 1)
            })
            .is_err()
        {
            return Err(io::Error::other("Clipboard transfer limit reached"));
        }
        let writers = self.writers.clone();
        let spawned = thread::Builder::new()
            .name("hearth-clipboard-write".into())
            .spawn(move || {
                struct Transfer(Arc<AtomicUsize>);
                impl Drop for Transfer {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                let _transfer = Transfer(writers);
                let _ = write_text(&mut pipe, text.as_bytes());
            });
        if let Err(error) = spawned {
            self.writers.fetch_sub(1, Ordering::AcqRel);
            return Err(error);
        }
        Ok(())
    }

    pub fn request_paste(
        &mut self,
        offer: Option<SelectionOffer>,
        focus_epoch: u64,
        channel_epoch: u64,
        channel_seq: u64,
        focused_key: String,
    ) -> io::Result<bool> {
        if self.active_request.is_some() {
            return Ok(false);
        }
        let Some(offer) = offer else {
            return Ok(false);
        };
        let mime = offer.with_mime_types(|types| {
            MIME_TYPES.iter().find_map(|wanted| {
                types
                    .iter()
                    .find(|available| available.eq_ignore_ascii_case(wanted))
                    .cloned()
            })
        });
        let Some(mime) = mime else {
            return Ok(false);
        };
        let pipe = offer
            .receive(mime)
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let request_id = self.next_request_id;
        let tx = self.results_tx.clone();
        let wake = self.wake_writer.try_clone()?;
        thread::Builder::new()
            .name("hearth-clipboard-read".into())
            .spawn(move || {
                let text = read_text(pipe).ok();
                if tx
                    .send(WorkerResult {
                        request_id,
                        focus_epoch,
                        channel_epoch,
                        channel_seq,
                        focused_key,
                        text,
                    })
                    .is_ok()
                {
                    let _ = (&wake).write(&[1]);
                }
            })?;
        self.active_request = Some(request_id);
        Ok(true)
    }

    pub fn take_result(&mut self) -> io::Result<Option<PasteResult>> {
        self.drain_wake()?;
        loop {
            match self.results_rx.try_recv() {
                Ok(result) if self.active_request == Some(result.request_id) => {
                    self.active_request = None;
                    return Ok(result.text.map(|text| PasteResult {
                        focus_epoch: result.focus_epoch,
                        channel_epoch: result.channel_epoch,
                        channel_seq: result.channel_seq,
                        focused_key: result.focused_key,
                        text,
                    }));
                }
                Ok(_) => continue,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return Ok(None),
            }
        }
    }

    fn drain_wake(&mut self) -> io::Result<()> {
        let mut bytes = [0; 64];
        loop {
            match self.wake_reader.read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

fn write_text(pipe: &mut WritePipe, text: &[u8]) -> io::Result<()> {
    if text.len() > MAX_PASTE_BYTES {
        return Err(io::Error::other("Clipboard text exceeds limit"));
    }
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut remaining = text;
    while !remaining.is_empty() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Clipboard write timed out",
            ));
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe {
            libc::poll(
                &mut descriptor,
                1,
                timeout.as_millis().clamp(1, i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        match pipe.write(remaining) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Clipboard consumer closed",
                ));
            }
            Ok(count) => remaining = &remaining[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_text(mut pipe: ReadPipe) -> io::Result<String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut bytes = Vec::with_capacity(MAX_PASTE_BYTES.min(4096));
    let mut buffer = [0; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "clipboard read timed out",
            ));
        }
        let mut descriptor = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "clipboard read timed out",
            ));
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let limit = (MAX_PASTE_BYTES + 1 - bytes.len()).min(buffer.len());
        let read = pipe.read(&mut buffer[..limit])?;
        if read == 0 {
            return decode_text(bytes);
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() > MAX_PASTE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard text exceeds limit",
            ));
        }
    }
}

fn decode_text(bytes: Vec<u8>) -> io::Result<String> {
    if bytes.len() > MAX_PASTE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clipboard text exceeds limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_transfers_unicode_without_blocking_the_caller() -> io::Result<()> {
        let clipboard = Clipboard::new()?;
        let (mut reader, writer) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(2)))?;
        let text: Arc<str> = Arc::from("λ\nselected text".repeat(4096));
        let buffer_size = 1024i32;
        if unsafe {
            libc::setsockopt(
                writer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&buffer_size as *const i32).cast(),
                std::mem::size_of::<i32>() as _,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let started = Instant::now();
        clipboard.send_text(std::os::fd::OwnedFd::from(writer).into(), text.clone())?;
        assert!(started.elapsed() < Duration::from_millis(250));
        let mut result = String::new();
        reader.read_to_string(&mut result)?;
        assert_eq!(result, text.as_ref());
        Ok(())
    }

    #[test]
    fn clipboard_write_rejects_oversize_before_sending_bytes() -> io::Result<()> {
        let (mut reader, writer) = UnixStream::pair()?;
        let mut pipe = WritePipe::from(std::os::fd::OwnedFd::from(writer));
        assert!(write_text(&mut pipe, &vec![b'a'; MAX_PASTE_BYTES + 1]).is_err());
        drop(pipe);
        let mut received = Vec::new();
        reader.read_to_end(&mut received)?;
        assert!(received.is_empty());
        Ok(())
    }

    #[test]
    fn bounds_clipboard_bytes_before_utf8_conversion() -> io::Result<()> {
        let oversized = vec![b'a'; MAX_PASTE_BYTES + 1];
        assert!(decode_text(oversized).is_err());
        Ok(())
    }

    #[test]
    fn accepts_exact_limit_utf8_without_truncation() -> io::Result<()> {
        let input = vec![b'a'; MAX_PASTE_BYTES];
        assert_eq!(decode_text(input)?.len(), MAX_PASTE_BYTES);
        Ok(())
    }

    #[test]
    fn rejects_invalid_utf8() -> io::Result<()> {
        assert!(decode_text(vec![0xff]).is_err());
        Ok(())
    }
}
