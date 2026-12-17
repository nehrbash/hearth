//! Asset roots: PNG files that image nodes name and the renderer loads.
//!
//! A root is one real directory, held open as an `O_PATH` descriptor. Every lookup is an
//! `openat2` beneath that descriptor with symlinks and magic links refused, so wire data
//! can name only regular files inside a root. Validation reads the first 33 bytes only;
//! decoding runs on a worker thread and finishes into a renderer-wide cache.

use crate::{image_data, scene::ImageAsset};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    ffi::CString,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, MetadataExt},
        },
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
};

/// Distinct assets one channel may reference, committed tree plus pending patch.
pub const MAX_CHANNEL_ASSETS: usize = 128;
/// Decoded RGBA one channel may reference across all image kinds.
pub const MAX_CHANNEL_BYTES: usize = 64 * 1024 * 1024;
/// Renderer-wide bound on cached decoded images that no scene references.
pub const DEFAULT_CACHE_BYTES: usize = 256 * 1024 * 1024;

const MAX_NAME_BYTES: usize = 255;
const MAX_NAME_DEPTH: usize = 8;
const HEADER_BYTES: usize = 33;

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

/// Called from the decode worker when an asset finishes; must not block.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RootId(u16);

/// An asset's identity: the root it lives in and its path beneath it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AssetKey {
    root: RootId,
    name: Box<str>,
}

impl AssetKey {
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Identifies one version of a file, so a replaced file is decoded again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

/// A validated asset: opened beneath its root, signature and header checked, not decoded.
#[derive(Clone, Debug)]
pub struct AssetRef {
    key: AssetKey,
    stamp: Stamp,
    width: u32,
    height: u32,
    file: Arc<File>,
}

impl AssetRef {
    pub fn key(&self) -> &AssetKey {
        &self.key
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    /// Decoded RGBA size.
    pub fn rgba_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

fn open_root(dir: &Path) -> Result<OwnedFd> {
    let path = CString::new(dir.as_os_str().as_bytes()).context("asset root contains NUL")?;
    // A symlinked root would make art from outside the package addressable.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    ensure!(
        fd >= 0,
        "asset root {}: {}",
        dir.display(),
        io::Error::last_os_error()
    );
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens `name` for reading beneath `root`; `name` is already checked to hold no NUL.
fn open_beneath(root: RawFd, name: &str) -> io::Result<File> {
    let path = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
    let how = OpenHow {
        // O_NONBLOCK keeps a FIFO from blocking the open; regular files ignore it.
        flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    };
    loop {
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root,
                path.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            return Ok(unsafe { File::from_raw_fd(fd as RawFd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn component_ok(component: &str) -> bool {
    !component.is_empty()
        && component != "."
        && component != ".."
        && component
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn check_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= MAX_NAME_BYTES,
        "asset name must be 1..{MAX_NAME_BYTES} bytes"
    );
    let mut depth = 0;
    for component in path.split('/') {
        depth += 1;
        ensure!(
            component_ok(component),
            "asset name components must match [A-Za-z0-9._-]+ and not be . or .."
        );
    }
    ensure!(
        depth <= MAX_NAME_DEPTH,
        "asset name is deeper than {MAX_NAME_DEPTH} components"
    );
    Ok(())
}

struct Root {
    prefix: Option<String>,
    fd: OwnedFd,
}

#[derive(Debug)]
enum State {
    Pending,
    Ready(ImageAsset),
    Failed(String),
}

struct Entry {
    stamp: Stamp,
    state: State,
    used: u64,
    waiters: Vec<Waker>,
}

struct Cache {
    entries: HashMap<AssetKey, Entry>,
    tick: u64,
    /// Decoded RGBA of every ready entry, referenced or not.
    bytes: usize,
    limit: usize,
}

fn rgba_of(asset: &ImageAsset) -> usize {
    asset.width() as usize * asset.height() as usize * 4
}

impl Cache {
    fn touch(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Drops unreferenced ready entries, least recently used first, until the cache fits.
    /// `keep` is the entry a decode just finished, which its waiters have yet to collect.
    fn evict(&mut self, keep: Option<&AssetKey>) {
        while self.bytes > self.limit {
            let victim = self
                .entries
                .iter()
                .filter_map(|(key, entry)| match &entry.state {
                    State::Ready(asset) if asset.handles() == 1 && Some(key) != keep => {
                        Some((entry.used, key.clone()))
                    }
                    _ => None,
                })
                .min()
                .map(|(_, key)| key);
            let Some(key) = victim else { break };
            if let Some(Entry {
                state: State::Ready(asset),
                ..
            }) = self.entries.remove(&key)
            {
                self.bytes -= rgba_of(&asset);
            }
        }
    }

    fn forget(&mut self, key: &AssetKey) {
        if let Some(Entry {
            state: State::Ready(asset),
            ..
        }) = self.entries.remove(key)
        {
            self.bytes -= rgba_of(&asset);
        }
    }
}

struct Shared {
    cache: Mutex<Cache>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, key: &AssetKey, stamp: Stamp, result: Result<ImageAsset>) {
        let waiters = {
            let mut cache = self.lock();
            let used = cache.touch();
            let Some(entry) = cache.entries.get_mut(key) else {
                return;
            };
            if entry.stamp != stamp || !matches!(entry.state, State::Pending) {
                return;
            }
            entry.used = used;
            let waiters = std::mem::take(&mut entry.waiters);
            match result {
                Ok(asset) => {
                    let bytes = rgba_of(&asset);
                    entry.state = State::Ready(asset);
                    cache.bytes += bytes;
                    cache.evict(Some(key));
                }
                Err(error) => entry.state = State::Failed(format!("{error:#}")),
            }
            waiters
        };
        for wake in waiters {
            wake();
        }
    }
}

struct Job {
    key: AssetKey,
    stamp: Stamp,
    width: u32,
    height: u32,
    file: Arc<File>,
}

fn decode(file: &File, stamp: Stamp, width: u32, height: u32) -> Result<ImageAsset> {
    let mut bytes = vec![0; usize::try_from(stamp.size).context("PNG file size")?];
    file.read_exact_at(&mut bytes, 0)
        .context("reading PNG asset")?;
    image_data::decode_asset_png(&bytes, width, height)
}

/// The asset roots of one renderer, with the decode worker and the shared decoded cache.
pub struct AssetRoots {
    roots: Vec<Root>,
    shared: Arc<Shared>,
    jobs: mpsc::Sender<Job>,
}

impl std::fmt::Debug for AssetRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetRoots")
            .field("roots", &self.roots.len())
            .finish_non_exhaustive()
    }
}

impl AssetRoots {
    /// Opens each directory as a root. The first is addressed by a bare name; each later
    /// one by `<directory name>:<name>`. Roots are never merged.
    pub fn open(dirs: &[PathBuf]) -> Result<Self> {
        Self::open_with(dirs, DEFAULT_CACHE_BYTES)
    }

    pub fn open_with(dirs: &[PathBuf], cache_bytes: usize) -> Result<Self> {
        ensure!(dirs.len() <= usize::from(u16::MAX), "too many asset roots");
        let mut roots: Vec<Root> = Vec::new();
        for (index, dir) in dirs.iter().enumerate() {
            let prefix = if index == 0 {
                None
            } else {
                let name = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| component_ok(name))
                    .with_context(|| {
                        format!(
                            "asset root {} needs a directory name usable as a prefix",
                            dir.display()
                        )
                    })?;
                ensure!(
                    roots
                        .iter()
                        .all(|root| root.prefix.as_deref() != Some(name)),
                    "asset root prefix {name} is used twice"
                );
                Some(name.to_owned())
            };
            roots.push(Root {
                prefix,
                fd: open_root(dir)?,
            });
        }
        let shared = Arc::new(Shared {
            cache: Mutex::new(Cache {
                entries: HashMap::new(),
                tick: 0,
                bytes: 0,
                limit: cache_bytes,
            }),
        });
        let (jobs, queue) = mpsc::channel::<Job>();
        let worker = shared.clone();
        thread::Builder::new()
            .name("hearth-assets".into())
            .spawn(move || {
                for job in queue {
                    let result = decode(&job.file, job.stamp, job.width, job.height);
                    worker.finish(&job.key, job.stamp, result);
                }
            })
            .context("starting asset decode worker")?;
        Ok(Self {
            roots,
            shared,
            jobs,
        })
    }

    fn root_for<'a>(&self, asset: &'a str) -> Result<(RootId, &'a str)> {
        let (prefix, path) = match asset.split_once(':') {
            Some((prefix, path)) => (Some(prefix), path),
            None => (None, asset),
        };
        let index = self
            .roots
            .iter()
            .position(|root| root.prefix.as_deref() == prefix)
            .with_context(|| match prefix {
                Some(prefix) => format!("no asset root {prefix}"),
                None => "no asset root configured".into(),
            })?;
        check_path(path)?;
        Ok((RootId(index as u16), path))
    }

    /// Opens and checks one asset without decoding it: name rules, containment, a regular
    /// file, the PNG signature and IHDR, and the side limit.
    pub fn resolve(&self, asset: &str) -> Result<AssetRef> {
        let invalid = |error: anyhow::Error| error.context(format!("asset {asset:?}"));
        let (root, path) = self.root_for(asset).map_err(invalid)?;
        let fd = self.roots[usize::from(root.0)].fd.as_raw_fd();
        let file = open_beneath(fd, path)
            .map_err(|error| invalid(anyhow::anyhow!("cannot open: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| invalid(anyhow::anyhow!("cannot stat: {error}")))?;
        ensure!(metadata.is_file(), "asset {asset:?} is not a regular file");
        ensure!(
            (HEADER_BYTES as u64..=image_data::MAX_ASSET_FILE_BYTES).contains(&metadata.len()),
            "asset {asset:?} is {} bytes; PNG assets are {HEADER_BYTES}..{}",
            metadata.len(),
            image_data::MAX_ASSET_FILE_BYTES
        );
        let mut header = [0; HEADER_BYTES];
        file.read_exact_at(&mut header, 0)
            .map_err(|error| invalid(anyhow::anyhow!("cannot read: {error}")))?;
        let (width, height) = image_data::asset_dimensions(&header).map_err(invalid)?;
        let stamp = Stamp {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
        };
        Ok(AssetRef {
            key: AssetKey {
                root,
                name: path.into(),
            },
            stamp,
            width,
            height,
            file: Arc::new(file),
        })
    }

    /// The decoded image if it is ready. Otherwise queues the decode if none is running,
    /// registers `waker` to fire when it finishes, and returns `None`. A failed decode
    /// is reported once and forgotten.
    pub fn request(&self, asset: &AssetRef, waker: &Waker) -> Result<Option<ImageAsset>> {
        let mut cache = self.shared.lock();
        let used = cache.touch();
        if let Some(entry) = cache.entries.get_mut(&asset.key)
            && entry.stamp == asset.stamp
        {
            entry.used = used;
            match &entry.state {
                State::Ready(image) => return Ok(Some(image.clone())),
                State::Pending => {
                    entry.waiters.push(waker.clone());
                    return Ok(None);
                }
                State::Failed(message) => {
                    let message = message.clone();
                    cache.forget(&asset.key);
                    cache.entries.remove(&asset.key);
                    bail!("asset {:?}: {message}", asset.key.name);
                }
            }
        }
        cache.forget(&asset.key);
        cache.entries.insert(
            asset.key.clone(),
            Entry {
                stamp: asset.stamp,
                state: State::Pending,
                used,
                waiters: vec![waker.clone()],
            },
        );
        drop(cache);
        self.jobs
            .send(Job {
                key: asset.key.clone(),
                stamp: asset.stamp,
                width: asset.width,
                height: asset.height,
                file: asset.file.clone(),
            })
            .context("asset decode worker stopped")?;
        Ok(None)
    }

    /// The decoded image, decoding on the calling thread when it is not cached. For
    /// scenes that never see a channel validation first; a channel's pinned images are
    /// always cached.
    pub fn load(&self, asset: &AssetRef) -> Result<ImageAsset> {
        {
            let mut cache = self.shared.lock();
            let used = cache.touch();
            if let Some(entry) = cache.entries.get_mut(&asset.key)
                && entry.stamp == asset.stamp
                && let State::Ready(image) = &entry.state
            {
                entry.used = used;
                return Ok(image.clone());
            }
        }
        let image = decode(&asset.file, asset.stamp, asset.width, asset.height)
            .with_context(|| format!("asset {:?}", asset.key.name))?;
        let mut cache = self.shared.lock();
        let used = cache.touch();
        cache.forget(&asset.key);
        cache.bytes += rgba_of(&image);
        cache.entries.insert(
            asset.key.clone(),
            Entry {
                stamp: asset.stamp,
                state: State::Ready(image.clone()),
                used,
                waiters: Vec::new(),
            },
        );
        cache.evict(Some(&asset.key));
        Ok(image)
    }

    /// Evicts unreferenced images beyond the cache bound; scenes dropping their handles
    /// is not observable, so callers trim when a scene is replaced.
    pub fn trim(&self) {
        self.shared.lock().evict(None);
    }

    /// Decoded bytes held by the cache, referenced or not.
    pub fn cached_bytes(&self) -> usize {
        self.shared.lock().bytes
    }

    pub fn cached_entries(&self) -> usize {
        self.shared.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "hearth-assets-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(path.join("assets"))?;
            Ok(Self(path))
        }
        fn root(&self) -> PathBuf {
            self.0.join("assets")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn png(width: u32, height: u32) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()?
            .write_image_data(&vec![7; width as usize * height as usize * 4])?;
        Ok(out)
    }

    fn waker() -> (Waker, Arc<AtomicU64>) {
        let count = Arc::new(AtomicU64::new(0));
        let seen = count.clone();
        (
            Arc::new(move || {
                seen.fetch_add(1, Ordering::SeqCst);
            }),
            count,
        )
    }

    fn ready(roots: &AssetRoots, asset: &AssetRef) -> Result<ImageAsset> {
        let (wake, _) = waker();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(image) = roots.request(asset, &wake)? {
                return Ok(image);
            }
            ensure!(Instant::now() < deadline, "decode timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn names_are_rejected_before_any_file_access() -> Result<()> {
        let dir = Dir::new()?;
        std::fs::write(dir.root().join("a.png"), png(1, 1)?)?;
        let roots = AssetRoots::open(&[dir.root()])?;
        assert!(roots.resolve("a.png").is_ok());
        for bad in [
            "",
            "..",
            "../a.png",
            "x/../a.png",
            "/a.png",
            "/etc/passwd",
            "a//b.png",
            "./a.png",
            "a.png/",
            "a b.png",
            "a\u{0}.png",
            "caf\u{e9}.png",
            "other:a.png",
            &"a/".repeat(9),
            &"x".repeat(256),
        ] {
            assert!(roots.resolve(bad).is_err(), "accepted {bad:?}");
        }
        Ok(())
    }

    #[test]
    fn symlinks_are_refused_even_when_they_stay_inside_the_root() -> Result<()> {
        let dir = Dir::new()?;
        let outside = dir.0.join("outside");
        std::fs::create_dir(&outside)?;
        std::fs::write(outside.join("secret.png"), png(1, 1)?)?;
        std::fs::write(dir.root().join("real.png"), png(1, 1)?)?;
        std::fs::create_dir(dir.root().join("sub"))?;
        std::fs::write(dir.root().join("sub/inner.png"), png(1, 1)?)?;
        symlink(outside.join("secret.png"), dir.root().join("escape.png"))?;
        symlink("real.png", dir.root().join("alias.png"))?;
        symlink(&outside, dir.root().join("linkdir"))?;
        symlink("sub", dir.root().join("subalias"))?;
        let roots = AssetRoots::open(&[dir.root()])?;
        assert!(roots.resolve("real.png").is_ok());
        assert!(roots.resolve("sub/inner.png").is_ok());
        for bad in [
            "escape.png",
            "alias.png",
            "linkdir/secret.png",
            "subalias/inner.png",
        ] {
            assert!(roots.resolve(bad).is_err(), "followed {bad}");
        }
        let linked = dir.0.join("linked-root");
        symlink(dir.root(), &linked)?;
        assert!(AssetRoots::open(&[linked]).is_err());
        Ok(())
    }

    #[test]
    fn the_root_descriptor_survives_the_directory_being_swapped() -> Result<()> {
        let dir = Dir::new()?;
        std::fs::write(dir.root().join("a.png"), png(1, 1)?)?;
        let roots = AssetRoots::open(&[dir.root()])?;
        let moved = dir.0.join("moved");
        std::fs::rename(dir.root(), &moved)?;
        symlink(dir.0.join("outside"), dir.root())?;
        assert!(roots.resolve("a.png").is_ok());
        Ok(())
    }

    #[test]
    fn only_png_files_within_the_limits_validate() -> Result<()> {
        let dir = Dir::new()?;
        let root = dir.root();
        std::fs::write(root.join("fake.png"), vec![b'x'; 200])?;
        std::fs::write(root.join("short.png"), b"\x89PNG\r\n\x1a\n")?;
        std::fs::write(root.join("ok.png"), png(4096, 4)?)?;
        let mut wide = png(4, 4)?;
        wide[16..20].copy_from_slice(&4097u32.to_be_bytes());
        std::fs::write(root.join("wide.png"), &wide)?;
        let mut zero = png(4, 4)?;
        zero[20..24].copy_from_slice(&0u32.to_be_bytes());
        std::fs::write(root.join("zero.png"), &zero)?;
        std::fs::write(root.join("big.png"), vec![0; 17 * 1024 * 1024])?;
        std::fs::create_dir(root.join("dir.png"))?;
        let roots = AssetRoots::open(&[root])?;
        assert_eq!(roots.resolve("ok.png")?.width(), 4096);
        for bad in [
            "fake.png",
            "short.png",
            "wide.png",
            "zero.png",
            "big.png",
            "dir.png",
            "missing.png",
        ] {
            assert!(roots.resolve(bad).is_err(), "accepted {bad}");
        }
        Ok(())
    }

    #[test]
    fn a_fifo_does_not_block_validation() -> Result<()> {
        let dir = Dir::new()?;
        let path = CString::new(dir.root().join("pipe.png").as_os_str().as_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let roots = AssetRoots::open(&[dir.root()])?;
        assert!(roots.resolve("pipe.png").is_err());
        Ok(())
    }

    #[test]
    fn a_bad_body_under_a_good_header_fails_the_decode_once() -> Result<()> {
        let dir = Dir::new()?;
        let mut body = png(8, 8)?;
        let cut = body.len() - 20;
        body.truncate(cut);
        std::fs::write(dir.root().join("cut.png"), &body)?;
        let roots = AssetRoots::open(&[dir.root()])?;
        let asset = roots.resolve("cut.png")?;
        let (wake, woken) = waker();
        assert!(roots.request(&asset, &wake)?.is_none());
        let deadline = Instant::now() + Duration::from_secs(10);
        while woken.load(Ordering::SeqCst) == 0 {
            ensure!(Instant::now() < deadline, "no wake");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(roots.request(&asset, &wake).is_err());
        assert_eq!(roots.cached_entries(), 0);
        Ok(())
    }

    #[test]
    fn decoding_is_shared_and_wakes_every_waiter() -> Result<()> {
        let dir = Dir::new()?;
        std::fs::write(dir.root().join("a.png"), png(64, 64)?)?;
        let roots = AssetRoots::open(&[dir.root()])?;
        let asset = roots.resolve("a.png")?;
        let (first, first_count) = waker();
        let (second, second_count) = waker();
        let pending = roots.request(&asset, &first)?.is_none();
        let again = roots.request(&asset, &second)?;
        let image = ready(&roots, &asset)?;
        if pending && again.is_none() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while first_count.load(Ordering::SeqCst) + second_count.load(Ordering::SeqCst) < 2 {
                ensure!(Instant::now() < deadline, "waiters not woken");
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(image, ready(&roots, &asset)?);
        assert_eq!((image.width(), image.height()), (64, 64));
        Ok(())
    }

    #[test]
    fn a_replaced_file_is_decoded_again() -> Result<()> {
        let dir = Dir::new()?;
        let path = dir.root().join("a.png");
        std::fs::write(&path, png(8, 8)?)?;
        let roots = AssetRoots::open(&[dir.root()])?;
        let before = ready(&roots, &roots.resolve("a.png")?)?;
        std::fs::remove_file(&path)?;
        std::fs::write(&path, png(16, 16)?)?;
        let after = ready(&roots, &roots.resolve("a.png")?)?;
        assert_eq!((before.width(), after.width()), (8, 16));
        Ok(())
    }

    #[test]
    fn unreferenced_images_are_evicted_oldest_first_and_referenced_ones_stay() -> Result<()> {
        let dir = Dir::new()?;
        for name in ["a", "b", "c", "d"] {
            std::fs::write(dir.root().join(format!("{name}.png")), png(100, 100)?)?;
        }
        let one = 100 * 100 * 4;
        let roots = AssetRoots::open_with(&[dir.root()], 2 * one)?;
        let a = ready(&roots, &roots.resolve("a.png")?)?;
        let b = ready(&roots, &roots.resolve("b.png")?)?;
        let c = ready(&roots, &roots.resolve("c.png")?)?;
        assert_eq!(roots.cached_bytes(), 3 * one, "all three are referenced");
        drop(b);
        drop(c);
        roots.trim();
        assert_eq!(roots.cached_bytes(), 2 * one);
        assert_eq!(roots.cached_entries(), 2);
        assert!(roots.load(&roots.resolve("a.png")?)? == a);
        drop(a);
        let _d = ready(&roots, &roots.resolve("d.png")?)?;
        roots.trim();
        assert!(roots.cached_bytes() <= 2 * one);
        Ok(())
    }

    #[test]
    fn eviction_follows_removal_of_the_last_reference() -> Result<()> {
        let dir = Dir::new()?;
        std::fs::write(dir.root().join("a.png"), png(100, 100)?)?;
        let roots = AssetRoots::open_with(&[dir.root()], 1)?;
        let held = ready(&roots, &roots.resolve("a.png")?)?;
        roots.trim();
        assert_eq!(
            roots.cached_entries(),
            1,
            "a referenced image is never evicted"
        );
        drop(held);
        roots.trim();
        assert_eq!(roots.cached_bytes(), 0);
        assert_eq!(roots.cached_entries(), 0);
        Ok(())
    }

    #[test]
    fn later_roots_are_addressed_by_prefix_and_never_merged() -> Result<()> {
        let dir = Dir::new()?;
        let second = dir.0.join("extra");
        std::fs::create_dir(&second)?;
        std::fs::write(dir.root().join("a.png"), png(1, 1)?)?;
        std::fs::write(second.join("b.png"), png(2, 2)?)?;
        let roots = AssetRoots::open(&[dir.root(), second.clone()])?;
        assert_eq!(roots.resolve("a.png")?.width(), 1);
        assert_eq!(roots.resolve("extra:b.png")?.width(), 2);
        assert!(roots.resolve("b.png").is_err());
        assert!(roots.resolve("extra:a.png").is_err());
        assert!(AssetRoots::open(&[dir.root(), second.clone(), dir.0.join("x/extra")]).is_err());
        Ok(())
    }

    /// Decode budget: p99 read-and-decode of a 1619x971 atlas, the size the budget is set for.
    #[test]
    fn decode_p99_for_a_deck_sized_png_stays_within_budget() -> Result<()> {
        let (width, height) = (1619u32, 971u32);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let noise = (state & 0x0f) as u8;
                pixels.extend_from_slice(&[
                    ((x * 255 / width) as u8) ^ noise,
                    ((y * 255 / height) as u8) ^ noise,
                    (((x + y) * 255 / (width + height)) as u8).wrapping_add(noise),
                    if (x / 64 + y / 64) % 5 == 0 { 0 } else { 255 },
                ]);
            }
        }
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&pixels)?;
        let dir = Dir::new()?;
        std::fs::write(dir.root().join("deck.png"), &file)?;
        let runs = if cfg!(debug_assertions) { 3 } else { 100 };
        let mut samples = Vec::with_capacity(runs);
        for _ in 0..runs {
            let roots = AssetRoots::open(&[dir.root()])?;
            let asset = roots.resolve("deck.png")?;
            let start = Instant::now();
            roots.load(&asset)?;
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        let p99 = samples[(samples.len() * 99).div_ceil(100) - 1];
        eprintln!(
            "deck-sized PNG: {} bytes, decode p50 {:.1} ms, p99 {:.1} ms over {runs} runs",
            file.len(),
            samples[samples.len() / 2],
            p99
        );
        if !cfg!(debug_assertions) {
            assert!(
                p99 <= 40.0,
                "decode p99 {p99:.1} ms exceeds the 40 ms budget"
            );
        }
        Ok(())
    }
}
