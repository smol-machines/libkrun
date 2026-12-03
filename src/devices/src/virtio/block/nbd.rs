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
    Ok((s, size))
}

/// One connection to the server.
type Connection = UnixStream;

/// Move every byte of `iov` through `call` (`readv` or `writev` on one
/// descriptor), which may take fewer than it is offered. `seen` is told the
/// count so far after each call and may end the transfer early.
fn transfer(
    iov: &mut [libc::iovec],
    mut call: impl FnMut(&[libc::iovec]) -> isize,
    mut seen: impl FnMut(usize) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    // The most buffers one call takes (IOV_MAX on every Unix this runs on).
    const MOST: usize = 1024;
    let (mut at, mut total) = (0, 0);
    while at < iov.len() {
        if iov[at].iov_len == 0 {
            at += 1;
            continue;
        }
        let n = call(&iov[at..iov.len().min(at + MOST)]);
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Failure::Transport(e));
        }
        if n == 0 {
            return Err(Failure::Transport(io::ErrorKind::UnexpectedEof.into()));
        }
        total += n as usize;
        let mut left = n as usize;
        while left > 0 {
            let take = left.min(iov[at].iov_len);
            // SAFETY: stays within the buffer this entry described.
            iov[at].iov_base = unsafe { iov[at].iov_base.add(take) };
            iov[at].iov_len -= take;
            left -= take;
            if iov[at].iov_len == 0 {
                at += 1;
            }
        }
        if seen(total)? {
            return Ok(());
        }
    }
    Ok(())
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

    /// One request and its reply on `s`. `send` is what a write sends and
    /// `receive` where a read's bytes go: the guest's own buffers, so nothing
    /// is copied on the way. A request leaves in one call, and a reply and
    /// its data arrive in one when the server sent them together.
    ///
    /// # Safety
    /// Every entry of `send` and `receive` describes memory that stays valid,
    /// and for `receive` writable, for the length of the call.
    unsafe fn exchange(
        &self,
        s: &mut Connection,
        cmd: u16,
        offset: u64,
        send: &[libc::iovec],
        receive: &[libc::iovec],
        length: u32,
    ) -> Result<(), Failure> {
        use std::os::fd::AsRawFd;
        let fd = s.as_raw_fd();
        let handle = self.handle.fetch_add(1, Ordering::Relaxed);
        let bytes = |iov: &[libc::iovec]| iov.iter().map(|v| v.iov_len).sum::<usize>();
        let len = match cmd {
            CMD_READ => bytes(receive) as u32,
            CMD_WRITE => bytes(send) as u32,
            _ => length,
        };
        let mut head = [0u8; 28];
        head[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
        head[6..8].copy_from_slice(&cmd.to_be_bytes());
        head[8..16].copy_from_slice(&handle.to_be_bytes());
        head[16..24].copy_from_slice(&offset.to_be_bytes());
        head[24..28].copy_from_slice(&len.to_be_bytes());
        let mut out = Vec::with_capacity(1 + send.len());
        out.push(libc::iovec {
            iov_base: head.as_mut_ptr().cast(),
            iov_len: head.len(),
        });
        out.extend_from_slice(send);
        transfer(
            &mut out,
            // SAFETY: `out` describes `head` and the caller's buffers.
            |iov| unsafe { libc::writev(fd, iov.as_ptr(), iov.len() as libc::c_int) },
            |_| Ok(false),
        )?;

        let mut reply = [0u8; 16];
        let mut into = Vec::with_capacity(1 + receive.len());
        into.push(libc::iovec {
            iov_base: reply.as_mut_ptr().cast(),
            iov_len: reply.len(),
        });
        into.extend_from_slice(receive);
        let reply_at = reply.as_ptr();
        let mut checked = false;
        transfer(
            &mut into,
            // SAFETY: `into` describes `reply` and the caller's buffers.
            |iov| unsafe { libc::readv(fd, iov.as_ptr(), iov.len() as libc::c_int) },
            |total| {
                if checked || total < 16 {
                    return Ok(false);
                }
                checked = true;
                // SAFETY: the reply's sixteen bytes have all been written.
                let reply = unsafe { std::slice::from_raw_parts(reply_at, 16) };
                if u32::from_be_bytes(reply[..4].try_into().unwrap()) != REPLY_MAGIC
                    || u64::from_be_bytes(reply[8..16].try_into().unwrap()) != handle
                {
                    return Err(Failure::Transport(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the server's reply does not match the request",
                    )));
                }
                // A refusal carries no data: nothing more is coming.
                match u32::from_be_bytes(reply[4..8].try_into().unwrap()) {
                    0 => Ok(false),
                    error if total == 16 => Err(Failure::Refused(error)),
                    _ => Err(Failure::Transport(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the server sent data with a refusal",
                    ))),
                }
            },
        )
    }

    /// Issue a request, connecting again and issuing it again if the server
    /// goes away in the middle of it.
    /// # Safety
    /// As [`Self::exchange`].
    unsafe fn request(
        &self,
        cmd: u16,
        offset: u64,
        send: &[libc::iovec],
        receive: &[libc::iovec],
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
            // SAFETY: the caller's, passed on unchanged.
            let done = unsafe {
                self.exchange(held.as_mut().unwrap(), cmd, offset, send, receive, length)
            };
            match done {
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
            // SAFETY: no buffers.
            unsafe { self.request(CMD_TRIM, offset, &[], &[], now as u32) }?;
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

    async unsafe fn pure_readv(&self, bufv: IoVectorMut<'_>, offset: u64) -> io::Result<()> {
        // SAFETY: the guest's buffers, valid and writable while `bufv` lives.
        unsafe { self.request(CMD_READ, offset, &[], bufv.as_iovec(), 0) }
    }

    async unsafe fn pure_writev(&self, bufv: IoVector<'_>, offset: u64) -> io::Result<()> {
        // SAFETY: the guest's buffers, valid while `bufv` lives.
        unsafe { self.request(CMD_WRITE, offset, bufv.as_iovec(), &[], 0) }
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
        // SAFETY: no buffers.
        unsafe { self.request(CMD_FLUSH, 0, &[], &[], 0) }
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

    fn write(storage: &NbdStorage, offset: u64, data: &[u8]) -> io::Result<()> {
        let iov = [libc::iovec {
            iov_base: data.as_ptr() as *mut _,
            iov_len: data.len(),
        }];
        unsafe { storage.request(CMD_WRITE, offset, &iov, &[], 0) }
    }

    /// Read into two buffers of unequal length, as a guest's request arrives.
    fn read(storage: &NbdStorage, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let (a, b) = out.split_at_mut(out.len() / 3);
        let iov = [a, b].map(|part| libc::iovec {
            iov_base: part.as_mut_ptr().cast(),
            iov_len: part.len(),
        });
        unsafe { storage.request(CMD_READ, offset, &[], &iov, 0) }
    }

    #[test]
    fn reads_writes_flushes_and_discards_reach_the_server() {
        let (_dir, storage, held) = disk(0);
        assert_eq!(storage.size().unwrap(), 1 << 20);
        let written: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        write(&storage, 4096, &written).unwrap();
        unsafe { storage.request(CMD_FLUSH, 0, &[], &[], 0) }.unwrap();
        let mut back = vec![0u8; 8192];
        read(&storage, 4096, &mut back).unwrap();
        assert_eq!(back, written);
        assert_eq!(held.lock().unwrap()[4096..12288], written[..]);
        // Half of it given back: that half reads as zeros, the rest stands.
        storage.trim(4096, 4096).unwrap();
        read(&storage, 4096, &mut back).unwrap();
        assert!(back[..4096].iter().all(|b| *b == 0));
        assert_eq!(back[4096..], written[4096..]);
        // What the server refuses is its answer, not a reason to ask again,
        // and the buffers it was to fill are left as they were.
        let refused = read(&storage, 1 << 20, &mut back);
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(22));
        assert_eq!(back[4096..], written[4096..]);
        // A request larger than one call moves at a time.
        let large: Vec<u8> = (0..600_000).map(|i| (i % 239) as u8).collect();
        write(&storage, 8192, &large).unwrap();
        let mut back = vec![0u8; large.len()];
        read(&storage, 8192, &mut back).unwrap();
        assert!(back == large);
    }

    #[test]
    fn a_request_cut_off_by_the_server_is_issued_again() {
        // More drops than there are connections, so some are dropped twice.
        let (_dir, storage, held) = disk(CONNECTIONS + 2);
        for i in 0..(2 * CONNECTIONS as u64 + 4) {
            write(&storage, i * 512, &[i as u8 + 1; 512]).unwrap();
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
