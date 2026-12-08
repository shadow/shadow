/*
 * The Shadow Simulator
 * See LICENSE for licensing information
 */

use std::io::{IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use nix::sys::epoll::{self, EpollFlags};
use test_utils::get_errno;

const FILE_IO_SIZE: usize = 12 * 1024 * 1024;
const IOVEC_TAIL_SIZE: usize = 17;
const SENTINEL: u8 = 0xa5;

#[derive(Copy, Clone, Debug)]
enum Method {
    Scalar,
    Positioned,
    Vectored,
    PositionedVectored,
    PositionedVectored2,
    Socket,
    Message,
}

impl Method {
    fn positioned(self) -> bool {
        matches!(
            self,
            Self::Positioned | Self::PositionedVectored | Self::PositionedVectored2
        )
    }

    fn write(self, fd: RawFd, data: &[u8]) -> isize {
        // Keep the first entry larger than the old 10 MiB cap. The second entry
        // checks that advancing to the next iovec doesn't skip any input.
        let split = data.len().saturating_sub(IOVEC_TAIL_SIZE);
        let iovs = [
            libc::iovec {
                iov_base: data.as_ptr().cast_mut().cast(),
                iov_len: split,
            },
            libc::iovec {
                iov_base: data[split..].as_ptr().cast_mut().cast(),
                iov_len: data.len() - split,
            },
        ];
        unsafe {
            match self {
                Self::Scalar => libc::write(fd, data.as_ptr().cast(), data.len()),
                Self::Positioned => libc::pwrite(fd, data.as_ptr().cast(), data.len(), 0),
                Self::Vectored => libc::writev(fd, iovs.as_ptr(), 2),
                Self::PositionedVectored => libc::pwritev(fd, iovs.as_ptr(), 2, 0),
                Self::PositionedVectored2 => libc::pwritev2(fd, iovs.as_ptr(), 2, 0, 0),
                Self::Socket => libc::send(fd, data.as_ptr().cast(), data.len(), 0),
                Self::Message => {
                    let mut msg: libc::msghdr = std::mem::zeroed();
                    msg.msg_iov = iovs.as_ptr().cast_mut();
                    msg.msg_iovlen = iovs.len();
                    libc::sendmsg(fd, &msg, 0)
                }
            }
        }
    }

    fn read(self, fd: RawFd, data: &mut [u8]) -> isize {
        let split = data.len().saturating_sub(IOVEC_TAIL_SIZE);
        let (first, second) = data.split_at_mut(split);
        let iovs = [
            libc::iovec {
                iov_base: first.as_mut_ptr().cast(),
                iov_len: first.len(),
            },
            libc::iovec {
                iov_base: second.as_mut_ptr().cast(),
                iov_len: second.len(),
            },
        ];
        unsafe {
            match self {
                Self::Scalar => libc::read(fd, data.as_mut_ptr().cast(), data.len()),
                Self::Positioned => libc::pread(fd, data.as_mut_ptr().cast(), data.len(), 0),
                Self::Vectored => libc::readv(fd, iovs.as_ptr(), 2),
                Self::PositionedVectored => libc::preadv(fd, iovs.as_ptr(), 2, 0),
                Self::PositionedVectored2 => libc::preadv2(fd, iovs.as_ptr(), 2, 0, 0),
                Self::Socket => libc::recv(fd, data.as_mut_ptr().cast(), data.len(), 0),
                Self::Message => {
                    let mut msg: libc::msghdr = std::mem::zeroed();
                    msg.msg_iov = iovs.as_ptr().cast_mut();
                    msg.msg_iovlen = iovs.len();
                    libc::recvmsg(fd, &mut msg, 0)
                }
            }
        }
    }
}

fn test_large_file_io(method: Method) -> std::io::Result<()> {
    let mut file = tempfile::tempfile()?;
    let fd = file.as_raw_fd();
    let data: Vec<u8> = (0..FILE_IO_SIZE).map(|i| (i % 251) as u8).collect();
    // Positioned operations must leave the descriptor's current position alone.
    let initial_position = if method.positioned() { 7 } else { 0 };
    file.seek(SeekFrom::Start(initial_position))?;
    assert_eq!(method.write(fd, &data), data.len() as isize, "{method:?}");
    let expected_position = if method.positioned() {
        initial_position
    } else {
        data.len() as u64
    };
    assert_eq!(file.stream_position()?, expected_position);
    assert_eq!(file.metadata()?.len(), FILE_IO_SIZE as u64);

    file.seek(SeekFrom::Start(initial_position))?;
    let mut actual = vec![0; FILE_IO_SIZE];
    assert_eq!(
        method.read(fd, &mut actual),
        data.len() as isize,
        "{method:?}"
    );
    assert!(actual == data, "{method:?} read contents differ");
    assert_eq!(file.stream_position()?, expected_position);

    // EOF must still produce a genuine short read and leave the tail untouched.
    file.rewind()?;
    actual.resize(data.len() + 4096, SENTINEL);
    assert_eq!(
        method.read(fd, &mut actual),
        data.len() as isize,
        "{method:?} EOF"
    );
    assert!(
        actual[..data.len()] == data,
        "{method:?} EOF contents differ"
    );
    assert!(actual[data.len()..].iter().all(|&x| x == SENTINEL));
    Ok(())
}

fn test_writev_limit() -> std::io::Result<()> {
    // Reuse one buffer and discard the output so the test doesn't need 2 GiB of RAM or disk.
    let mut sink = std::fs::File::options().write(true).open("/dev/null")?;
    let data = vec![0u8; 4 * 1024 * 1024];
    let iovs = vec![IoSlice::new(&data); 512];
    let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)?.unwrap() as isize;
    let max_rw_count = i32::MAX as isize & !(page_size - 1);
    let written = sink.write_vectored(&iovs)?;
    assert_eq!(written, max_rw_count as usize);
    Ok(())
}

fn test_readv_short_entry() -> anyhow::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::sys::stat::Mode;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("fifo");
    nix::unistd::mkfifoat(None, &path, Mode::S_IRWXU)?;
    let mut fifo = std::fs::File::options().read(true).write(true).open(path)?;
    // In packet mode, one read consumes at most one packet.
    fcntl(
        fifo.as_raw_fd(),
        FcntlArg::F_SETFL(OFlag::O_DIRECT | OFlag::O_NONBLOCK),
    )?;
    fifo.write_all(b"a")?;
    fifo.write_all(b"b")?;

    let mut first = [SENTINEL; 2];
    let mut second = [SENTINEL; 1];
    let mut iovs = [IoSliceMut::new(&mut first), IoSliceMut::new(&mut second)];
    assert_eq!(fifo.read_vectored(&mut iovs)?, 1);
    assert_eq!(first, [b'a', SENTINEL]);
    assert_eq!(second, [SENTINEL]);
    fifo.read_exact(&mut second)?;
    assert_eq!(second, [b'b']);
    Ok(())
}

fn test_writev_partial_fault() -> std::io::Result<()> {
    let file = tempfile::tempfile()?;
    let data = [0x5au8; 8192];
    let iovs = [
        libc::iovec {
            iov_base: data.as_ptr().cast_mut().cast(),
            iov_len: data.len(),
        },
        // A fault in the second entry must preserve the count from the first.
        libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 1,
        },
    ];
    let written = unsafe { libc::writev(file.as_raw_fd(), iovs.as_ptr(), 2) };
    assert_eq!(written, data.len() as isize);
    assert_eq!(file.metadata()?.len(), data.len() as u64);
    Ok(())
}

fn test_stream(read_fd: RawFd, write_fd: RawFd, method: Method) -> anyhow::Result<()> {
    let epoll_fd = epoll::epoll_create1(epoll::EpollCreateFlags::EPOLL_CLOEXEC)?;
    // SAFETY: epoll_create1 returned a new file descriptor.
    let epoll_fd = unsafe { OwnedFd::from_raw_fd(epoll_fd) };
    let mut event = epoll::EpollEvent::new(EpollFlags::EPOLLOUT | EpollFlags::EPOLLET, 0);
    epoll::epoll_ctl(
        epoll_fd.as_raw_fd(),
        epoll::EpollOp::EpollCtlAdd,
        write_fd,
        Some(&mut event),
    )?;
    let mut events = [epoll::EpollEvent::empty()];
    assert_eq!(epoll::epoll_wait(epoll_fd.as_raw_fd(), &mut events, 0)?, 1);

    // Fill the stream with several writes so that the read spans multiple chunks.
    let data = vec![0x5a; 4096];
    let mut total = 0;
    loop {
        let count = method.write(write_fd, &data);
        if count == -1 {
            assert_eq!(get_errno(), libc::EAGAIN);
            break;
        }
        assert!(count > 0);
        total += count as usize;
        assert!(total < 16 * 1024 * 1024, "stream never filled");
    }
    let mut actual = vec![SENTINEL; total + 4096];
    assert_eq!(epoll::epoll_wait(epoll_fd.as_raw_fd(), &mut events, 0)?, 0);
    assert_eq!(method.read(read_fd, &mut actual), total as isize);
    assert_eq!(epoll::epoll_wait(epoll_fd.as_raw_fd(), &mut events, 0)?, 1);
    assert!(events[0].events().contains(EpollFlags::EPOLLOUT));
    assert!(actual[..total].iter().all(|&x| x == 0x5a));
    assert!(actual[total..].iter().all(|&x| x == SENTINEL));
    assert_eq!(method.read(read_fd, &mut actual), -1);
    assert_eq!(get_errno(), libc::EAGAIN);
    // Draining restores writable capacity.
    assert_eq!(method.write(write_fd, &data), data.len() as isize);
    assert_eq!(method.read(read_fd, &mut actual), data.len() as isize);

    // A short write should leave the stream full.
    let large = vec![0x3c; 1024 * 1024];
    let written = method.write(write_fd, &large);
    assert!(written > 0);
    assert!(
        written < large.len() as isize,
        "expected a capacity-limited write"
    );
    assert_eq!(method.write(write_fd, &large), -1);
    assert_eq!(get_errno(), libc::EAGAIN);
    actual.resize(written as usize + 4096, SENTINEL);
    assert_eq!(method.read(read_fd, &mut actual), written);
    assert!(actual[..written as usize].iter().all(|&x| x == 0x3c));
    Ok(())
}

fn main() -> anyhow::Result<()> {
    test_writev_partial_fault()?;
    test_readv_short_entry()?;
    test_writev_limit()?;

    let empty = tempfile::tempfile()?;
    assert_eq!(
        unsafe { libc::read(empty.as_raw_fd(), std::ptr::null_mut(), 0) },
        0
    );
    assert_eq!(
        unsafe { libc::write(empty.as_raw_fd(), std::ptr::null(), 0) },
        0
    );
    for method in [
        Method::Scalar,
        Method::Positioned,
        Method::Vectored,
        Method::PositionedVectored,
        Method::PositionedVectored2,
    ] {
        println!("large file I/O: {method:?}");
        test_large_file_io(method)?;
    }
    for method in [Method::Scalar, Method::Vectored] {
        let mut fds = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) },
            0
        );
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        println!("pipe: {method:?}");
        test_stream(read_fd.as_raw_fd(), write_fd.as_raw_fd(), method)?;
    }
    for method in [
        Method::Scalar,
        Method::Vectored,
        Method::Socket,
        Method::Message,
    ] {
        let (sender, receiver) = UnixStream::pair()?;
        sender.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        println!("Unix stream: {method:?}");
        test_stream(receiver.as_raw_fd(), sender.as_raw_fd(), method)?;
    }
    Ok(())
}
