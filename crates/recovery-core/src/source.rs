use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{FileExt, FileTypeExt, MetadataExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::{CancelToken, Error, Result};

/// Read-only random access to a device or image. There is deliberately no way
/// to write through this trait.
pub trait BlockSource {
    /// Size in bytes.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Smallest unit that can fail independently.
    fn sector_size(&self) -> u32;

    /// Fills `buf` from `offset`. Any offset and length inside the source works.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}

/// A raw disk device or a disk image file, opened read-only.
pub struct FileSource {
    file: File,
    path: PathBuf,
    len: u64,
    sector_size: u32,
    is_device: bool,
}

// From <sys/disk.h>: _IOR('d', 24, uint32_t) and _IOR('d', 25, uint64_t).
const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

impl FileSource {
    /// `/dev/diskN` is opened through its unbuffered `/dev/rdiskN` twin.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path.as_ref(), |path| File::open(path))
    }

    /// Like `open`, but if a device needs more rights, lets macOS ask the user
    /// for an administrator's password. Nothing runs with those rights except
    /// Apple's `authopen`, which hands back the device opened read-only.
    /// Cancelling also closes the password prompt.
    pub fn open_with_permission(path: impl AsRef<Path>, cancel: &CancelToken) -> Result<Self> {
        let opened = Self::open_with(path.as_ref(), |path| match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && path.starts_with("/dev") => {
                let mut authopen = Command::new("/usr/libexec/authopen");
                receive_file(authopen.arg("-stdoutpipe").arg(path), cancel)
            }
            result => result,
        });
        cancel.check()?;
        opened
    }

    fn open_with(path: &Path, open: impl FnOnce(&Path) -> io::Result<File>) -> Result<Self> {
        let context = || format!("cannot open {}", path.display());
        let mut path = path.canonicalize().map_err(Error::io(context()))?;
        if let Some(name) = path.to_str().and_then(|p| p.strip_prefix("/dev/disk")) {
            path = PathBuf::from(format!("/dev/rdisk{name}"));
        }

        // Check the type first: opening a FIFO would block.
        let kind = path.metadata().map_err(Error::io(context()))?.file_type();
        let is_device = kind.is_char_device() || kind.is_block_device();
        if !is_device && !kind.is_file() {
            return Err(Error::UnsupportedSource(path));
        }

        let file = open(&path).map_err(Error::io(context()))?;
        let (len, sector_size) = if is_device {
            let (mut size, mut count) = (0u32, 0u64);
            // SAFETY: both requests write one integer of exactly the type passed.
            let ok = unsafe {
                libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut size) == 0
                    && libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKCOUNT, &mut count) == 0
            };
            if !ok || size == 0 {
                return Err(Error::UnsupportedSource(path));
            }
            (count * u64::from(size), size)
        } else {
            (file.metadata().map_err(Error::io(context()))?.size(), 512)
        };
        Ok(Self {
            file,
            path,
            len,
            sector_size,
            is_device,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_device(&self) -> bool {
        self.is_device
    }

    /// Whether this is still the device at `path`. After a drive is unplugged,
    /// another one can get its name, or it can come back under a new one.
    pub fn is_connected(&self) -> bool {
        !self.is_device || is_at(&self.file, &self.path)
    }
}

/// Whether opening `path` would give the same file or device as `file`.
fn is_at(file: &File, path: &Path) -> bool {
    let id = |m: std::fs::Metadata| (m.dev(), m.ino(), m.rdev());
    match (file.metadata(), path.metadata()) {
        (Ok(open), Ok(named)) => id(open) == id(named),
        _ => false,
    }
}

/// Runs a command that sends back an open file over its standard output.
fn receive_file(command: &mut Command, cancel: &CancelToken) -> io::Result<File> {
    let (ours, theirs) = UnixStream::pair()?;
    // Wake up now and then to see whether the user gave up.
    ours.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(theirs))
        .stderr(Stdio::piped())
        .spawn()?;
    // The command still holds the other end until it is dropped, and without
    // that, a command that sends nothing would leave us waiting.
    command.stdout(Stdio::null());

    let mut byte = [0u8; 1];
    let mut part = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // Aligned, and larger than the one descriptor needs.
    let mut control = [0u64; 8];
    // SAFETY: the message points at buffers that outlive the call, with their
    // true sizes. The descriptor is only taken from a complete SCM_RIGHTS
    // header, and nothing else owns it.
    let received = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control) as _;
        let n = loop {
            let n = libc::recvmsg(ours.as_raw_fd(), &mut message, 0);
            let waiting = matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
            if n >= 0 || !waiting {
                break n;
            }
            if cancel.is_cancelled() {
                let _ = child.kill();
                break n;
            }
        };
        let header = libc::CMSG_FIRSTHDR(&message);
        (n >= 0
            && !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
            && (*header).cmsg_len as usize >= libc::CMSG_LEN(size_of::<i32>() as u32) as usize)
            .then(|| File::from_raw_fd(libc::CMSG_DATA(header).cast::<i32>().read_unaligned()))
    };
    let output = child.wait_with_output()?;
    if let Some(file) = received.filter(|_| output.status.success()) {
        // Other programs we start have no business with it.
        // SAFETY: this only sets a flag on a descriptor we own.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        return Ok(file);
    }
    // Usually cancelled, or not an administrator.
    let mut reason = String::from("permission was not given");
    let details = String::from_utf8_lossy(&output.stderr);
    if let Some(line) = details.lines().find(|l| !l.trim().is_empty()) {
        reason += &format!(" ({})", line.trim());
    }
    Err(io::Error::new(io::ErrorKind::PermissionDenied, reason))
}

impl BlockSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let sector = u64::from(self.sector_size);
        let end = offset + buf.len() as u64;
        if !self.is_device || (offset.is_multiple_of(sector) && end.is_multiple_of(sector)) {
            return self.file.read_exact_at(buf, offset);
        }
        // Raw devices only accept whole sectors.
        let start = offset - offset % sector;
        let mut whole = vec![0; (end.next_multiple_of(sector) - start) as usize];
        self.file.read_exact_at(&mut whole, start)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&whole[skip..skip + buf.len()]);
        Ok(())
    }
}

/// A span that could not be read; its bytes were replaced with zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadRange {
    pub offset: u64,
    pub len: u64,
}

/// Reads `buf`, halving the request around media errors until only the
/// unreadable sectors are left. Those are zeroed and added to `bad`. Any other
/// error, such as the device being unplugged, is returned.
pub(crate) fn read_tolerant(
    source: &dyn BlockSource,
    buf: &mut [u8],
    offset: u64,
    cancel: &CancelToken,
    bad: &mut Vec<BadRange>,
) -> Result<()> {
    cancel.check()?;
    match source.read_exact_at(buf, offset) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EIO) => {
            let sector = u64::from(source.sector_size());
            let end = offset + buf.len() as u64;
            let middle = (offset + buf.len() as u64 / 2).next_multiple_of(sector);
            // Split on a sector boundary while one falls inside the range.
            let split = if middle < end {
                middle
            } else {
                (offset + 1).next_multiple_of(sector)
            };
            if split < end {
                let (left, right) = buf.split_at_mut((split - offset) as usize);
                read_tolerant(source, left, offset, cancel, bad)?;
                return read_tolerant(source, right, split, cancel, bad);
            }
            buf.fill(0);
            match bad.last_mut() {
                Some(last) if last.offset + last.len == offset => last.len += buf.len() as u64,
                _ => bad.push(BadRange {
                    offset,
                    len: buf.len() as u64,
                }),
            }
            Ok(())
        }
        Err(e) => Err(Error::io(format!("read failed at byte {offset}"))(e)),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// `authopen` itself needs a password, so a script plays its part.
    #[test]
    fn an_open_file_can_be_received_from_another_program() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk");
        std::fs::write(&path, "contents").unwrap();
        let script = "import os, socket, sys
out = socket.socket(fileno=1)
socket.send_fds(out, [b'x'], [os.open(sys.argv[1], os.O_RDONLY)])";
        let cancel = CancelToken::default();
        let mut sender = Command::new("python3");
        let mut file = receive_file(sender.args(["-c", script]).arg(&path), &cancel).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "contents");

        // SAFETY: reads a flag of an open descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags, libc::FD_CLOEXEC);

        let refused = receive_file(&mut Command::new("false"), &cancel).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);

        // Does not wait for an answer that is no longer wanted.
        cancel.cancel();
        let started = std::time::Instant::now();
        receive_file(Command::new("sleep").arg("60"), &cancel).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_replaced_device_is_not_the_one_that_was_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk");
        std::fs::write(&path, "first").unwrap();
        let file = File::open(&path).unwrap();
        assert!(is_at(&file, &path));
        std::fs::remove_file(&path).unwrap();
        assert!(!is_at(&file, &path));
        std::fs::write(&path, "second").unwrap();
        assert!(!is_at(&file, &path));
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// In-memory source with sectors that fail like damaged media.
    pub struct MemSource {
        pub data: Vec<u8>,
        pub bad_sectors: Vec<u64>,
        pub errno: i32,
    }

    impl MemSource {
        pub fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                bad_sectors: vec![],
                errno: libc::EIO,
            }
        }
    }

    impl BlockSource for MemSource {
        fn len(&self) -> u64 {
            self.data.len() as u64
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
            let end = offset + buf.len() as u64;
            if self
                .bad_sectors
                .iter()
                .any(|s| s * 512 < end && offset < (s + 1) * 512)
            {
                return Err(io::Error::from_raw_os_error(self.errno));
            }
            buf.copy_from_slice(&self.data[offset as usize..end as usize]);
            Ok(())
        }
    }
}
