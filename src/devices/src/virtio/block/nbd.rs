//! Disks served over NBD on a Unix socket.
//!
//! A disk at `PATH` is one of these when a descriptor `PATH.nbd` lies beside
//! it, naming a server's socket and the export to ask it for. The server
//! holds the disk's data and this is only its client: every read, write,
//! flush and discard the guest makes becomes a request on the socket. Nothing
//! here needs a block device of the host's kernel, so it is the same on every
//! host the VMM runs on, and neither side needs root.
//!
//! The protocol is NBD's fixed newstyle negotiation with simple replies. A
//! few connections are kept so requests the VMM makes at once do not queue
//! behind each other.
//!
//! The server can be restarted while the guest runs. A request that fails on
//! the socket is not an error for the guest: the client connects again and
//! issues it again, for as long as `RECONNECT_FOR` allows. Issuing a block
//! write or a discard twice is the same write or discard.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use imago::Storage;
use imago::io_buffers::{IoVector, IoVectorMut};
use imago::storage::PreallocateMode;
use imago::storage::drivers::CommonStorageHelper;
use serde::Deserialize;

const DESCRIPTOR_SUFFIX: &str = ".nbd";
/// As many as the worker has lanes, and one for a request it makes itself.
const CONNECTIONS: usize = 17;
/// How long a request keeps trying to reach a daemon that has gone away.
const RECONNECT_FOR: Duration = Duration::from_secs(120);

const REQUEST_MAGIC: u32 = 0x2560_9513;
const REPLY_MAGIC: u32 = 0x6744_6698;
const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_FLUSH: u16 = 3;
const CMD_TRIM: u16 = 4;

/// The descriptor beside `path`, if there is one.
pub fn descriptor_for(path: &Path) -> Option<PathBuf> {
    let descriptor = PathBuf::from(format!("{}{DESCRIPTOR_SUFFIX}", path.display()));
    descriptor.is_file().then_some(descriptor)
}

/// `PATH.nbd`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    version: u32,
    /// The server's socket.
    socket: PathBuf,
    /// The export to ask the server for.
    export: String,
}

/// Why a request did not complete.
enum Failure {
    /// The server looked at the request and refused it: that is its answer,
    /// and asking again would get the same one.
    Refused(u32),
    /// The connection failed: the server stopped, or was restarted.
    Transport(io::Error),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Transport(e)
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub struct NbdStorage {
    image: PathBuf,
    socket: PathBuf,
    volume: String,
    size: u64,
    connections: Vec<Mutex<Option<Connection>>>,
    next: AtomicUsize,
    handle: AtomicU64,
    helper: CommonStorageHelper,
}

impl fmt::Debug for NbdStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NbdStorage({})", self.volume)
    }
}

impl fmt::Display for NbdStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "nbd:{}", self.volume)
    }
}

/// Connect and negotiate. Returns the stream, ready for requests, and the
/// volume's size.
fn connect(socket: &Path, volume: &str) -> io::Result<(Connection, u64)> {
    let mut s = UnixStream::connect(socket)?;
    // A local socket's buffers are small by default (8 KiB on macOS): one
    // large request would become many exchanges. Ask for room for a whole one.
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        let size: libc::c_int = 2 << 20;
        unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&s),
                libc::SOL_SOCKET,
                option,
                &size as *const _ as *const libc::c_void,
                std::mem::size_of_val(&size) as libc::socklen_t,
            )
        };
    }
    let mut greeting = [0u8; 18];
    s.read_exact(&mut greeting)?;
    if &greeting[..16] != b"NBDMAGICIHAVEOPT" {
        return Err(invalid("the server did not answer as expected"));
    }
    // Fixed newstyle, and no padding after the export's details.
    s.write_all(&3u32.to_be_bytes())?;
    // Ask for the export by name; the answer is its size and its flags.
    s.write_all(b"IHAVEOPT")?;
    s.write_all(&1u32.to_be_bytes())?;
    s.write_all(&(volume.len() as u32).to_be_bytes())?;
    s.write_all(volume.as_bytes())?;
    let mut export = [0u8; 10];
    s.read_exact(&mut export)?;
    let size = u64::from_be_bytes(export[..8].try_into().unwrap());
    // A small reply and its data arrive together: read them in one call.
    let reader = io::BufReader::with_capacity(256 << 10, s.try_clone()?);
    Ok((Connection { writer: s, reader }, size))
}

/// One connection to the server: requests go out on `writer`, and replies
/// are read through `reader`.
struct Connection {
    writer: UnixStream,
    reader: io::BufReader<UnixStream>,
}

impl NbdStorage {
    pub fn open(descriptor: &Path) -> io::Result<Self> {
        let text = std::fs::read(descriptor)?;
        let d: Descriptor = serde_json::from_slice(&text)
            .map_err(|e| invalid(format!("{}: {e}", descriptor.display())))?;
        if d.version != 1 {
            return Err(invalid(format!(
                "{}: version {} is not supported",
                descriptor.display(),
                d.version
            )));
        }
        let image = PathBuf::from(
            descriptor
                .to_string_lossy()
                .trim_end_matches(DESCRIPTOR_SUFFIX),
        );
        let (first, size) = connect(&d.socket, &d.export)?;
        let mut connections = vec![Mutex::new(Some(first))];
        connections.resize_with(CONNECTIONS, || Mutex::new(None));
        Ok(Self {
            image,
            socket: d.socket,
            volume: d.export,
            size,
            connections,
            next: AtomicUsize::new(0),
            handle: AtomicU64::new(1),
            helper: CommonStorageHelper::default(),
        })
    }

    /// One request and its reply on `s`. `data` is what a write sends; `out`
    /// is where a read's bytes go.
    fn exchange(
        &self,
        s: &mut Connection,
        cmd: u16,
        offset: u64,
        data: &[u8],
        out: &mut [u8],
        length: u32,
    ) -> Result<(), Failure> {
        let handle = self.handle.fetch_add(1, Ordering::Relaxed);
        let len = match cmd {
            CMD_READ => out.len() as u32,
            CMD_WRITE => data.len() as u32,
            _ => length,
        };
        // The request and what it writes leave in one call.
        let mut head = Vec::with_capacity(28 + data.len());
        head.resize(28, 0u8);
        head[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
        head[6..8].copy_from_slice(&cmd.to_be_bytes());
        head[8..16].copy_from_slice(&handle.to_be_bytes());
        head[16..24].copy_from_slice(&offset.to_be_bytes());
        head[24..28].copy_from_slice(&len.to_be_bytes());
        if cmd == CMD_WRITE {
            head.extend_from_slice(data);
        }
        s.writer.write_all(&head)?;
        let mut reply = [0u8; 16];
        s.reader.read_exact(&mut reply)?;
        if u32::from_be_bytes(reply[..4].try_into().unwrap()) != REPLY_MAGIC
            || u64::from_be_bytes(reply[8..16].try_into().unwrap()) != handle
        {
            return Err(Failure::Transport(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the server's reply does not match the request",
            )));
        }
        let error = u32::from_be_bytes(reply[4..8].try_into().unwrap());
        if error != 0 {
            return Err(Failure::Refused(error));
        }
        if cmd == CMD_READ {
            s.reader.read_exact(out)?;
        }
        Ok(())
    }

    /// Issue a request, connecting again and issuing it again if the server
    /// goes away in the middle of it.
    fn request(
        &self,
        cmd: u16,
        offset: u64,
        data: &[u8],
        out: &mut [u8],
        length: u32,
    ) -> io::Result<()> {
        // A connection nobody is using, if there is one: a request does not
        // wait behind another while a connection stands idle.
        let first = self.next.fetch_add(1, Ordering::Relaxed);
        let mut held = (0..CONNECTIONS)
            .find_map(|i| self.connections[(first + i) % CONNECTIONS].try_lock().ok())
            .unwrap_or_else(|| self.connections[first % CONNECTIONS].lock().unwrap());
        let started = Instant::now();
        loop {
            if held.is_none() {
                match connect(&self.socket, &self.volume) {
                    Ok((s, _)) => *held = Some(s),
                    Err(e) if started.elapsed() < RECONNECT_FOR => {
                        log::debug!("nbd disk {}: waiting for the server: {e}", self.volume);
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            match self.exchange(held.as_mut().unwrap(), cmd, offset, data, out, length) {
                Ok(()) => return Ok(()),
                Err(Failure::Refused(code)) => {
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                Err(Failure::Transport(e)) if started.elapsed() < RECONNECT_FOR => {
                    log::warn!(
                        "nbd disk {}: lost the server mid-request ({e}); connecting again",
                        self.volume
                    );
                    *held = None;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(Failure::Transport(e)) => return Err(e),
            }
        }
    }
}

impl NbdStorage {
    /// Give a range back to the server, in requests no longer than the
    /// protocol's length field holds.
    fn trim(&self, mut offset: u64, mut length: u64) -> io::Result<()> {
        const MOST: u64 = 1 << 30;
        while length > 0 {
            let now = length.min(MOST);
            self.request(CMD_TRIM, offset, &[], &mut [], now as u32)?;
            offset += now;
            length -= now;
        }
        Ok(())
    }
}

impl Storage for NbdStorage {
    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }

    fn get_filename(&self) -> Option<PathBuf> {
        Some(self.image.clone())
    }

    fn resolve_relative_path<P: AsRef<Path>>(&self, relative: P) -> io::Result<PathBuf> {
        let relative = relative.as_ref();
        if relative.is_absolute() {
            return Ok(relative.to_path_buf());
        }
        Ok(self.image.parent().unwrap_or(Path::new("/")).join(relative))
    }

    async unsafe fn pure_readv(&self, mut bufv: IoVectorMut<'_>, offset: u64) -> io::Result<()> {
        let mut data = vec![0u8; bufv.len() as usize];
        self.request(CMD_READ, offset, &[], &mut data, 0)?;
        bufv.copy_from_slice(&data);
        Ok(())
    }

    async unsafe fn pure_writev(&self, bufv: IoVector<'_>, offset: u64) -> io::Result<()> {
        let mut data = vec![0u8; bufv.len() as usize];
        bufv.copy_into_slice(&mut data);
        self.request(CMD_WRITE, offset, &data, &mut [], 0)
    }

    async unsafe fn pure_write_zeroes(&self, offset: u64, length: u64) -> io::Result<()> {
        // The server reads a trimmed range back as zeros.
        self.trim(offset, length)
    }

    async unsafe fn pure_discard(&self, offset: u64, length: u64) -> io::Result<()> {
        self.trim(offset, length)
    }

    async fn resize(&self, _new_size: u64, _prealloc_mode: PreallocateMode) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the disk's size is set by its server",
        ))
    }

    async fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    async fn sync(&self) -> io::Result<()> {
        self.request(CMD_FLUSH, 0, &[], &mut [], 0)
    }

    async unsafe fn invalidate_cache(&self) -> io::Result<()> {
        Ok(())
    }

    fn get_storage_helper(&self) -> &CommonStorageHelper {
        &self.helper
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    /// A server of one export held in memory. It drops the first `drops`
    /// connections after their first request, as a server restarted would.
    fn serve(listener: UnixListener, disk: Arc<Mutex<Vec<u8>>>, drops: Arc<AtomicUsize>) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut s, disk, drops) = (stream.unwrap(), disk.clone(), drops.clone());
                std::thread::spawn(move || {
                    let size = disk.lock().unwrap().len() as u64;
                    s.write_all(b"NBDMAGICIHAVEOPT\x00\x01").unwrap();
                    let mut hello = [0u8; 4 + 8 + 4 + 4];
                    s.read_exact(&mut hello).unwrap();
                    let name = u32::from_be_bytes(hello[16..].try_into().unwrap()) as usize;
                    s.read_exact(&mut vec![0u8; name]).unwrap();
                    s.write_all(&size.to_be_bytes()).unwrap();
                    s.write_all(&[0, 0]).unwrap();
                    loop {
                        let mut head = [0u8; 28];
                        if s.read_exact(&mut head).is_err() {
                            return;
                        }
                        let cmd = u16::from_be_bytes(head[6..8].try_into().unwrap());
                        let offset = u64::from_be_bytes(head[16..24].try_into().unwrap()) as usize;
                        let len = u32::from_be_bytes(head[24..28].try_into().unwrap()) as usize;
                        let mut data = vec![0u8; if cmd == CMD_WRITE { len } else { 0 }];
                        s.read_exact(&mut data).unwrap();
                        if drops
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                            .is_ok()
                        {
                            return;
                        }
                        let mut reply = Vec::from(REPLY_MAGIC.to_be_bytes());
                        let mut disk = disk.lock().unwrap();
                        let known = matches!(cmd, CMD_READ | CMD_WRITE | CMD_FLUSH | CMD_TRIM)
                            && offset + len <= disk.len();
                        reply.extend_from_slice(&(if known { 0u32 } else { 22 }).to_be_bytes());
                        reply.extend_from_slice(&head[8..16]);
                        match cmd {
                            CMD_READ if known => {
                                reply.extend_from_slice(&disk[offset..offset + len])
                            }
                            CMD_WRITE if known => disk[offset..offset + len].copy_from_slice(&data),
                            CMD_TRIM if known => disk[offset..offset + len].fill(0),
                            _ => {}
                        }
                        s.write_all(&reply).unwrap();
                    }
                });
            }
        });
    }

    fn disk(drops: usize) -> (tempfile::TempDir, NbdStorage, Arc<Mutex<Vec<u8>>>) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let held = Arc::new(Mutex::new(vec![0u8; 1 << 20]));
        serve(
            UnixListener::bind(&socket).unwrap(),
            held.clone(),
            Arc::new(AtomicUsize::new(drops)),
        );
        let descriptor = dir.path().join("disk.raw.nbd");
        std::fs::write(
            &descriptor,
            format!(
                r#"{{"version":1,"socket":"{}","export":"e"}}"#,
                socket.display()
            ),
        )
        .unwrap();
        assert_eq!(
            descriptor_for(&dir.path().join("disk.raw")),
            Some(descriptor.clone())
        );
        let storage = NbdStorage::open(&descriptor).unwrap();
        (dir, storage, held)
    }

    #[test]
    fn reads_writes_flushes_and_discards_reach_the_server() {
        let (_dir, storage, held) = disk(0);
        assert_eq!(storage.size().unwrap(), 1 << 20);
        let written: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        storage
            .request(CMD_WRITE, 4096, &written, &mut [], 0)
            .unwrap();
        storage.request(CMD_FLUSH, 0, &[], &mut [], 0).unwrap();
        let mut read = vec![0u8; 8192];
        storage.request(CMD_READ, 4096, &[], &mut read, 0).unwrap();
        assert_eq!(read, written);
        assert_eq!(held.lock().unwrap()[4096..12288], written[..]);
        // Half of it given back: that half reads as zeros, the rest stands.
        storage.trim(4096, 4096).unwrap();
        storage.request(CMD_READ, 4096, &[], &mut read, 0).unwrap();
        assert!(read[..4096].iter().all(|b| *b == 0));
        assert_eq!(read[4096..], written[4096..]);
        // What the server refuses is its answer, not a reason to ask again.
        let refused = storage.request(CMD_READ, 1 << 20, &[], &mut read, 0);
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(22));
    }

    #[test]
    fn a_request_cut_off_by_the_server_is_issued_again() {
        // More drops than there are connections, so some are dropped twice.
        let (_dir, storage, held) = disk(CONNECTIONS + 2);
        for i in 0..(2 * CONNECTIONS as u64 + 4) {
            storage
                .request(CMD_WRITE, i * 512, &[i as u8 + 1; 512], &mut [], 0)
                .unwrap();
        }
        let held = held.lock().unwrap();
        for i in 0..(2 * CONNECTIONS + 4) {
            assert!(
                held[i * 512..(i + 1) * 512]
                    .iter()
                    .all(|b| *b == i as u8 + 1)
            );
        }
    }
}
