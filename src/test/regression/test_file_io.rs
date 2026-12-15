/*
 * The Shadow Simulator
 * See LICENSE for licensing information
 */

use std::io::{IoSlice, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, RawFd};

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
            }
        }
    }
}

// Shadow used to stop at 10 MiB even when the file could transfer more.
// Issue each 12 MiB transfer in one syscall. Retrying a short transfer here
// would hide the bug.
fn test_large_file_io(method: Method) -> std::io::Result<()> {
    let mut file = tempfile::tempfile()?;
    let fd = file.as_raw_fd();
    let data: Vec<u8> = (0..FILE_IO_SIZE).map(|i| (i % 251) as u8).collect();

    // Positioned calls use offset 0. Start the descriptor elsewhere so we can
    // tell if a call accidentally uses or changes its current position.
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
    actual.fill(SENTINEL);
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

// Linux applies MAX_RW_COUNT to the whole writev. Each 4 MiB entry fits
// on its own, but the 2 GiB request must stop partway through the last one.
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

// The handlers still allocate a temporary buffer for a zero-byte request.
// A null pointer is valid here because the syscall never accesses it.
fn test_zero_length_io() -> std::io::Result<()> {
    let empty = tempfile::tempfile()?;
    assert_eq!(
        unsafe { libc::read(empty.as_raw_fd(), std::ptr::null_mut(), 0) },
        0
    );
    assert_eq!(
        unsafe { libc::write(empty.as_raw_fd(), std::ptr::null(), 0) },
        0
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    test_zero_length_io()?;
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
    test_writev_limit()?;
    Ok(())
}
