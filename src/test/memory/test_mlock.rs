/*
 * The Shadow Simulator
 * See LICENSE for licensing information
 */

use std::error::Error;

use nix::errno::Errno;
use test_utils::ShadowTest;
use test_utils::TestEnvironment as TestEnv;
use test_utils::set;

fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Maps `pages` private anonymous pages.
fn map_pages(pages: usize) -> Result<*mut libc::c_void, Box<dyn Error>> {
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            pages * page_size(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if addr == libc::MAP_FAILED {
        return Err(Box::new(Errno::last()));
    }
    Ok(addr)
}

fn test_lock_and_unlock() -> Result<(), Box<dyn Error>> {
    let addr = map_pages(1)?;
    Errno::result(unsafe { libc::mlock(addr, page_size()) })?;
    // The page stays usable while locked.
    unsafe { *(addr as *mut u8) = 42 };
    assert_eq!(unsafe { *(addr as *const u8) }, 42);
    Errno::result(unsafe { libc::munlock(addr, page_size()) })?;
    Errno::result(unsafe { libc::munmap(addr, page_size()) })?;
    Ok(())
}

fn test_zero_length() -> Result<(), Box<dyn Error>> {
    let addr = map_pages(1)?;
    Errno::result(unsafe { libc::mlock(addr, 0) })?;
    Errno::result(unsafe { libc::munlock(addr, 0) })?;
    Errno::result(unsafe { libc::munmap(addr, page_size()) })?;
    Ok(())
}

fn test_unmapped_range() -> Result<(), Box<dyn Error>> {
    // Map two pages and unmap the second, so the range covers a hole.
    let addr = map_pages(2)?;
    let second = unsafe { (addr as *mut u8).add(page_size()) } as *mut libc::c_void;
    Errno::result(unsafe { libc::munmap(second, page_size()) })?;

    assert_eq!(
        Errno::result(unsafe { libc::mlock(addr, 2 * page_size()) }),
        Err(Errno::ENOMEM)
    );
    assert_eq!(
        Errno::result(unsafe { libc::munlock(addr, 2 * page_size()) }),
        Err(Errno::ENOMEM)
    );
    Errno::result(unsafe { libc::munmap(addr, page_size()) })?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    // should we restrict the tests we run?
    let filter_shadow_passing = std::env::args().any(|x| x == "--shadow-passing");
    let filter_libc_passing = std::env::args().any(|x| x == "--libc-passing");
    // should we summarize the results rather than exit on a failed test
    let summarize = std::env::args().any(|x| x == "--summarize");

    let mut tests = vec![
        ShadowTest::new(
            "test_lock_and_unlock",
            test_lock_and_unlock,
            set![TestEnv::Libc, TestEnv::Shadow],
        ),
        ShadowTest::new(
            "test_zero_length",
            test_zero_length,
            set![TestEnv::Libc, TestEnv::Shadow],
        ),
        ShadowTest::new(
            "test_unmapped_range",
            test_unmapped_range,
            set![TestEnv::Libc, TestEnv::Shadow],
        ),
    ];
    if filter_shadow_passing {
        tests.retain(|x| x.passing(TestEnv::Shadow));
    }
    if filter_libc_passing {
        tests.retain(|x| x.passing(TestEnv::Libc));
    }
    test_utils::run_tests(&tests, summarize)?;
    println!("Success.");
    Ok(())
}
